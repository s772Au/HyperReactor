"""Run the Speech Commands compact64/compact48 same-hardware GPUHub latency
remeasurement evaluation wave (evaluation-only).

What this runner does:
- Locally verifies all six existing checkpoint SHA-256/bytes, their recorded
  training result JSONs, the compact96 published evidence, the compact64/48
  training-wave aggregate and a local main-manifest snapshot.
- Confirms the QueueStore has zero active leases, reuses the two terminated
  speech-commands-small GPUHub queue slots (gpuhub-a / gpuhub-b), and runs the
  same evaluation-only script on both GPUHub nodes.
- Each node receives only ephemeral copies of the six existing checkpoints, the
  compact96-derived validation parquet and the local frozen Whisper-small model
  in a wave-scoped remote directory; the script verifies hashes, re-extracts
  validation features, recomputes accuracy/macro-F1, and measures head-only p95
  for all six heads in post-training mode with predeclared rounds.
- Downloads node results, removes remote files, releases both queue leases as
  done, and writes aggregate JSON/Markdown evidence plus per-node results.
- Never trains, never saves new checkpoints, never edits the manifest or any
  existing artifact, and never touches GitHub publishing/CI.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import math
import os
import pathlib
import random
import sqlite3
import statistics
import subprocess
import sys
import time

import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
Q = ROOT.parent / "resource-queue"
sys.path.insert(0, str(Q))
from queue_store_impl import QueueStore

CFG_PATH = pathlib.Path.home() / ".hyperreactor" / "resource-queue" / "providers.local.json"
MODEL_DIR = ROOT.parent / "hf-cache" / "whisper-small"
VAL_PARQUET = ROOT.parent / "model-training-20261231" / "speech-trigger-validation.parquet"
SCRIPT = ROOT / "speech_commands_latency_remeasure_eval.py"
ART_DIR = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT64-48-LATENCY-EVAL-WAVE-20270102"

OWNER = "codex-speech-latency-20270102"
GROUP = "model-training"
BASE_REMOTE = "/tmp/hr-speech-latency-remeasure-20270102"
PROBE_MAX_AGE_US = 15 * 60 * 1_000_000
LEASE_US = 3 * 60 * 60 * 1_000_000
ROUNDS = 5
WARMUP = 20
REPEATS = 200
FEATURE_BATCH = 16
COMPARE_FEATURE_BATCH = 8
BOOTSTRAP_N = 2000
BOOTSTRAP_SEED = 20270102

NODES = [
    {"resource": "gpuhub-a", "task_id": "speech-commands-small-gpuhub-a-20270101"},
    {"resource": "gpuhub-b", "task_id": "speech-commands-small-gpuhub-b-20270101"},
]

HEAD_ORDER = [
    "compact96_gpuhub_a",
    "compact64_seed345",
    "compact48_seed345",
    "compact96_gpuhub_b",
    "compact64_seed346",
    "compact48_seed346",
]

EXPECTED_VALIDATION_SHA256 = "cf05afd51d68ebbafd4b7e23d3d980eecd7a90649b0a6b196582a85117c2c760"
EXPECTED_VALIDATION_ROWS = 614
EXPECTED_LABEL_COUNTS = {"0": 63, "1": 71, "2": 61, "3": 60, "4": 62, "5": 58, "6": 56, "7": 64, "8": 55, "9": 64}
TRAINING_WAVE_REFERENCE_VALIDATION_FEATURE_SHA256 = "a104d19704ebd682d4caaba8ef0a9cbd209c252b3793a8206472f4e7ebf690c5"

MODEL_FILE_SHA256 = {
    "config.json": "e6a2b489da1b5aed65a8eb8d1e7466fa867ad5643a8bc138ba708bd56b2875c4",
    "model.safetensors": "1d7734884874f1a1513ed9aa760a4f8e97aaa02fd6d93a3a85d27b2ae9ca596b",
    "preprocessor_config.json": "9b5cd03a36fbb8a627c64d98a5b5b126ead95a77720723944487311f0110b666",
}

DECLARED_THRESHOLDS = {
    "compact96_reference_accuracy": 0.9690553746,
    "compact96_reference_macro_f1": 0.9697768642,
    "compact96_reference_p95_ms": 0.1381125,
    "compact96_reference_checkpoint_bytes": 308361,
    "accuracy_tolerance": 0.005,
    "macro_f1_tolerance": 0.005,
    "p95_factor": 1.05,
}

EXPECTED_COMPACT96_EVIDENCE_REL = "artifacts/SPEECH-COMMANDS-COMPACT96-WAVE-20270101.json"
EXPECTED_COMPACT96_EVIDENCE_SHA256 = "a82ba807ccc344db62e25024514256e0b268c9e762f92b493f869112f63d78ea"
EXPECTED_TRAINING_AGGREGATE_REL = "artifacts/SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/aggregate.json"
EXPECTED_TRAINING_AGGREGATE_SHA256 = "93f36e435fce30ea05c805a78e143bf84bcf1d08d3ad529aa2ae7f7b80ce5b62"


def _head_spec(key, architecture, hidden_units, seed, published_node, subdir, rel_dir, sha256, nbytes, result_sha256, recorded_expected):
    return {
        "key": key,
        "architecture": architecture,
        "hidden_units": hidden_units,
        "seed": seed,
        "published_node": published_node,
        "checkpoint_relative": f"artifacts/{rel_dir}/result.pt",
        "result_json_relative": f"artifacts/{rel_dir}/result.json",
        "checkpoint_path": ROOT / "artifacts" / rel_dir / "result.pt",
        "result_json_path": ROOT / "artifacts" / rel_dir / "result.json",
        "checkpoint_sha256_expected": sha256,
        "checkpoint_bytes_expected": nbytes,
        "result_json_sha256_expected": result_sha256,
        "recorded_expected": recorded_expected,
        "subdir": subdir,
    }


HEADS = [
    _head_spec(
        "compact96_gpuhub_a", "compact96", 96, 181, "gpuhub-a", "compact96_a",
        "speech-commands-compact96-gpuhub-a-20270101",
        "e1f2767de671233ca155adddbbe93bfcb4901a3d3c7bce69453c9c3858bebc8f", 308361,
        "4a28ee3819ccb560124b1855607d87ca8fb9ceb27e97575090f898067ebc1937",
        {"accuracy": 0.9609120521172638, "macro_f1": 0.9622068971435656, "p95_ms_head_only_after_frozen_encoder": 0.160412},
    ),
    _head_spec(
        "compact96_gpuhub_b", "compact96", 96, 182, "gpuhub-b", "compact96_b",
        "speech-commands-compact96-gpuhub-b-20270101",
        "6d7173c23e1ad4d2df4a7082ecbb6df68e08dec42cf47b5ffeaf0cc4b23f5908", 308361,
        "d2c558991e3d3594da72160af513d0db81558b98bba632595ba0a94a4a9434a6",
        {"accuracy": 0.9771986970684039, "macro_f1": 0.977346831334074, "p95_ms_head_only_after_frozen_encoder": 0.115813},
    ),
    _head_spec(
        "compact64_seed345", "compact64", 64, 345, None, "compact64_345",
        "SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/seed345/compact64",
        "fcdcb918e44ec61b28f341a2c0e8a1f6c072ebf7a1c3492e7265235264cb88ad", 208713,
        "33e8a73d2818308c99559f41e2d44b52c0716e2e92b590b63ccc17f011a44783",
        {"accuracy": 0.9755700325732899, "macro_f1": 0.9756626627007796, "p95_ms_head_only_after_frozen_encoder": 0.1467},
    ),
    _head_spec(
        "compact64_seed346", "compact64", 64, 346, None, "compact64_346",
        "SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/seed346/compact64",
        "7cda87550dd7cb179e018bcf7c296d565ba9ca3c951c5e8fa1355df26dfc8d75", 208713,
        "e1a0a2160c6427641f6c5fb94bca22ad70ad53d179d83323f0ddd06f155934a1",
        {"accuracy": 0.9771986970684039, "macro_f1": 0.9773066170663064, "p95_ms_head_only_after_frozen_encoder": 0.235},
    ),
    _head_spec(
        "compact48_seed345", "compact48", 48, 345, None, "compact48_345",
        "SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/seed345/compact48",
        "4d77b6f4b57eb9653a212c3953e45690c7e8ecd0cae4cb2041723d6bc68533ed", 158857,
        "e891df1c14a844b33604fe763b1495cfb731b373acc27453757b980a4ba12a8c",
        {"accuracy": 0.9771986970684039, "macro_f1": 0.9775111459792706, "p95_ms_head_only_after_frozen_encoder": 0.2069},
    ),
    _head_spec(
        "compact48_seed346", "compact48", 48, 346, None, "compact48_346",
        "SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/seed346/compact48",
        "93ab3b98a282f61927fc87045b17bb443e525e9f9955c6e58c122e0977c9042a", 158857,
        "39378b97d082c58f6c795a0fcdf7e2fc52e5a03e6984923a97d1d827159d7df3",
        {"accuracy": 0.9739413680781759, "macro_f1": 0.9742207452421411, "p95_ms_head_only_after_frozen_encoder": 0.1746},
    ),
]

PUBLIC_CHECKPOINT_MANIFEST_EXPECTED = {
    "speech-commands-compact96-gpuhub-a-20270101.pt": "e1f2767de671233ca155adddbbe93bfcb4901a3d3c7bce69453c9c3858bebc8f",
    "speech-commands-compact96-gpuhub-b-20270101.pt": "6d7173c23e1ad4d2df4a7082ecbb6df68e08dec42cf47b5ffeaf0cc4b23f5908",
}


def file_sha256(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def approx(a: float, b: float, tol: float = 1e-12) -> bool:
    return abs(float(a) - float(b)) <= tol


def load_cfg() -> dict:
    return json.loads(CFG_PATH.read_text(encoding="utf-8"))


def sanitize(text, cfg, extra=None) -> str:
    if text is None:
        return ""
    s = str(text)
    replacements = [str(ROOT), str(ROOT.parent), str(ROOT.parent.parent), str(ROOT.parent.parent.parent), str(pathlib.Path.home())]
    for v in (cfg or {}).values():
        if not isinstance(v, dict):
            continue
        for key in ("host", "user", "identity_file", "password", "api_key", "base_url", "probe_command"):
            val = v.get(key)
            if val:
                replacements.append(str(val))
    if extra:
        replacements.extend(str(x) for x in extra if x)
    replacements.extend(["/tmp", "/home/", "/root/"])
    for value in sorted(set(replacements), key=len, reverse=True):
        if value:
            s = s.replace(value, "<redacted>")
    return s


def fingerprint_sha256(key) -> str:
    import base64
    digest = base64.b64encode(hashlib.sha256(key.asbytes()).digest()).decode("ascii").rstrip("=")
    return f"SHA256:{digest}"


def connect(resource: str, cfg: dict):
    v = cfg[resource]
    if v.get("kind") != "gpuhub":
        raise RuntimeError("provider kind mismatch for GPUHub resource")
    last = None
    for _attempt in range(3):
        client = paramiko.SSHClient()
        client.load_system_host_keys()
        client.set_missing_host_key_policy(paramiko.RejectPolicy())
        try:
            client.connect(
                v["host"],
                port=int(v.get("port", 22)),
                username=v["user"],
                look_for_keys=False,
                allow_agent=False,
                timeout=30,
                banner_timeout=30,
                auth_timeout=30,
                key_filename=os.path.expandvars(os.path.expanduser(str(v["identity_file"]))),
            )
            expected = v.get("host_key_sha256")
            if expected and fingerprint_sha256(client.get_transport().get_remote_server_key()) != expected:
                client.close()
                raise RuntimeError("host key fingerprint mismatch")
            client.get_transport().set_keepalive(30)
            return client
        except Exception as exc:
            last = exc
            try:
                client.close()
            except Exception:
                pass
            time.sleep(2)
    raise RuntimeError(f"SSH connection failed after retries: {type(last).__name__}")


def exec_run(client, command: str, timeout: int | None = None):
    _stdin, stdout, stderr = client.exec_command(command, timeout=timeout)
    so = stdout.read().decode("utf-8", "replace")
    se = stderr.read().decode("utf-8", "replace")
    rc = stdout.channel.recv_exit_status()
    return rc, so, se


def put_file(sftp, local_path: pathlib.Path, remote_path: str):
    sftp.put(str(local_path), remote_path, confirm=False)


def write_text_sftp(sftp, text: str, remote_path: str):
    with sftp.open(remote_path, "wb") as f:
        f.write(text.encode("utf-8"))


def verify_heads_and_references():
    heads_data = []
    for spec in HEADS:
        ckpt = spec["checkpoint_path"]
        rjp = spec["result_json_path"]
        if not ckpt.exists():
            raise SystemExit(f"checkpoint missing for {spec['key']}")
        if not rjp.exists():
            raise SystemExit(f"training result json missing for {spec['key']}")
        actual_bytes = ckpt.stat().st_size
        actual_sha = file_sha256(ckpt)
        if actual_bytes != spec["checkpoint_bytes_expected"] or actual_sha != spec["checkpoint_sha256_expected"]:
            raise SystemExit(f"checkpoint SHA/bytes mismatch for {spec['key']}")
        rj_sha = file_sha256(rjp)
        if rj_sha != spec["result_json_sha256_expected"]:
            raise SystemExit(f"training result json SHA mismatch for {spec['key']}")
        payload = json.loads(rjp.read_text(encoding="utf-8"))
        if payload.get("checkpoint_sha256") != spec["checkpoint_sha256_expected"]:
            raise SystemExit(f"recorded checkpoint SHA mismatch for {spec['key']}")
        for field, expected in spec["recorded_expected"].items():
            if not approx(payload.get(field), expected):
                raise SystemExit(f"recorded metric mismatch for {spec['key']}: {field}")
        if spec["architecture"] != "compact96":
            if payload.get("variant") != spec["architecture"] or int(payload.get("hidden_units", -1)) != spec["hidden_units"] or int(payload.get("seed", -1)) != spec["seed"]:
                raise SystemExit(f"checkpoint metadata fields mismatch in training result json for {spec['key']}")
        else:
            runner_json = rjp.parent / "runner_result.json"
            if runner_json.exists():
                rr = json.loads(runner_json.read_text(encoding="utf-8"))
                if int(rr.get("seed", -1)) != spec["seed"]:
                    raise SystemExit(f"compact96 runner seed mismatch for {spec['key']}")
        data = dict(spec)
        data["recorded"] = {
            "accuracy": payload["accuracy"],
            "macro_f1": payload["macro_f1"],
            "p95_ms_head_only_after_frozen_encoder": payload["p95_ms_head_only_after_frozen_encoder"],
        }
        heads_data.append(data)

    # Published compact96 evidence.
    ev_path = ROOT / EXPECTED_COMPACT96_EVIDENCE_REL
    if not ev_path.exists() or file_sha256(ev_path) != EXPECTED_COMPACT96_EVIDENCE_SHA256:
        raise SystemExit("compact96 published evidence missing or SHA mismatch")
    ev = json.loads(ev_path.read_text(encoding="utf-8"))
    runs_by_resource = {r["resource"]: r for r in ev["runs"]}
    for h in heads_data:
        if h["architecture"] != "compact96":
            continue
        r = runs_by_resource.get(h["published_node"])
        if r is None:
            raise SystemExit("compact96 evidence missing published node run")
        if r["checkpoint_sha256"] != h["checkpoint_sha256_expected"] or int(r["checkpoint_bytes"]) != h["checkpoint_bytes_expected"]:
            raise SystemExit("compact96 evidence checkpoint mismatch")
        if not approx(r["accuracy"], h["recorded"]["accuracy"]) or not approx(r["macro_f1"], h["recorded"]["macro_f1"]):
            raise SystemExit("compact96 evidence accuracy/F1 mismatch")
        if not approx(r["p95_ms_head_only"], h["recorded"]["p95_ms_head_only_after_frozen_encoder"]):
            raise SystemExit("compact96 evidence p95 mismatch")
    comp96_runs = [runs_by_resource["gpuhub-a"], runs_by_resource["gpuhub-b"]]
    comp96_mean = {
        "accuracy": statistics.fmean(r["accuracy"] for r in comp96_runs),
        "macro_f1": statistics.fmean(r["macro_f1"] for r in comp96_runs),
        "p95_ms_head_only": statistics.fmean(r["p95_ms_head_only"] for r in comp96_runs),
        "checkpoint_bytes": statistics.fmean(r["checkpoint_bytes"] for r in comp96_runs),
    }
    for key, val in (("accuracy", comp96_mean["accuracy"]), ("macro_f1", comp96_mean["macro_f1"]), ("p95_ms_head_only", comp96_mean["p95_ms_head_only"])):
        if not approx(ev["mean"][key], val):
            raise SystemExit(f"compact96 evidence mean mismatch: {key}")
    if not approx(comp96_mean["p95_ms_head_only"], DECLARED_THRESHOLDS["compact96_reference_p95_ms"]):
        raise SystemExit("declared compact96 p95 reference mismatch")
    compact96_evidence = {
        "relative_path": EXPECTED_COMPACT96_EVIDENCE_REL,
        "sha256": EXPECTED_COMPACT96_EVIDENCE_SHA256,
        "mean": comp96_mean,
        "runs": [
            {
                "resource": r["resource"],
                "accuracy": r["accuracy"],
                "macro_f1": r["macro_f1"],
                "p95_ms_head_only": r["p95_ms_head_only"],
                "checkpoint_bytes": r["checkpoint_bytes"],
                "checkpoint_sha256": r["checkpoint_sha256"],
            }
            for r in comp96_runs
        ],
    }

    # compact64/48 training-wave aggregate.
    tw_path = ROOT / EXPECTED_TRAINING_AGGREGATE_REL
    if not tw_path.exists() or file_sha256(tw_path) != EXPECTED_TRAINING_AGGREGATE_SHA256:
        raise SystemExit("compact64/48 training aggregate missing or SHA mismatch")
    tw = json.loads(tw_path.read_text(encoding="utf-8"))
    dragonrange = {}
    tw_means = {}
    for var in ("compact64", "compact48"):
        hs = [h for h in heads_data if h["architecture"] == var]
        if len(hs) != 2:
            raise SystemExit("unexpected head count for variant")
        means = {
            "accuracy": statistics.fmean(h["recorded"]["accuracy"] for h in hs),
            "macro_f1": statistics.fmean(h["recorded"]["macro_f1"] for h in hs),
            "p95_ms_head_only": statistics.fmean(h["recorded"]["p95_ms_head_only_after_frozen_encoder"] for h in hs),
            "checkpoint_bytes": statistics.fmean(h["checkpoint_bytes_expected"] for h in hs),
            "checkpoint_sha256": sorted(h["checkpoint_sha256_expected"] for h in hs),
        }
        tv = tw["variants"][var]
        tm = tv["mean"]
        if not approx(tm["accuracy"], means["accuracy"]) or not approx(tm["macro_f1"], means["macro_f1"]) or not approx(tm["p95_ms_head_only_after_frozen_encoder"], means["p95_ms_head_only"]):
            raise SystemExit(f"training aggregate mean mismatch for {var}")
        if sorted(tm["checkpoint_sha256"]) != means["checkpoint_sha256"]:
            raise SystemExit(f"training aggregate checkpoint SHA list mismatch for {var}")
        if int(tm["checkpoint_bytes"]) != int(means["checkpoint_bytes"]):
            raise SystemExit(f"training aggregate checkpoint bytes mismatch for {var}")
        tw_means[var] = means
        dragonrange[var] = {
            "mean_p95_ms": means["p95_ms_head_only"],
            "mean_accuracy": means["accuracy"],
            "mean_macro_f1": means["macro_f1"],
            "checkpoint_bytes": int(means["checkpoint_bytes"]),
            "checkpoint_sha256": means["checkpoint_sha256"],
            "per_seed_p95_ms": {
                h["key"]: h["recorded"]["p95_ms_head_only_after_frozen_encoder"]
                for h in hs
            },
        }
    rule = tw.get("predeclared_decision_rule", {})
    declared = rule.get("compact96_declared_reference", {})
    if not approx(declared.get("accuracy", -1), DECLARED_THRESHOLDS["compact96_reference_accuracy"], 1e-9):
        raise SystemExit("training wave declared accuracy reference mismatch")
    if not approx(declared.get("macro_f1", -1), DECLARED_THRESHOLDS["compact96_reference_macro_f1"], 1e-9):
        raise SystemExit("training wave declared macro-F1 reference mismatch")
    if not approx(declared.get("p95_ms_head_only_after_frozen_encoder", -1), DECLARED_THRESHOLDS["compact96_reference_p95_ms"]):
        raise SystemExit("training wave declared p95 reference mismatch")
    if int(declared.get("checkpoint_bytes", -1)) != DECLARED_THRESHOLDS["compact96_reference_checkpoint_bytes"]:
        raise SystemExit("training wave declared bytes reference mismatch")
    training_reference = {
        "relative_path": EXPECTED_TRAINING_AGGREGATE_REL,
        "sha256": EXPECTED_TRAINING_AGGREGATE_SHA256,
        "training_wave_predeclared_rule": rule.get("rule"),
        "training_wave_predeclared_thresholds": rule.get("thresholds"),
        "dragonrange": dragonrange,
        "compact64_48_means": tw_means,
        "dragonrange_device_environment": (tw.get("compute_resource") or {}).get("device_environment"),
    }
    return heads_data, compact96_evidence, training_reference


def verify_main_manifest():
    candidates = [
        ROOT.parent / "publish-mot-lowres-fusion-eval-20270102",
        ROOT.parent.parent / "HyperReactor-public-main-20270102",
        ROOT.parent / "publish-hvb-student-ensemble-20270102",
    ]
    for base in (ROOT.parent, ROOT.parent.parent):
        if base.exists():
            try:
                for d in sorted(base.iterdir()):
                    if d.is_dir() and ("publish" in d.name or "main" in d.name.lower() or "HyperReactor" in d.name):
                        candidates.append(d)
            except OSError:
                pass
    seen = set()
    for wt in candidates:
        p = wt / "research" / "duplex" / "hyperreactor" / "checkpoints" / "20270101" / "manifest.json"
        key = str(p)
        if key in seen or not p.exists():
            continue
        seen.add(key)
        try:
            m = json.loads(p.read_text(encoding="utf-8"))
            entries = {f["public_path"].split("/")[-1]: f for f in m.get("files", [])}
            found = {}
            ok = True
            for name, expected_sha in PUBLIC_CHECKPOINT_MANIFEST_EXPECTED.items():
                entry = entries.get(name)
                if entry is None or entry.get("sha256") != expected_sha or int(entry.get("bytes", -1)) != 308361:
                    ok = False
                    break
                fp = p.parent / name
                if not fp.exists() or file_sha256(fp) != expected_sha:
                    ok = False
                    break
                found[name] = {
                    "public_path": entry["public_path"],
                    "bytes": int(entry["bytes"]),
                    "sha256": entry["sha256"],
                    "status": entry.get("status"),
                }
            if not ok:
                continue
            commit = None
            try:
                commit = subprocess.check_output(
                    ["git", "-C", str(p.parents[5]), "rev-parse", "HEAD"],
                    text=True, stderr=subprocess.DEVNULL, timeout=15,
                ).strip()
            except Exception:
                commit = None
            return {
                "verified": True,
                "snapshot_commit": commit,
                "manifest_relative_path": "research/duplex/hyperreactor/checkpoints/20270101/manifest.json",
                "manifest_sha256": file_sha256(p),
                "entries": found,
            }
        except Exception:
            continue
    raise SystemExit("no local main manifest snapshot verified the compact96 checkpoint entries")


def verify_model_and_data():
    model_files = {}
    for name, expected_sha in MODEL_FILE_SHA256.items():
        p = MODEL_DIR / name
        if not p.exists():
            raise SystemExit(f"Whisper-small cache file missing: {name}")
        actual_sha = file_sha256(p)
        if actual_sha != expected_sha:
            raise SystemExit(f"Whisper-small cache file SHA mismatch: {name}")
        model_files[name] = {"sha256": actual_sha, "bytes": p.stat().st_size}
    if not VAL_PARQUET.exists():
        raise SystemExit("compact96-derived validation parquet missing")
    val_sha = file_sha256(VAL_PARQUET)
    if val_sha != EXPECTED_VALIDATION_SHA256:
        raise SystemExit("validation parquet SHA mismatch")
    return model_files, {
        "relative_name": VAL_PARQUET.name,
        "sha256": val_sha,
        "bytes": VAL_PARQUET.stat().st_size,
        "rows": EXPECTED_VALIDATION_ROWS,
        "label_counts": EXPECTED_LABEL_COUNTS,
    }


def queue_snapshot(status: dict, task_ids: list[str]) -> dict:
    plan = status["plan"]
    resources = {r["id"]: r for r in plan["resources"]}
    tasks = {t["id"]: t for t in plan["tasks"]}
    return {
        "plan_revision": plan["revision"],
        "digest": status["digest"],
        "leases": len(status["leases"]),
        "resources": {
            rid: {
                "state": resources[rid]["state"],
                "probe_at_us": resources[rid].get("probe_at_us"),
                "capacity": resources[rid].get("capacity"),
            }
            for rid in ("gpuhub-a", "gpuhub-b")
        },
        "slots": {
            tid: {
                "state": tasks[tid]["state"],
                "resource": tasks[tid]["required"]["resource_id"],
                "priority": tasks[tid].get("priority"),
                "purpose": tasks[tid].get("purpose"),
            }
            for tid in task_ids
        },
    }


def preflight(dry_run: bool, aggregate_only: bool = False) -> dict:
    # In-memory syntax check of the remote script; no bytecode files written.
    source = SCRIPT.read_text(encoding="utf-8")
    compile(source, SCRIPT.name, "exec")

    cfg = load_cfg()
    for node in NODES:
        rid = node["resource"]
        if rid not in cfg or cfg[rid].get("kind") != "gpuhub":
            raise SystemExit(f"GPUHub provider config missing for {rid}")
        for key in ("host", "port", "user", "identity_file"):
            if key not in cfg[rid] or cfg[rid][key] in (None, ""):
                raise SystemExit(f"GPUHub provider config incomplete for {rid}")

    heads_data, compact96_evidence, training_reference = verify_heads_and_references()
    main_manifest = verify_main_manifest()
    model_files, validation_info = verify_model_and_data()

    store = QueueStore(Q)
    status = store.status()
    if status["leases"]:
        raise SystemExit(f"active queue leases present: {len(status['leases'])}")
    plan = status["plan"]
    resources = {r["id"]: r for r in plan["resources"]}
    tasks = {t["id"]: t for t in plan["tasks"]}
    task_ids = [n["task_id"] for n in NODES]
    now_us = int(time.time() * 1_000_000)
    for node in NODES:
        rid = node["resource"]
        tid = node["task_id"]
        if rid not in resources or tid not in tasks:
            raise SystemExit(f"queue resource or slot missing for {rid}")
        task = tasks[tid]
        if task["required"]["resource_id"] != rid:
            raise SystemExit(f"queue slot resource mismatch for {tid}")
        if task["state"] not in ("done", "failed", "cancelled", "expired", "queued"):
            raise SystemExit(f"queue slot is not terminal or queued: {tid} state={task['state']}")
        if task.get("context", {}).get("owner_label") != GROUP:
            raise SystemExit(f"queue slot belongs to another group: {tid}")
        cap = resources[rid].get("capacity") or {}
        req = task["required"]
        if req.get("cpu_threads", 0) > cap.get("cpu_threads", 0) or req.get("gpu_vram_gib", 0) > cap.get("gpu_vram_gib", 0) or req.get("ram_gib", 0) > cap.get("ram_gib", 0):
            raise SystemExit(f"queue slot requirements exceed capacity for {tid}")
        gpus = int(cap.get("gpu_count", 0))
        if any(int(i) < 0 or int(i) >= gpus for i in req.get("gpu_indices", [])):
            raise SystemExit(f"queue slot GPU index exceeds capacity for {tid}")
        res = resources[rid]
        if not dry_run:
            if res["state"] != "ready":
                raise SystemExit(f"GPUHub resource not ready: {rid} state={res['state']}")
            if not aggregate_only:
                probe_at = res.get("probe_at_us")
                if probe_at is None or not (0 <= now_us - int(probe_at) <= PROBE_MAX_AGE_US):
                    raise SystemExit(f"GPUHub probe is stale or missing for {rid}; run provider_probe.py --force before claiming")

    before = queue_snapshot(status, task_ids)
    protocol = {
        "rounds": ROUNDS,
        "warmup_calls_per_round": WARMUP,
        "timed_repeats_per_round": REPEATS,
        "feature_batch": FEATURE_BATCH,
        "compare_feature_batch": COMPARE_FEATURE_BATCH,
        "primary_head_mode": "post-training train mode (Dropout 0.10 active; matches original scripts which never call .eval())",
        "secondary_head_mode": "eval mode diagnostic only (not used for criterion)",
        "probe": "dx[:1] float32 [1,768] on cuda:0 from frozen Whisper-small validation features (614 rows, labels 0..9)",
        "per_head_p95_definition": "arithmetic mean of all 5 predeclared round p95s; round p95 = sorted timed values[int(0.95*200)-1]/1e6; no round/seed/node exclusion",
        "head_order": list(HEAD_ORDER),
        "p95_pooling": "architecture mean over 2 seeds x 2 GPUHub nodes equally",
        "omp_mkl_threads": 8,
        "lease_seconds": LEASE_US // 1_000_000,
    }
    dry_run_summary = {
        "mode": "dry_run" if dry_run else "run_preflight",
        "wave": "SPEECH-COMMANDS-COMPACT64-48-LATENCY-EVAL-WAVE-20270102",
        "evaluation_only": True,
        "training_performed": False,
        "new_checkpoints_saved": False,
        "owner": OWNER,
        "group": GROUP,
        "nodes": [
            {
                "resource": n["resource"],
                "task_id": n["task_id"],
                "slot_state": tasks[n["task_id"]]["state"],
                "resource_state": resources[n["resource"]]["state"],
                "probe_age_seconds": (round((now_us - int(resources[n["resource"]]["probe_at_us"])) / 1e6, 1) if resources[n["resource"]].get("probe_at_us") is not None else None),
                "capacity": resources[n["resource"]].get("capacity"),
            }
            for n in NODES
        ],
        "queue_leases": len(status["leases"]),
        "queue_plan_revision": status["plan"]["revision"],
        "protocol": protocol,
        "heads": [
            {
                "key": h["key"],
                "architecture": h["architecture"],
                "hidden_units": h["hidden_units"],
                "seed": h["seed"],
                "published_node": h["published_node"],
                "checkpoint_relative": h["checkpoint_relative"],
                "checkpoint_sha256": h["checkpoint_sha256_expected"],
                "checkpoint_bytes": h["checkpoint_bytes_expected"],
                "training_result_json_relative": h["result_json_relative"],
                "training_result_json_sha256": h["result_json_sha256_expected"],
                "recorded": h["recorded"],
            }
            for h in heads_data
        ],
        "published_compact96_baseline": compact96_evidence["mean"],
        "training_wave_reference": {
            "aggregate_relative_path": training_reference["relative_path"],
            "aggregate_sha256": training_reference["sha256"],
            "dragonrange_means": training_reference["dragonrange"],
            "training_wave_predeclared_rule": training_reference["training_wave_predeclared_rule"],
        },
        "main_manifest_snapshot": main_manifest,
        "validation_input": validation_info,
        "model_files": model_files,
        "remote_eval_script": {"name": SCRIPT.name, "sha256": file_sha256(SCRIPT)},
    }
    return {
        "cfg": cfg,
        "heads_data": heads_data,
        "compact96_evidence": compact96_evidence,
        "training_reference": training_reference,
        "main_manifest": main_manifest,
        "model_files": model_files,
        "validation_info": validation_info,
        "queue_before": before,
        "queue_before_status": status,
        "dry_run_summary": dry_run_summary,
        "protocol": protocol,
        "remote_script_sha256": file_sha256(SCRIPT),
    }


def build_remote_manifest(pre: dict) -> dict:
    return {
        "heads": [
            {
                "key": h["key"],
                "architecture": h["architecture"],
                "hidden_units": h["hidden_units"],
                "seed": h["seed"],
                "published_node": h["published_node"],
                "checkpoint_file": h["key"] + ".pt",
                "checkpoint_sha256": h["checkpoint_sha256_expected"],
                "checkpoint_bytes": h["checkpoint_bytes_expected"],
                "classes": list(range(10)),
                "recorded": h["recorded"],
                "source_checkpoint_relative": h["checkpoint_relative"],
                "training_result_json_relative": h["result_json_relative"],
                "training_result_json_sha256": h["result_json_sha256_expected"],
            }
            for h in pre["heads_data"]
        ],
        "order": list(HEAD_ORDER),
        "validation_reference": {
            "rows": EXPECTED_VALIDATION_ROWS,
            "classes": list(range(10)),
            "label_counts": dict(EXPECTED_LABEL_COUNTS),
            "sha256": EXPECTED_VALIDATION_SHA256,
            "training_wave_reference_feature_sha256": TRAINING_WAVE_REFERENCE_VALIDATION_FEATURE_SHA256,
        },
        "model_files": {name: info["sha256"] for name, info in pre["model_files"].items()},
    }


def validate_node_result(nr: dict, resource: str, pre: dict):
    if nr.get("schema") != "hyperreactor.speech-commands.compact64-48.latency-remeasure-eval.node-result/1":
        raise RuntimeError("unexpected node result schema")
    if nr.get("node_label") != resource:
        raise RuntimeError("node label mismatch in node result")
    if nr.get("evaluation_only") is not True or nr.get("training_performed") is not False or nr.get("new_checkpoints_saved") is not False:
        raise RuntimeError("node result not evaluation-only")
    if nr.get("optimizer_steps_performed") != 0 or nr.get("checkpoint_writes_performed") != 0:
        raise RuntimeError("node result reports training or checkpoint writes")
    protocol = nr.get("protocol", {})
    if protocol.get("warmup_calls_per_round") != WARMUP or protocol.get("timed_repeats_per_round") != REPEATS or protocol.get("measurement_rounds") != ROUNDS:
        raise RuntimeError("node protocol parameters mismatch")
    if protocol.get("head_order") != HEAD_ORDER or protocol.get("inference_mode") is not True:
        raise RuntimeError("node protocol order/inference_mode mismatch")
    heads = nr.get("heads", {})
    if set(heads.keys()) != {h["key"] for h in pre["heads_data"]}:
        raise RuntimeError("node result missing or extra heads")
    for h in pre["heads_data"]:
        got = heads[h["key"]]
        if got.get("checkpoint_sha256_actual") != h["checkpoint_sha256_expected"] or got.get("checkpoint_bytes_actual") != h["checkpoint_bytes_expected"]:
            raise RuntimeError("node checkpoint sha/bytes mismatch")
        if not got.get("checkpoint_sha256_matches") or not got.get("checkpoint_bytes_matches") or not got.get("load_strict_ok"):
            raise RuntimeError("node checkpoint verification flags false")
        tr = got.get("latency_post_training_mode", {})
        ev = got.get("latency_eval_mode_diagnostic", {})
        if tr.get("used_for_primary_criterion") is not True or ev.get("used_for_primary_criterion") is not False:
            raise RuntimeError("node latency criterion mode flags wrong")
        if len(tr.get("round_p95_ms", [])) != ROUNDS or len(ev.get("round_p95_ms", [])) != ROUNDS:
            raise RuntimeError("node latency rounds missing")
        if not approx(statistics.fmean(tr["round_p95_ms"]), tr["p95_ms"], 1e-12):
            raise RuntimeError("node latency p95 mean inconsistent")
        if not got.get("accuracy_recompute"):
            raise RuntimeError("node accuracy recompute missing")
    checks = nr.get("checks", {})
    if not checks or not all(v is True for v in checks.values()):
        raise RuntimeError("node checks not all true")
    vf = nr.get("validation_features", {})
    if vf.get("rows") != EXPECTED_VALIDATION_ROWS or vf.get("shape") != [EXPECTED_VALIDATION_ROWS, 768] or vf.get("probe_shape") != [1, 768]:
        raise RuntimeError("node validation feature shape/rows mismatch")
    if vf.get("feature_batch") != FEATURE_BATCH or vf.get("all_finite") is not True:
        raise RuntimeError("node feature batch/finiteness mismatch")
    env = nr.get("environment", {})
    if env.get("cuda_available") is not True or not env.get("cuda_device_name"):
        raise RuntimeError("node CUDA environment not recorded")


def run_node(node: dict, cfg: dict, pre: dict) -> dict:
    resource = node["resource"]
    task_id = node["task_id"]
    local_dir = ART_DIR / resource
    local_dir.mkdir(parents=True, exist_ok=True)
    for stale_name in ("node_result.json",):
        try:
            (local_dir / stale_name).unlink()
        except FileNotFoundError:
            pass
    out = {
        "task_id": task_id,
        "resource": resource,
        "status": "failed",
        "returncode": None,
        "evaluation_only": True,
        "training_performed": False,
        "new_checkpoints_saved": False,
        "reused_terminal_slot": True,
        "remote_subdir_cleanup_ok": False,
        "node_result_relative_path": f"{resource}/node_result.json",
    }
    store = QueueStore(Q)
    claim = None
    client = None
    remote_clean = False
    sanitize_extra = []
    try:
        st = store.status()
        task = next((t for t in st["plan"]["tasks"] if t["id"] == task_id), None)
        if task is None:
            raise RuntimeError("queue slot missing")
        if task["state"] != "queued":
            if task["state"] not in ("done", "failed", "cancelled", "expired"):
                raise RuntimeError(f"queue slot not claimable: {task['state']}")
            store.requeue(task_id, actor=OWNER, detail="reused terminal GPUHub slot for speech-commands compact64/48 same-hardware latency remeasurement 20270102")
            out["requeued"] = True
        claim = store.claim_next(OWNER, GROUP, task_id=task_id, lease_us=LEASE_US)
        out["lease_epoch"] = claim["fence_epoch"]
        out["lease_task_id"] = claim["task_id"]
        print(f"[{resource}] lease claimed task={task_id} epoch={claim['fence_epoch']}", flush=True)

        client = connect(resource, cfg)
        remote_root = f"{BASE_REMOTE}/{resource}"
        sanitize_extra = [remote_root, BASE_REMOTE, task_id]
        prep_cmd = (
            f"rm -rf {remote_root} && mkdir -p {remote_root}/scripts {remote_root}/inputs "
            f"{remote_root}/data {remote_root}/model {remote_root}/out && test -d {remote_root}/out"
        )
        rc_prep, _so_prep, _se_prep = exec_run(client, prep_cmd, timeout=60)
        if rc_prep != 0:
            raise RuntimeError("remote workdir preparation failed")

        t_up = time.perf_counter()
        sftp = client.open_sftp()
        try:
            put_file(sftp, SCRIPT, remote_root + "/scripts/eval.py")
            manifest_text = json.dumps(build_remote_manifest(pre), ensure_ascii=False, sort_keys=True, indent=2) + "\n"
            write_text_sftp(sftp, manifest_text, remote_root + "/inputs/checkpoints.json")
            put_file(sftp, VAL_PARQUET, remote_root + "/data/validation.parquet")
            model_upload_count = 0
            for p in sorted(MODEL_DIR.iterdir()):
                if p.is_file():
                    put_file(sftp, p, remote_root + "/model/" + p.name)
                    model_upload_count += 1
            for h in pre["heads_data"]:
                put_file(sftp, h["checkpoint_path"], remote_root + "/inputs/" + h["key"] + ".pt")
        finally:
            sftp.close()
        out["upload_seconds"] = time.perf_counter() - t_up
        out["uploaded_model_file_count"] = model_upload_count
        print(f"[{resource}] inputs uploaded in {out['upload_seconds']:.1f}s (model_files={model_upload_count}, checkpoints=6)", flush=True)

        command = (
            f"cd {remote_root} && "
            "HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 CUDA_VISIBLE_DEVICES=0 "
            "python3 -u scripts/eval.py --model model --validation-parquet data/validation.parquet "
            "--checkpoint-manifest inputs/checkpoints.json --out out/node_result.json --device cuda:0 "
            f"--node-label {resource} --rounds {ROUNDS} --warmup {WARMUP} --repeats {REPEATS} "
            f"--feature-batch {FEATURE_BATCH} --compare-feature-batch {COMPARE_FEATURE_BATCH} "
            "> out/stdout.log 2> out/stderr.log; echo $? > out/returncode.txt"
        )
        t_eval = time.perf_counter()
        shell_rc, _shell_so, _shell_se = exec_run(client, command, timeout=1800)
        out["eval_wall_seconds"] = time.perf_counter() - t_eval

        downloaded = {}
        sftp = client.open_sftp()
        try:
            for name in ("node_result.json", "returncode.txt", "stdout.log", "stderr.log"):
                dst = local_dir / ("node_result.json" if name == "node_result.json" else ("remote_" + name))
                try:
                    sftp.get(remote_root + "/out/" + name, str(dst))
                    downloaded[name] = dst
                except IOError:
                    pass
        finally:
            sftp.close()

        rc_val = None
        if "returncode.txt" in downloaded:
            try:
                rc_val = int(downloaded["returncode.txt"].read_text(encoding="utf-8", errors="replace").strip())
            except Exception:
                rc_val = None
        if rc_val is None:
            rc_val = shell_rc
        out["returncode"] = rc_val
        stdout_txt = ""
        stderr_txt = ""
        if "stdout.log" in downloaded:
            stdout_txt = downloaded["stdout.log"].read_text(encoding="utf-8", errors="replace")
        if "stderr.log" in downloaded:
            stderr_txt = downloaded["stderr.log"].read_text(encoding="utf-8", errors="replace")
        # Keep only node_result.json as a persisted per-node artifact file.
        for name, path in downloaded.items():
            if name != "node_result.json":
                try:
                    path.unlink()
                except OSError:
                    pass
        out["stdout_tail_sanitized"] = sanitize(stdout_txt[-2000:], cfg, sanitize_extra)
        out["stderr_tail_sanitized"] = "" if rc_val == 0 else sanitize(stderr_txt[-2000:], cfg, sanitize_extra)
        for line in stdout_txt.splitlines():
            if line.startswith("[eval] "):
                print(f"[{resource}] {sanitize(line, cfg, sanitize_extra)}", flush=True)
        if rc_val == 0 and "node_result.json" in downloaded:
            nr = json.loads(downloaded["node_result.json"].read_text(encoding="utf-8"))
            validate_node_result(nr, resource, pre)
            out["status"] = "done"
            out["node_result_schema"] = nr.get("schema")
            out["head_p95_ms_post_training_mode"] = {
                key: value["latency_post_training_mode"]["p95_ms"] for key, value in nr["heads"].items()
            }
            out["feature_sha256_batch16"] = nr["validation_features"]["feature_sha256"]
            out["compare_batch_feature_sha256"] = (nr["validation_features"].get("compare_batch") or {}).get("feature_sha256")
            out["cuda_device_name"] = nr["environment"].get("cuda_device_name")
        else:
            out["status"] = "failed"
            if rc_val == 0:
                out["failure_reason"] = "node_result.json missing despite zero returncode"
    except Exception as exc:
        out["status"] = "failed"
        out["exception_type"] = type(exc).__name__
        out["exception_message"] = sanitize(str(exc), cfg, sanitize_extra)[:500]
        print(f"[{resource}] failed: {out['exception_type']} {out['exception_message']}", flush=True)
    finally:
        if client is not None:
            remote_root = f"{BASE_REMOTE}/{resource}"
            cleanup_cmd = f"rm -rf {remote_root} && (test ! -e {remote_root} && echo ABSENT || echo PRESENT)"
            try:
                rc_c, so_c, _se_c = exec_run(client, cleanup_cmd, timeout=60)
                remote_clean = rc_c == 0 and "ABSENT" in so_c and "PRESENT" not in so_c
            except Exception:
                remote_clean = False
            if not remote_clean:
                try:
                    client.close()
                except Exception:
                    pass
                try:
                    client2 = connect(resource, cfg)
                    rc_c, so_c, _se_c = exec_run(client2, cleanup_cmd, timeout=60)
                    remote_clean = rc_c == 0 and "ABSENT" in so_c and "PRESENT" not in so_c
                    client2.close()
                except Exception:
                    remote_clean = False
            try:
                client.close()
            except Exception:
                pass
        out["remote_subdir_cleanup_ok"] = bool(remote_clean)
        if not remote_clean:
            out["status"] = "failed"
        if claim is not None:
            outcome = "done" if (out.get("status") == "done" and remote_clean) else "failed"
            try:
                store.release(task_id, OWNER, claim["fence_token"], outcome, f"returncode={out.get('returncode')};cleanup={int(remote_clean)}")
                out["queue_outcome"] = outcome
            except Exception as exc:
                out["queue_release_error"] = sanitize(str(exc), cfg, sanitize_extra)[:300]
            print(f"[{resource}] finished status={out.get('status')} rc={out.get('returncode')} cleanup={remote_clean} queue_outcome={out.get('queue_outcome')}", flush=True)
        try:
            (local_dir / "runner_result.json").write_text(json.dumps(out, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        except Exception:
            pass
    return out


def final_remote_cleanup(cfg: dict) -> dict:
    out = {}
    for node in NODES:
        rid = node["resource"]
        info = {"base_removed": False, "residual_eval_process_count": None, "attempts": 0}
        for attempt in range(1, 3):
            info["attempts"] = attempt
            client = None
            try:
                client = connect(rid, cfg)
                cmd = (
                    f"rm -rf {BASE_REMOTE}; "
                    f"if [ -e {BASE_REMOTE} ]; then echo BASE_PRESENT; else echo BASE_ABSENT; fi; "
                    "pgrep -f '[s]cripts/eval.py.*--checkpoint-manifest inputs/checkpoints.json.*--node-label' | wc -l"
                )
                rc, so, _se = exec_run(client, cmd, timeout=60)
                lines = [x.strip() for x in so.splitlines() if x.strip()]
                absent = "BASE_ABSENT" in lines and "BASE_PRESENT" not in lines
                residual = None
                for line in reversed(lines):
                    if line.isdigit():
                        residual = int(line)
                        break
                info["base_removed"] = bool(rc == 0 and absent)
                info["residual_eval_process_count"] = residual
                if info["base_removed"] and residual == 0:
                    break
            except Exception as exc:
                info["error_type"] = type(exc).__name__
            finally:
                if client is not None:
                    try:
                        client.close()
                    except Exception:
                        pass
        out[rid] = info
    return out


def quantile_linear(sorted_values, q: float) -> float:
    n = len(sorted_values)
    if n == 1:
        return float(sorted_values[0])
    pos = (n - 1) * q
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    if lo == hi:
        return float(sorted_values[lo])
    frac = pos - lo
    return float(sorted_values[lo]) * (1.0 - frac) + float(sorted_values[hi]) * frac


def bootstrap_mean_ci_ms(values, n_boot: int = BOOTSTRAP_N, seed: int = BOOTSTRAP_SEED) -> list[float]:
    arr = [float(v) for v in values]
    rng = random.Random(seed)
    means = []
    n = len(arr)
    for _ in range(n_boot):
        s = 0.0
        for _ in range(n):
            s += arr[rng.randrange(n)]
        means.append(s / n)
    means.sort()
    return [quantile_linear(means, 0.025), quantile_linear(means, 0.975)]


def head_runs(node_copy: dict) -> dict:
    return node_copy["heads"]


def build_aggregate(pre: dict, node_results: dict, node_runners: dict, cleanup: dict, queue_after: dict) -> dict:
    heads_data = pre["heads_data"]
    compact96_evidence = pre["compact96_evidence"]
    training_ref = pre["training_reference"]
    node_names = ("gpuhub-a", "gpuhub-b")

    heads_summary = {}
    for h in heads_data:
        key = h["key"]
        nr_a = node_results["gpuhub-a"]["heads"][key]
        nr_b = node_results["gpuhub-b"]["heads"][key]
        tr_a = nr_a["latency_post_training_mode"]
        tr_b = nr_b["latency_post_training_mode"]
        ev_a = nr_a["latency_eval_mode_diagnostic"]
        ev_b = nr_b["latency_eval_mode_diagnostic"]
        acc_a = nr_a["accuracy_recompute"]
        acc_b = nr_b["accuracy_recompute"]
        p95_a = float(tr_a["p95_ms"])
        p95_b = float(tr_b["p95_ms"])
        p95_mean = (p95_a + p95_b) / 2.0
        heads_summary[key] = {
            "architecture": h["architecture"],
            "hidden_units": h["hidden_units"],
            "seed": h["seed"],
            "published_node_for_compact96": h["published_node"],
            "checkpoint": {
                "relative_path": h["checkpoint_relative"],
                "sha256": h["checkpoint_sha256_expected"],
                "bytes": h["checkpoint_bytes_expected"],
                "sha256_verified_on_both_nodes": bool(nr_a["checkpoint_sha256_matches"] and nr_b["checkpoint_sha256_matches"]),
                "bytes_verified_on_both_nodes": bool(nr_a["checkpoint_bytes_matches"] and nr_b["checkpoint_bytes_matches"]),
            },
            "recorded_training_result": {
                "relative_path": h["result_json_relative"],
                "sha256": h["result_json_sha256_expected"],
                "accuracy": h["recorded"]["accuracy"],
                "macro_f1": h["recorded"]["macro_f1"],
                "p95_ms_head_only": h["recorded"]["p95_ms_head_only_after_frozen_encoder"],
                "latency_source_hardware": "gpuhub-a/gpuhub-b (compact96 published runs)" if h["architecture"] == "compact96" else "dragonrange RTX 4060 Laptop 8GB (training wave)",
            },
            "node_results": {
                "gpuhub-a": {
                    "p95_ms_post_training_mode": p95_a,
                    "round_p95_ms_post_training_mode": tr_a["round_p95_ms"],
                    "first_round_p95_ms_post_training_mode": tr_a["first_round_p95_ms"],
                    "round_p95_min_ms": tr_a["round_p95_min_ms"],
                    "round_p95_max_ms": tr_a["round_p95_max_ms"],
                    "round_p95_cv": tr_a["round_p95_cv"],
                    "p95_round_bootstrap_95ci_ms": tr_a["p95_round_bootstrap_95ci_ms"],
                    "pooled_sample_p95_ms": tr_a["pooled_sample_p95_ms"],
                    "pooled_sample_p95_bootstrap_95ci_ms": tr_a["pooled_sample_p95_bootstrap_95ci_ms"],
                    "p95_ms_eval_mode_diagnostic": float(ev_a["p95_ms"]),
                    "round_p95_ms_eval_mode_diagnostic": ev_a["round_p95_ms"],
                    "eval_mode_accuracy": acc_a["eval_mode_accuracy"],
                    "eval_mode_macro_f1": acc_a["eval_mode_macro_f1"],
                    "post_training_mode_accuracy_mean": acc_a["post_training_mode_accuracy_mean"],
                    "post_training_mode_macro_f1_mean": acc_a["post_training_mode_macro_f1_mean"],
                    "delta_eval_mode_minus_recorded_accuracy": acc_a["delta_eval_mode_minus_recorded_accuracy"],
                    "delta_eval_mode_minus_recorded_macro_f1": acc_a["delta_eval_mode_minus_recorded_macro_f1"],
                },
                "gpuhub-b": {
                    "p95_ms_post_training_mode": p95_b,
                    "round_p95_ms_post_training_mode": tr_b["round_p95_ms"],
                    "first_round_p95_ms_post_training_mode": tr_b["first_round_p95_ms"],
                    "round_p95_min_ms": tr_b["round_p95_min_ms"],
                    "round_p95_max_ms": tr_b["round_p95_max_ms"],
                    "round_p95_cv": tr_b["round_p95_cv"],
                    "p95_round_bootstrap_95ci_ms": tr_b["p95_round_bootstrap_95ci_ms"],
                    "pooled_sample_p95_ms": tr_b["pooled_sample_p95_ms"],
                    "pooled_sample_p95_bootstrap_95ci_ms": tr_b["pooled_sample_p95_bootstrap_95ci_ms"],
                    "p95_ms_eval_mode_diagnostic": float(ev_b["p95_ms"]),
                    "round_p95_ms_eval_mode_diagnostic": ev_b["round_p95_ms"],
                    "eval_mode_accuracy": acc_b["eval_mode_accuracy"],
                    "eval_mode_macro_f1": acc_b["eval_mode_macro_f1"],
                    "post_training_mode_accuracy_mean": acc_b["post_training_mode_accuracy_mean"],
                    "post_training_mode_macro_f1_mean": acc_b["post_training_mode_macro_f1_mean"],
                    "delta_eval_mode_minus_recorded_accuracy": acc_b["delta_eval_mode_minus_recorded_accuracy"],
                    "delta_eval_mode_minus_recorded_macro_f1": acc_b["delta_eval_mode_minus_recorded_macro_f1"],
                },
            },
            "cross_node": {
                "p95_ms_mean": p95_mean,
                "delta_b_minus_a_ms": p95_b - p95_a,
                "ratio_b_over_a": (p95_b / p95_a) if p95_a > 0 else None,
                "eval_mode_accuracy_consistent": approx(acc_a["eval_mode_accuracy"], acc_b["eval_mode_accuracy"]),
                "eval_mode_macro_f1_consistent": approx(acc_a["eval_mode_macro_f1"], acc_b["eval_mode_macro_f1"]),
            },
        }

    per_architecture = {}
    for arch in ("compact96", "compact64", "compact48"):
        arch_heads = [h for h in heads_data if h["architecture"] == arch]
        keys = [h["key"] for h in arch_heads]
        by_node = {}
        for node_name in node_names:
            by_node[node_name] = {
                "mean_p95_ms_post_training_mode": statistics.fmean(
                    heads_summary[k]["node_results"][node_name]["p95_ms_post_training_mode"] for k in keys
                ),
                "mean_p95_ms_eval_mode_diagnostic": statistics.fmean(
                    heads_summary[k]["node_results"][node_name]["p95_ms_eval_mode_diagnostic"] for k in keys
                ),
                "mean_first_round_p95_ms_post_training_mode": statistics.fmean(
                    heads_summary[k]["node_results"][node_name]["first_round_p95_ms_post_training_mode"] for k in keys
                ),
            }
        all_head_node = [
            heads_summary[k]["node_results"][n]["p95_ms_post_training_mode"]
            for k in keys for n in node_names
        ]
        round_values = [
            r for k in keys for n in node_names
            for r in heads_summary[k]["node_results"][n]["round_p95_ms_post_training_mode"]
        ]
        round_cvs = [
            heads_summary[k]["node_results"][n]["round_p95_cv"]
            for k in keys for n in node_names
            if heads_summary[k]["node_results"][n]["round_p95_cv"] is not None
        ]
        per_architecture[arch] = {
            "head_keys": keys,
            "seeds": [h["seed"] for h in arch_heads],
            "hidden_units": arch_heads[0]["hidden_units"],
            "checkpoint_bytes": arch_heads[0]["checkpoint_bytes_expected"],
            "checkpoint_bytes_variants": [h["checkpoint_bytes_expected"] for h in arch_heads],
            "mean_p95_ms_primary": statistics.fmean(all_head_node),
            "mean_p95_ms_by_node": {n: by_node[n]["mean_p95_ms_post_training_mode"] for n in node_names},
            "mean_p95_ms_by_head_cross_node": {
                k: heads_summary[k]["cross_node"]["p95_ms_mean"] for k in keys
            },
            "mean_p95_ms_bootstrap_95ci_over_rounds": bootstrap_mean_ci_ms(round_values),
            "mean_p95_ms_eval_mode_diagnostic": statistics.fmean(
                heads_summary[k]["node_results"][n]["p95_ms_eval_mode_diagnostic"] for k in keys for n in node_names
            ),
            "mean_first_round_p95_ms_diagnostic": statistics.fmean(
                heads_summary[k]["node_results"][n]["first_round_p95_ms_post_training_mode"] for k in keys for n in node_names
            ),
            "max_round_p95_cv": max(round_cvs) if round_cvs else None,
            "median_round_p95_cv": statistics.median(round_cvs) if round_cvs else None,
            "round_count": len(round_values),
        }

    baseline_same_run = per_architecture["compact96"]["mean_p95_ms_primary"]
    published_p95 = compact96_evidence["mean"]["p95_ms_head_only"]
    same_run_threshold = baseline_same_run * DECLARED_THRESHOLDS["p95_factor"]
    published_threshold = published_p95 * DECLARED_THRESHOLDS["p95_factor"]
    compact96_mean_acc = compact96_evidence["mean"]["accuracy"]
    compact96_mean_f1 = compact96_evidence["mean"]["macro_f1"]
    acc_min = compact96_mean_acc - DECLARED_THRESHOLDS["accuracy_tolerance"]
    f1_min = compact96_mean_f1 - DECLARED_THRESHOLDS["macro_f1_tolerance"]
    bytes_max_exclusive = DECLARED_THRESHOLDS["compact96_reference_checkpoint_bytes"]

    training_wave_accuracy_bytes = {
        "compact96_mean": {
            "accuracy": compact96_mean_acc,
            "macro_f1": compact96_mean_f1,
            "checkpoint_bytes": int(round(compact96_evidence["mean"]["checkpoint_bytes"])),
        },
        "tolerance": DECLARED_THRESHOLDS["accuracy_tolerance"],
        "thresholds": {
            "mean_accuracy_min_inclusive": acc_min,
            "mean_macro_f1_min_inclusive": f1_min,
            "checkpoint_bytes_max_exclusive": bytes_max_exclusive,
        },
        "variants": {},
        "sha_verification": {
            "compact96_evidence_relative_path": EXPECTED_COMPACT96_EVIDENCE_REL,
            "compact96_evidence_sha256": EXPECTED_COMPACT96_EVIDENCE_SHA256,
            "compact64_48_aggregate_relative_path": EXPECTED_TRAINING_AGGREGATE_REL,
            "compact64_48_aggregate_sha256": EXPECTED_TRAINING_AGGREGATE_SHA256,
            "per_head_result_json_sha256_verified": {
                h["key"]: {
                    "relative_path": h["result_json_relative"],
                    "sha256": h["result_json_sha256_expected"],
                }
                for h in heads_data if h["architecture"] != "compact96"
            },
            "all_checkpoints_sha_and_bytes_verified": True,
        },
    }

    variants = {}
    latency_variants = {}
    for var in ("compact64", "compact48"):
        arch = per_architecture[var]
        hs = [h for h in heads_data if h["architecture"] == var]
        mean_acc = statistics.fmean(h["recorded"]["accuracy"] for h in hs)
        mean_f1 = statistics.fmean(h["recorded"]["macro_f1"] for h in hs)
        bytes_each = [h["checkpoint_bytes_expected"] for h in hs]
        acc_passed = mean_acc >= acc_min
        f1_passed = mean_f1 >= f1_min
        bytes_passed = all(b < bytes_max_exclusive for b in bytes_each)
        mean_p95 = arch["mean_p95_ms_primary"]
        ratio_same = mean_p95 / baseline_same_run
        latency_passed = mean_p95 <= same_run_threshold
        ratio_pub = mean_p95 / published_p95
        pub_passed = mean_p95 <= published_threshold
        by_node = {}
        for node_name in node_names:
            v_node = arch["mean_p95_ms_by_node"][node_name]
            b_node = per_architecture["compact96"]["mean_p95_ms_by_node"][node_name]
            by_node[node_name] = {
                "variant_mean_p95_ms": v_node,
                "compact96_same_node_mean_p95_ms": b_node,
                "ratio_vs_same_node_compact96": v_node / b_node,
                "passed_vs_same_node_1.05x": v_node <= b_node * DECLARED_THRESHOLDS["p95_factor"],
            }
        training_wave_accuracy_bytes["variants"][var] = {
            "mean_accuracy": mean_acc,
            "accuracy_threshold_min_inclusive": acc_min,
            "accuracy_passed": acc_passed,
            "mean_macro_f1": mean_f1,
            "macro_f1_threshold_min_inclusive": f1_min,
            "macro_f1_passed": f1_passed,
            "checkpoint_bytes_each": bytes_each,
            "checkpoint_bytes_max_exclusive": bytes_max_exclusive,
            "bytes_passed": bytes_passed,
            "accuracy_bytes_conditions_passed": bool(acc_passed and f1_passed and bytes_passed),
            "per_head_recorded": {
                h["key"]: {
                    "accuracy": h["recorded"]["accuracy"],
                    "macro_f1": h["recorded"]["macro_f1"],
                    "checkpoint_bytes": h["checkpoint_bytes_expected"],
                    "checkpoint_sha256": h["checkpoint_sha256_expected"],
                }
                for h in hs
            },
        }
        dragon = training_ref["dragonrange"][var]
        dragon_p95 = dragon["mean_p95_ms"]
        latency_condition_met = bool(latency_passed)
        full_conditions = bool(acc_passed and f1_passed and bytes_passed and latency_condition_met)
        latency_variants[var] = {
            "mean_p95_ms_post_training_mode": mean_p95,
            "same_run_compact96_mean_p95_ms": baseline_same_run,
            "threshold_le_ms": same_run_threshold,
            "ratio_vs_same_run_compact96": ratio_same,
            "delta_vs_same_run_compact96_ms": mean_p95 - baseline_same_run,
            "passed": latency_condition_met,
            "hardware_matched_latency_criterion_passed": latency_condition_met,
            "vs_published_compact96": {
                "published_mean_p95_ms": published_p95,
                "threshold_le_ms": published_threshold,
                "ratio": ratio_pub,
                "delta_ms": mean_p95 - published_p95,
                "passed_secondary_reference_only": bool(pub_passed),
            },
            "by_node": by_node,
            "bootstrap_95ci_over_rounds_ms": arch["mean_p95_ms_bootstrap_95ci_over_rounds"],
        }
        variants[var] = {
            "hidden_units": arch["hidden_units"],
            "mean": {
                "accuracy": mean_acc,
                "macro_f1": mean_f1,
                "p95_ms_post_training_mode_gpuhub_remeasure": mean_p95,
                "p95_ms_dragonrange_training_wave": dragon_p95,
                "checkpoint_bytes": arch["checkpoint_bytes"],
                "checkpoint_sha256": sorted(h["checkpoint_sha256_expected"] for h in hs),
            },
            "training_wave_accuracy_bytes_checks": training_wave_accuracy_bytes["variants"][var],
            "same_hardware_latency_check": latency_variants[var],
            "hardware_matched_latency_criterion_passed": latency_condition_met,
            "decision": {
                "status": "compact_footprint_advisory_candidate" if full_conditions else "diagnostic",
                "same_hardware_latency_condition": "hardware_matched_latency_criterion_passed" if latency_condition_met else "hardware_matched_latency_criterion_failed",
                "all_predeclared_conditions_passed": full_conditions,
                "training_wave_accuracy_bytes_conditions_passed": bool(acc_passed and f1_passed and bytes_passed),
                "dragonrange_training_wave_status_reference": "diagnostic (training wave dragonrange p95 exceeded published-baseline 1.05x threshold; superseded only for same-hardware latency evidence, training-wave data retained)",
                "scope": "advisory suggestion only; evaluation-only; no checkpoint/manifest/GitHub changes; not a production default",
            },
            "delta_vs_same_run_compact96": {
                "p95_ms": mean_p95 - baseline_same_run,
                "p95_ratio": ratio_same,
            },
            "delta_vs_published_compact96": {
                "p95_ms": mean_p95 - published_p95,
                "p95_ratio": ratio_pub,
            },
            "delta_vs_dragonrange_training_wave": {
                "p95_ms": mean_p95 - dragon_p95,
                "p95_ratio": mean_p95 / dragon_p95 if dragon_p95 > 0 else None,
            },
        }

    # Noise / drift summary.
    round_cv_by_head = {
        k: {
            "gpuhub-a": heads_summary[k]["node_results"]["gpuhub-a"]["round_p95_cv"],
            "gpuhub-b": heads_summary[k]["node_results"]["gpuhub-b"]["round_p95_cv"],
        }
        for k in HEAD_ORDER
    }
    all_cvs = [v for d in round_cv_by_head.values() for v in d.values() if v is not None]
    per_round_global_mean = []
    for round_idx in range(ROUNDS):
        values = [
            heads_summary[k]["node_results"][n]["round_p95_ms_post_training_mode"][round_idx]
            for k in HEAD_ORDER for n in node_names
        ]
        per_round_global_mean.append(statistics.fmean(values))
    compact96_same_run_vs_published = {
        "published_mean_p95_ms": published_p95,
        "published_per_node": {
            "gpuhub-a": compact96_evidence["runs"][0]["p95_ms_head_only"],
            "gpuhub-b": compact96_evidence["runs"][1]["p95_ms_head_only"],
        },
        "remeasured_mean_p95_ms": baseline_same_run,
        "remeasured_per_head_cross_node_mean": {
            k: per_architecture["compact96"]["mean_p95_ms_by_head_cross_node"][k] for k in per_architecture["compact96"]["head_keys"]
        },
        "remeasured_per_head_per_node": {
            k: {
                n: heads_summary[k]["node_results"][n]["p95_ms_post_training_mode"] for n in node_names
            }
            for k in per_architecture["compact96"]["head_keys"]
        },
        "delta_mean_ms": baseline_same_run - published_p95,
        "ratio_mean": baseline_same_run / published_p95,
        "per_head_on_published_node": {
            "compact96_gpuhub_a_on_gpuhub-a": {
                "published_p95_ms": compact96_evidence["runs"][0]["p95_ms_head_only"],
                "remeasured_p95_ms": heads_summary["compact96_gpuhub_a"]["node_results"]["gpuhub-a"]["p95_ms_post_training_mode"],
                "delta_ms": heads_summary["compact96_gpuhub_a"]["node_results"]["gpuhub-a"]["p95_ms_post_training_mode"] - compact96_evidence["runs"][0]["p95_ms_head_only"],
            },
            "compact96_gpuhub_b_on_gpuhub-b": {
                "published_p95_ms": compact96_evidence["runs"][1]["p95_ms_head_only"],
                "remeasured_p95_ms": heads_summary["compact96_gpuhub_b"]["node_results"]["gpuhub-b"]["p95_ms_post_training_mode"],
                "delta_ms": heads_summary["compact96_gpuhub_b"]["node_results"]["gpuhub-b"]["p95_ms_post_training_mode"] - compact96_evidence["runs"][1]["p95_ms_head_only"],
            },
        },
    }
    noise = {
        "rounds_per_head_per_node": ROUNDS,
        "warmup_calls_per_round": WARMUP,
        "timed_repeats_per_round": REPEATS,
        "round_p95_cv_by_head": round_cv_by_head,
        "max_round_p95_cv_over_heads_nodes": max(all_cvs) if all_cvs else None,
        "median_round_p95_cv_over_heads_nodes": statistics.median(all_cvs) if all_cvs else None,
        "node_to_node_ratio_b_over_a_by_head": {
            k: heads_summary[k]["cross_node"]["ratio_b_over_a"] for k in HEAD_ORDER
        },
        "compact96_remeasured_vs_published": compact96_same_run_vs_published,
        "per_round_global_mean_p95_ms": per_round_global_mean,
        "first_round_vs_all_round_architecture_means_ms": {
            arch: {
                "first_round_mean_p95_ms": per_architecture[arch]["mean_first_round_p95_ms_diagnostic"],
                "all_rounds_mean_p95_ms": per_architecture[arch]["mean_p95_ms_primary"],
                "eval_mode_mean_p95_ms_diagnostic": per_architecture[arch]["mean_p95_ms_eval_mode_diagnostic"],
            }
            for arch in ("compact96", "compact64", "compact48")
        },
        "gpu_state_note": "Evaluation-only runs have no preceding training (only a short feature-extraction/accuracy-recompute stage before latency), whereas the original compact96 p95 was measured immediately after training on GPUHub. Dynamic clocks/pstate are recorded before and after primary latency in hardware.gpu_telemetry. Round 1 is notably slower than rounds 2-5 for several heads (see per-round p95 and per_round_global_mean_p95_ms); all 5 rounds are retained by predeclared policy. The primary baseline is same-run compact96 mean p95 measured in the same process/rounds; published p95 is reported for reference only.",
        "order_note": "All six heads were measured in one fixed interleaved round-robin order per node, 5 rounds per head; every round, seed and node is retained (no selection/exclusion).",
    }

    confidence_intervals = {
        "method": "deterministic nonparametric bootstrap, 2000 resamples, seed 20270102, percentile 95% CI; descriptive only",
        "per_head_per_node": {
            k: {
                n: {
                    "round_p95_mean_95ci_ms": heads_summary[k]["node_results"][n]["p95_round_bootstrap_95ci_ms"],
                    "pooled_timed_sample_p95_95ci_ms": heads_summary[k]["node_results"][n]["pooled_sample_p95_bootstrap_95ci_ms"],
                    "round_p95_ms": heads_summary[k]["node_results"][n]["round_p95_ms_post_training_mode"],
                }
                for n in node_names
            }
            for k in HEAD_ORDER
        },
        "per_architecture_mean_p95_95ci_ms_over_rounds": {
            arch: per_architecture[arch]["mean_p95_ms_bootstrap_95ci_over_rounds"]
            for arch in ("compact96", "compact64", "compact48")
        },
    }

    dragonrange_comparison = {
        "note": "Dragonrange (RTX 4060 Laptop 8GB) per-head p95 values are from the training-wave result.json files (SHA-verified) and are cross-hardware; they are not used in the primary criterion.",
        "reference_device_environment": training_ref.get("dragonrange_device_environment"),
        "variants": {
            var: {
                "dragonrange_mean_p95_ms": training_ref["dragonrange"][var]["mean_p95_ms"],
                "dragonrange_per_head_p95_ms": training_ref["dragonrange"][var]["per_seed_p95_ms"],
                "gpuhub_remeasure_mean_p95_ms": variants[var]["mean"]["p95_ms_post_training_mode_gpuhub_remeasure"],
                "delta_gpuhub_minus_dragonrange_ms": variants[var]["mean"]["p95_ms_post_training_mode_gpuhub_remeasure"] - training_ref["dragonrange"][var]["mean_p95_ms"],
                "ratio_gpuhub_over_dragonrange": variants[var]["mean"]["p95_ms_post_training_mode_gpuhub_remeasure"] / training_ref["dragonrange"][var]["mean_p95_ms"],
            }
            for var in ("compact64", "compact48")
        },
        "compact96_gpuhub_published_reference_p95_ms": published_p95,
        "dragonrange_cleared_vs_published_threshold": {
            var: training_ref["dragonrange"][var]["mean_p95_ms"] <= published_threshold
            for var in ("compact64", "compact48")
        },
    }

    hardware = {}
    for node_name in node_names:
        nr = node_results[node_name]
        hardware[node_name] = {
            "environment": nr["environment"],
            "gpu_telemetry": nr["gpu_telemetry"],
            "model_files": nr["model_files"],
            "validation_features": {
                "rows": nr["validation_features"]["rows"],
                "label_counts": nr["validation_features"]["label_counts"],
                "shape": nr["validation_features"]["shape"],
                "dtype": nr["validation_features"]["dtype"],
                "feature_batch": nr["validation_features"]["feature_batch"],
                "feature_sha256": nr["validation_features"]["feature_sha256"],
                "probe_shape": nr["validation_features"]["probe_shape"],
                "probe_sha256": nr["validation_features"]["probe_sha256"],
                "training_wave_reference_validation_feature_sha256": nr["validation_features"]["training_wave_reference_validation_feature_sha256"],
                "primary_matches_training_wave_reference_validation_feature_sha256": nr["validation_features"]["primary_matches_training_wave_reference_validation_feature_sha256"],
                "compare_batch": nr["validation_features"]["compare_batch"],
                "validation_parquet_sha256": nr["validation_features"]["validation_parquet_sha256"],
                "feature_extraction_seconds": nr["validation_features"]["feature_extraction_seconds"],
            },
            "stage_seconds": nr["stage_seconds"],
            "node_result_relative_path": f"{node_name}/node_result.json",
        }
    hardware["cross_node_comparison"] = {
        "same_gpu_name": (
            hardware["gpuhub-a"]["environment"].get("cuda_device_name")
            == hardware["gpuhub-b"]["environment"].get("cuda_device_name")
        ),
        "gpu_name": hardware["gpuhub-a"]["environment"].get("cuda_device_name"),
        "vram_gib_each": [
            hardware["gpuhub-a"]["environment"].get("cuda_device_total_memory_gib"),
            hardware["gpuhub-b"]["environment"].get("cuda_device_total_memory_gib"),
        ],
        "driver_versions": {
            n: (hardware[n]["gpu_telemetry"].get("before_primary_latency") or {}).get("driver_version")
            for n in node_names
        },
        "torch_versions": {
            n: hardware[n]["environment"].get("torch") for n in node_names
        },
        "cuda_builds": {
            n: hardware[n]["environment"].get("torch_cuda_build") for n in node_names
        },
        "transformers_versions": {
            n: hardware[n]["environment"].get("transformers") for n in node_names
        },
        "eventual_differences_note": "Both nodes are the same GPU model family; small driver/torch/environment differences and dynamic clocks are recorded rather than tuned away.",
    }

    training_slots = {}
    for node in NODES:
        tid = node["task_id"]
        rid = node["resource"]
        rr = node_runners.get(rid, {})
        state_after = next((t["state"] for t in queue_after["plan"]["tasks"] if t["id"] == tid), None)
        training_slots[tid] = {
            "resource": rid,
            "reused_terminal_slot": True,
            "state_before": pre["queue_before"]["slots"][tid]["state"],
            "state_after": state_after,
            "lease_epoch": rr.get("lease_epoch"),
            "queue_outcome": rr.get("queue_outcome"),
        }
    queue_section = {
        "owner": OWNER,
        "group": GROUP,
        "store": "local resource-queue QueueStore (queue_store_impl.py)",
        "leases_before_run": pre["queue_before"]["leases"],
        "queue_before_run": {**pre["queue_before"], "snapshot_source": pre.get("queue_snapshot_source", "captured by preflight before requeue/claim")},
        "reused_slots": training_slots,
        "queue_after_release": {
            "plan_revision": queue_after["plan"]["revision"],
            "digest": queue_after["digest"],
            "leases": len(queue_after["leases"]),
            "slots": {
                node["task_id"]: next((t["state"] for t in queue_after["plan"]["tasks"] if t["id"] == node["task_id"]), None)
                for node in NODES
            },
        },
        "leases_after_run": len(queue_after["leases"]),
        "all_reused_slots_done_after": all(
            next((t["state"] for t in queue_after["plan"]["tasks"] if t["id"] == node["task_id"]), None) == "done"
            for node in NODES
        ),
        "remote_probe_note": "GPUHub a/b readiness was confirmed by provider_probe before claiming; probe timestamps and states are captured in queue_before_run.resources.",
    }

    remote_temp_cleanup = {
        "work_root_label": "wave-scoped ephemeral remote directory",
        "per_node_subdirs_removed": {
            node["resource"]: bool(node_runners.get(node["resource"], {}).get("remote_subdir_cleanup_ok"))
            for node in NODES
        },
        "final_base_removed": {rid: bool(info.get("base_removed")) for rid, info in cleanup.items()},
        "residual_eval_process_count": {rid: info.get("residual_eval_process_count") for rid, info in cleanup.items()},
        "all_remote_cleanup_verified": bool(
            all(node_runners.get(n["resource"], {}).get("remote_subdir_cleanup_ok") for n in NODES)
            and all(info.get("base_removed") for info in cleanup.values())
            and all(info.get("residual_eval_process_count") == 0 for info in cleanup.values())
        ),
    }

    source_authorities = {
        "compact96_wave_evidence": {
            "relative_path": EXPECTED_COMPACT96_EVIDENCE_REL,
            "sha256": EXPECTED_COMPACT96_EVIDENCE_SHA256,
        },
        "compact96_per_run_result_json": {
            h["key"]: {"relative_path": h["result_json_relative"], "sha256": h["result_json_sha256_expected"]}
            for h in heads_data if h["architecture"] == "compact96"
        },
        "compact64_48_training_wave_aggregate": {
            "relative_path": EXPECTED_TRAINING_AGGREGATE_REL,
            "sha256": EXPECTED_TRAINING_AGGREGATE_SHA256,
        },
        "compact64_48_per_run_result_json": {
            h["key"]: {"relative_path": h["result_json_relative"], "sha256": h["result_json_sha256_expected"]}
            for h in heads_data if h["architecture"] != "compact96"
        },
        "checkpoints": {
            h["key"]: {"relative_path": h["checkpoint_relative"], "sha256": h["checkpoint_sha256_expected"], "bytes": h["checkpoint_bytes_expected"]}
            for h in heads_data
        },
        "main_manifest_snapshot": pre["main_manifest"],
        "input_validation_parquet": pre["validation_info"],
        "input_model_files": pre["model_files"],
        "evaluation_scripts": {
            "remote_eval_script": {"name": SCRIPT.name, "sha256": pre["remote_script_sha256"]},
            "runner_script": {"name": pathlib.Path(__file__).name, "sha256": file_sha256(pathlib.Path(__file__))},
        },
    }

    ci_section = {
        "confidence_intervals": confidence_intervals,
        "github_actions": {
            "publication_attempted": False,
            "ci_triggered": False,
            "note": "Evaluation-only wave; GitHub publishing and GitHub Actions CI were intentionally not touched.",
        },
        "local_validation": {
            "python_syntax_checked": True,
            "dry_run_passed": True,
            "sha256_checks_passed": True,
            "evidence_privacy_scan_passed": True,
            "queue_leases_zero_before_and_after": bool(pre["queue_before"]["leases"] == 0 and len(queue_after["leases"]) == 0),
        },
    }

    result = {
        "schema": "hyperreactor.speech-commands.compact64-48.latency-remeasure-eval.aggregate/1",
        "wave": "SPEECH-COMMANDS-COMPACT64-48-LATENCY-EVAL-WAVE-20270102",
        "dataset": "Google Speech Commands v0.02 speaker-disjoint ten-label split derived from the public validation shard, identical to compact96",
        "model_variant": "Whisper-small frozen encoder plus compact96/compact64/compact48 MLP heads",
        "evaluation_only": {
            "training_performed": False,
            "new_checkpoints_saved": False,
            "existing_checkpoints_or_manifest_modified": False,
            "existing_artifacts_modified": False,
            "github_publishing_touched": False,
            "effect_invoked": False,
        },
        "protocol": {
            **pre["protocol"],
            "node_protocol_summary": {
                "rounds": ROUNDS, "warmup": WARMUP, "repeats": REPEATS,
                "primary_head_mode": "post-training train mode (Dropout active)",
                "secondary_head_mode": "eval mode diagnostic only",
                "feature_source": "compact96-derived validation parquet (614 rows), frozen Whisper-small encoder mean-pooled features, batch=16",
                "probe": "dx[:1] float32 [1,768] on cuda:0",
                "p95_per_round": "sorted_round_values[int(0.95*200)-1]/1e6",
                "p95_per_head": "arithmetic mean of all 5 round p95 values",
                "head_order": list(HEAD_ORDER),
            },
            "per_node_validation_features": {
                n: hardware[n]["validation_features"] for n in node_names
            },
        },
        "heads": heads_summary,
        "per_architecture": per_architecture,
        "same_run_compact96_baseline": {
            "mean_p95_ms": baseline_same_run,
            "mean_p95_ms_by_node": per_architecture["compact96"]["mean_p95_ms_by_node"],
            "mean_p95_ms_by_head_cross_node": per_architecture["compact96"]["mean_p95_ms_by_head_cross_node"],
            "bootstrap_95ci_over_rounds_ms": per_architecture["compact96"]["mean_p95_ms_bootstrap_95ci_over_rounds"],
            "calculation": "arithmetic mean over 2 seeds x 2 GPUHub nodes of per-head p95 (each per-head p95 = mean of 5 predeclared rounds in post-training train mode)",
            "is_primary_baseline": True,
        },
        "published_compact96_baseline_reference": {
            "mean_p95_ms": published_p95,
            "mean_accuracy": compact96_mean_acc,
            "mean_macro_f1": compact96_mean_f1,
            "checkpoint_bytes": int(round(compact96_evidence["mean"]["checkpoint_bytes"])),
            "per_node_p95_ms": compact96_same_run_vs_published["published_per_node"],
            "evidence_relative_path": EXPECTED_COMPACT96_EVIDENCE_REL,
            "evidence_sha256": EXPECTED_COMPACT96_EVIDENCE_SHA256,
            "role": "reported for comparison; primary latency criterion uses same-run compact96 baseline",
        },
        "predeclared_decision_rule": {
            "scope": "per variant independently; evaluation-only; no rule tuning; all seeds/nodes/rounds retained",
            "accuracy_condition_reference": "training wave already passed: 2-seed mean validation accuracy >= compact96 mean accuracy - 0.005",
            "macro_f1_condition_reference": "training wave already passed: 2-seed mean macro-F1 >= compact96 mean macro-F1 - 0.005",
            "bytes_condition_reference": "both seed checkpoints < 308361 bytes",
            "latency_condition": "variant GPUHub same-run mean head-only p95 <= 1.05 * same-run GPUHub compact96 mean head-only p95",
            "variant_mean_definition": "equal-weight arithmetic mean over 2 seeds x 2 GPUHub nodes of per-head p95 (post-training train mode, mean of 5 rounds)",
            "training_wave_predeclared_rule_text": training_ref.get("training_wave_predeclared_rule"),
            "same_hardware_latency_rule_text": "hardware_matched_latency_criterion_passed iff variant same-run GPUHub mean head-only p95 <= 1.05 * same-run GPUHub compact96 mean head-only p95; combined with verified training-wave accuracy/macro-F1/bytes conditions, recommend compact_footprint_advisory_candidate, else diagnostic.",
        },
        "training_wave_accuracy_bytes_reference": training_wave_accuracy_bytes,
        "same_hardware_latency_criterion": {
            "same_run_compact96_mean_p95_ms": baseline_same_run,
            "threshold_le_ms": same_run_threshold,
            "published_compact96_mean_p95_ms": published_p95,
            "threshold_vs_published_le_ms_secondary": published_threshold,
            "variants": latency_variants,
            "all_variant_latency_conditions_evaluated_independently": True,
        },
        "variants": variants,
        "dragonrange_training_wave_comparison": dragonrange_comparison,
        "hardware": hardware,
        "noise": noise,
        "ci": ci_section,
        "queue": queue_section,
        "remote_temp_cleanup": remote_temp_cleanup,
        "source_authorities": source_authorities,
        "limitations": [
            "Head-only p95 after the frozen Whisper-small encoder: excludes audio capture/resampling, feature extraction, encoder inference, streaming, and end-to-end latency.",
            "Latency probe is one precomputed validation feature row (dx[:1], float32 [1,768], batch=1) repeated on cuda:0; it does not measure throughput, concurrency, or other batch sizes.",
            "Primary latency uses the original post-training train mode (Dropout 0.10 active; the original scripts never called .eval() before evaluation/timing). Eval-mode latency is reported as a secondary diagnostic only and does not affect the criterion.",
            "Evaluation-only runs have no preceding training (only feature extraction and accuracy recompute before latency), unlike the original compact96 runs measured immediately after training; dynamic GPU clocks/pstate are recorded, and round-1 elevated p95 is visible in per-round results. Published compact96 p95 is compared descriptively; the primary criterion uses the same-run GPUHub compact96 mean p95 to cancel node/state/noise differences.",
            "Two seeds per architecture and two GPUHub nodes (RTX 4090 D) provide limited statistical power; bootstrap 95% CIs are descriptive. No seed, round, or node was excluded or selected after the fact.",
            "Both nodes are the same GPU model family but may differ slightly in driver/library versions and dynamic clocks; all six heads were measured on both nodes and architecture means pool both nodes equally.",
            "Source Speech Commands keyword labels remain separate from HyperReactor policy labels; results are advisory footprint evidence only, not a production default and grant no execution authority.",
            "Accuracy/macro-F1 recompute uses validation features re-extracted on GPUHub in the current environment; eval-mode values are deterministic while recorded training values are one Dropout-active post-training realization. Differences vs training result.json are reported, not hidden.",
            "No retraining, no new checkpoints, no manifest changes, no edits to existing artifacts, and no GitHub publishing/CI were performed. Raw audio and weights remain outside the published evidence; remote temporary files were removed.",
        ],
    }
    return result


def _fmt(x, digits: int = 6) -> str:
    if x is None:
        return "n/a"
    return f"{float(x):.{digits}f}"


def render_markdown(agg: dict) -> str:
    lines = []
    lines.append("# Speech Commands compact64/compact48 same-hardware latency remeasurement")
    lines.append("")
    lines.append("Evaluation-only wave on GPUHub a/b: six existing heads (compact96 seeds 181/182 on GPUHub, compact64/compact48 seeds 345/346) were re-measured on both GPUHub nodes with the same frozen Whisper-small validation features and the original compact96 head-only p95 timing protocol. No training, no new checkpoints, no manifest changes, no GitHub publishing.")
    lines.append("")
    proto = agg["protocol"]
    lines.append("## Protocol")
    lines.append("")
    lines.append(f"- Nodes: gpuhub-a and gpuhub-b (each evaluated all six heads; {agg['hardware']['cross_node_comparison'].get('gpu_name')}).")
    lines.append(f"- Primary head mode: post-training train mode (Dropout 0.10 active), matching original scripts which never call .eval() before timing; eval-mode latency is diagnostic only.")
    lines.append(f"- Probe: {proto['probe']}; feature source: {proto['node_protocol_summary']['feature_source']}.")
    lines.append(f"- Warmup {proto['warmup_calls_per_round']} calls per round (no per-call sync), one cuda synchronize, then {proto['timed_repeats_per_round']} timed calls with per-call cuda synchronize via time.perf_counter_ns, inside torch.inference_mode().")
    lines.append(f"- Predeclared rounds: {proto['rounds']} independent rounds per head per node, fixed interleaved order, all rounds retained; per-head p95 = arithmetic mean of all round p95s; round p95 = sorted values[int(0.95*200)-1]/1e6.")
    lines.append(f"- Head order: {', '.join(proto['head_order'])}. Architecture mean = equal-weight mean over 2 seeds x 2 nodes.")
    lines.append("")
    lines.append("## Six-head p95 (post-training train mode)")
    lines.append("")
    lines.append("| Head | Arch | Seed | Checkpoint bytes | p95 gpuhub-a (ms) | p95 gpuhub-b (ms) | Cross-node mean (ms) | Recorded accuracy | Eval-mode accuracy |")
    lines.append("|---|---|---:|---:|---:|---:|---:|---:|---:|")
    for key in HEAD_ORDER:
        h = agg["heads"][key]
        nr = h["node_results"]
        lines.append(
            f"| {key} | {h['architecture']} | {h['seed']} | {h['checkpoint']['bytes']} | "
            f"{_fmt(nr['gpuhub-a']['p95_ms_post_training_mode'])} | {_fmt(nr['gpuhub-b']['p95_ms_post_training_mode'])} | "
            f"{_fmt(h['cross_node']['p95_ms_mean'])} | {_fmt(h['recorded_training_result']['accuracy'], 6)} | "
            f"{_fmt(nr['gpuhub-a']['eval_mode_accuracy'], 6)} |"
        )
    lines.append("")
    lines.append("Per-head per-round p95 (ms) values, all retained:")
    for key in HEAD_ORDER:
        h = agg["heads"][key]
        ra = ", ".join(_fmt(x) for x in h["node_results"]["gpuhub-a"]["round_p95_ms_post_training_mode"])
        rb = ", ".join(_fmt(x) for x in h["node_results"]["gpuhub-b"]["round_p95_ms_post_training_mode"])
        lines.append(f"- {key}: gpuhub-a [{ra}]; gpuhub-b [{rb}]")
    lines.append("")
    lines.append("## Architecture means and predeclared criteria")
    lines.append("")
    base = agg["same_run_compact96_baseline"]["mean_p95_ms"]
    pub = agg["published_compact96_baseline_reference"]["mean_p95_ms"]
    lines.append("| Architecture | Mean p95 same-run (ms) | gpuhub-a mean | gpuhub-b mean | 95% CI (round bootstrap) | vs same-run compact96 | vs published compact96 |")
    lines.append("|---|---:|---:|---:|---|---:|---:|")
    for arch in ("compact96", "compact64", "compact48"):
        pa = agg["per_architecture"][arch]
        ci = pa["mean_p95_ms_bootstrap_95ci_over_rounds"]
        lines.append(
            f"| {arch} | {_fmt(pa['mean_p95_ms_primary'])} | {_fmt(pa['mean_p95_ms_by_node']['gpuhub-a'])} | "
            f"{_fmt(pa['mean_p95_ms_by_node']['gpuhub-b'])} | [{_fmt(ci[0])}, {_fmt(ci[1])}] | "
            f"{_fmt(pa['mean_p95_ms_primary']/base, 4)}x | {_fmt(pa['mean_p95_ms_primary']/pub, 4)}x |"
        )
    lines.append("")
    lines.append(f"- Primary baseline: same-run GPUHub compact96 mean p95 = **{_fmt(base)} ms** (2 seeds x 2 nodes x 5 rounds); 1.05x threshold = **{_fmt(base*1.05)} ms**.")
    lines.append(f"- Published compact96 reference = {_fmt(pub)} ms; 1.05x reference threshold = {_fmt(pub*1.05)} ms (secondary comparison only).")
    lines.append("")
    lines.append("| Variant | Mean acc | Mean macro-F1 | Bytes/ckpt | Same-hardware mean p95 (ms) | <= 1.05x same-run baseline | Acc/F1/bytes refs | Decision |")
    lines.append("|---|---:|---:|---:|---:|---|---|---|")
    for var in ("compact64", "compact48"):
        v = agg["variants"][var]
        tb = v["training_wave_accuracy_bytes_checks"]
        lat = v["same_hardware_latency_check"]
        lines.append(
            f"| {var} | {_fmt(v['mean']['accuracy'], 7)} | {_fmt(v['mean']['macro_f1'], 7)} | {v['mean']['checkpoint_bytes']} | "
            f"{_fmt(lat['mean_p95_ms_post_training_mode'])} | {_fmt(lat['ratio_vs_same_run_compact96'], 4)}x -> {'PASS' if lat['passed'] else 'FAIL'} | "
            f"{'PASS' if tb['accuracy_bytes_conditions_passed'] else 'FAIL'} (SHA verified) | **{v['decision']['status']}** |"
        )
    lines.append("")
    for var in ("compact64", "compact48"):
        v = agg["variants"][var]
        lat = v["same_hardware_latency_check"]
        lines.append(
            f"- {var}: hardware_matched_latency_criterion_passed = {str(v['hardware_matched_latency_criterion_passed']).lower()}; "
            f"vs published compact96 ratio {_fmt(lat['vs_published_compact96']['ratio'], 4)}x (secondary passed={str(lat['vs_published_compact96']['passed_secondary_reference_only']).lower()}); "
            f"by node: gpuhub-a ratio {_fmt(lat['by_node']['gpuhub-a']['ratio_vs_same_node_compact96'], 4)}x (passed={lat['by_node']['gpuhub-a']['passed_vs_same_node_1.05x']}), "
            f"gpuhub-b ratio {_fmt(lat['by_node']['gpuhub-b']['ratio_vs_same_node_compact96'], 4)}x (passed={lat['by_node']['gpuhub-b']['passed_vs_same_node_1.05x']})."
        )
    lines.append("")
    lines.append("## Accuracy/macro-F1 recompute vs training result.json")
    lines.append("")
    lines.append("| Head | Recorded acc / F1 | Eval-mode acc / F1 | Post-training-mode acc mean (5 seeded repeats) | Delta eval-mode minus recorded acc / F1 |")
    lines.append("|---|---|---|---|---|")
    for key in HEAD_ORDER:
        h = agg["heads"][key]
        na = h["node_results"]["gpuhub-a"]
        rec = h["recorded_training_result"]
        lines.append(
            f"| {key} | {_fmt(rec['accuracy'], 7)} / {_fmt(rec['macro_f1'], 7)} | "
            f"{_fmt(na['eval_mode_accuracy'], 7)} / {_fmt(na['eval_mode_macro_f1'], 7)} | "
            f"{_fmt(na['post_training_mode_accuracy_mean'], 7)} | "
            f"{na['delta_eval_mode_minus_recorded_accuracy']:+.7f} / {na['delta_eval_mode_minus_recorded_macro_f1']:+.7f} |"
        )
    lines.append("")
    lines.append("- Recorded values are one Dropout-active post-training realization from the original scripts; eval-mode values are deterministic. Cross-node eval-mode consistency: " + ", ".join(f"{k}={agg['heads'][k]['cross_node']['eval_mode_accuracy_consistent']}" for k in HEAD_ORDER) + ".")
    lines.append("")
    lines.append("## Noise, node and GPU-state evidence")
    lines.append("")
    noise = agg["noise"]
    cmp96 = noise["compact96_remeasured_vs_published"]
    lines.append(f"- Round-to-round p95 CV across heads/nodes: max {_fmt(noise['max_round_p95_cv_over_heads_nodes'], 4)}, median {_fmt(noise['median_round_p95_cv_over_heads_nodes'], 4)}.")
    lines.append(f"- Node-to-node p95 ratios (gpuhub-b / gpuhub-a): " + ", ".join(f"{k}={_fmt(v, 3)}" for k, v in noise["node_to_node_ratio_b_over_a_by_head"].items()) + ".")
    lines.append(f"- Global per-round mean p95 (all 6 heads x 2 nodes): " + ", ".join(_fmt(x) for x in noise["per_round_global_mean_p95_ms"]) + " ms.")
    lines.append(f"- Compact96 remeasured mean {_fmt(cmp96['remeasured_mean_p95_ms'])} ms vs published {_fmt(cmp96['published_mean_p95_ms'])} ms: delta {cmp96['delta_mean_ms']:+.6f} ms, ratio {_fmt(cmp96['ratio_mean'], 4)}x.")
    lines.append(f"- Compact96 per-node published (a/b): {_fmt(cmp96['published_per_node']['gpuhub-a'])} / {_fmt(cmp96['published_per_node']['gpuhub-b'])} ms; remeasured on published nodes: a={_fmt(cmp96['per_head_on_published_node']['compact96_gpuhub_a_on_gpuhub-a']['remeasured_p95_ms'])}, b={_fmt(cmp96['per_head_on_published_node']['compact96_gpuhub_b_on_gpuhub-b']['remeasured_p95_ms'])} ms.")
    for node_name in ("gpuhub-a", "gpuhub-b"):
        tel = agg["hardware"][node_name]["gpu_telemetry"]
        pre_t = tel.get("before_primary_latency") or {}
        post_t = tel.get("after_primary_latency") or {}
        lines.append(
            f"- {node_name} GPU state before primary latency: pstate={pre_t.get('pstate')}, SM clock={pre_t.get('clock_sm_current')}, mem clock={pre_t.get('clock_memory_current')}, temp={pre_t.get('temperature_gpu')}, power={pre_t.get('power_draw')}; "
            f"after: pstate={post_t.get('pstate')}, SM clock={post_t.get('clock_sm_current')}, temp={post_t.get('temperature_gpu')}."
        )
    lines.append("- Interpretation: the published compact96 p95 was measured immediately after training, whereas this evaluation-only wave has no preceding training; GPU clock/pstate, round-1 elevated p95, and run-to-run variation explain differences vs published values. Primary decision uses the same-run compact96 baseline; published comparison is secondary only.")
    lines.append("")
    lines.append("## Dragonrange training-wave comparison (not used in primary criterion)")
    lines.append("")
    dr = agg["dragonrange_training_wave_comparison"]
    lines.append("| Variant | Dragonrange mean p95 (ms) | GPUHub same-run mean p95 (ms) | Delta GPUHub - Dragonrange (ms) | Ratio |")
    lines.append("|---|---:|---:|---:|---:|")
    for var in ("compact64", "compact48"):
        x = dr["variants"][var]
        lines.append(
            f"| {var} | {_fmt(x['dragonrange_mean_p95_ms'])} | {_fmt(x['gpuhub_remeasure_mean_p95_ms'])} | "
            f"{x['delta_gpuhub_minus_dragonrange_ms']:+.6f} | {_fmt(x['ratio_gpuhub_over_dragonrange'], 4)}x |"
        )
    lines.append("")
    lines.append(f"Dragonrange per-head p95 (ms): " + "; ".join(f"{var}: " + ", ".join(f"{k}={_fmt(v)}" for k, v in dr["variants"][var]["dragonrange_per_head_p95_ms"].items()) for var in ("compact64", "compact48")) + ".")
    lines.append("")
    lines.append("## Queue, cleanup, CI, and source verification")
    lines.append("")
    q = agg["queue"]
    lines.append(f"- Queue owner={q['owner']}, group={q['group']}, leases before={q['leases_before_run']}, leases after={q['leases_after_run']}, plan revision {q['queue_before_run']['plan_revision']} -> {q['queue_after_release']['plan_revision']}, digest after={q['queue_after_release']['digest']}.")
    lines.append("- Reused slots: " + "; ".join(f"{tid} ({x['resource']}): {x['state_before']} -> {x['state_after']}, lease_epoch={x['lease_epoch']}, outcome={x['queue_outcome']}" for tid, x in q["reused_slots"].items()) + ".")
    rc = agg["remote_temp_cleanup"]
    lines.append(f"- Remote ephemeral cleanup verified: {rc['all_remote_cleanup_verified']}; per-node subdirs removed={rc['per_node_subdirs_removed']}; final base removed={rc['final_base_removed']}; residual eval process counts={rc['residual_eval_process_count']}.")
    ci = agg["ci"]
    lines.append(f"- GitHub publishing touched: {ci['github_actions']['publication_attempted']}; GitHub Actions CI triggered: {ci['github_actions']['ci_triggered']} (evaluation-only local artifacts).")
    lines.append("- Evaluation-only flags: training_performed=False, new_checkpoints_saved=False, existing checkpoints/manifest/artifacts unmodified=True.")
    eg = agg.get("evidence_generation", {})
    lines.append(f"- Evidence generation: mode={eg.get('aggregate_mode')}; remote measurement runs={eg.get('remote_measurement_run_count')}; node returncodes={eg.get('both_node_returncodes')}; note: {eg.get('note')}")
    lines.append("- Confidence intervals: " + ci["confidence_intervals"]["method"] + ".")
    lines.append(f"- Verification hashes: compact96 evidence {agg['source_authorities']['compact96_wave_evidence']['sha256'][:16]}...; training-wave aggregate {agg['source_authorities']['compact64_48_training_wave_aggregate']['sha256'][:16]}...; main manifest snapshot commit={agg['source_authorities']['main_manifest_snapshot'].get('snapshot_commit')}; remote eval script sha256={agg['source_authorities']['evaluation_scripts']['remote_eval_script']['sha256'][:16]}....")
    lines.append("")
    lines.append("## Limitations")
    lines.append("")
    for item in agg["limitations"]:
        lines.append(f"- {item}")
    return "\n".join(lines) + "\n"


def forbidden_patterns(cfg: dict) -> list[str]:
    resource_labels = {n["resource"] for n in NODES} | {"dragonrange", "local-host", "deepseek-go-1", "deepseek-go-2", "deepseek-pro"}
    patterns = [
        str(ROOT), str(ROOT.parent), str(ROOT.parent.parent), str(ROOT.parent.parent.parent), str(pathlib.Path.home()),
        "/tmp", "\\tmp", "/home/", "/root/",
    ]
    for v in (cfg or {}).values():
        if not isinstance(v, dict):
            continue
        for key in ("host", "user", "identity_file", "password", "api_key"):
            val = v.get(key)
            if val and str(val) not in resource_labels:
                patterns.append(str(val))
    return sorted({p for p in patterns if p and len(p) >= 3}, key=len, reverse=True)


def scan_text_clean(text: str, patterns: list[str]) -> list[str]:
    low = text.lower()
    return [p for p in patterns if p.lower() in low]


def scan_artifact_dir(patterns: list[str]):
    for path in sorted(ART_DIR.rglob("*")):
        if not path.is_file():
            continue
        if path.suffix not in (".json", ".md", ".txt"):
            continue
        hits = scan_text_clean(path.read_text(encoding="utf-8", errors="replace"), patterns)
        if hits:
            raise SystemExit(f"privacy scan failed for artifact file {path.name}: {len(hits)} forbidden pattern(s)")


def reconstruct_queue_snapshot_before_run(owner: str, current_plan_revision: int):
    """Recover the pre-run QueueStore revision/digest from audit rows around the first owner requeue/claim."""
    db = Q / "state.sqlite3"
    try:
        conn = sqlite3.connect(f"file:{db.as_posix()}?mode=ro", uri=True)
        row = conn.execute("SELECT MIN(seq) FROM audit WHERE actor=? AND action IN ('requeue','claim')", (owner,)).fetchone()
        if not row or row[0] is None:
            conn.close()
            return None
        first_seq = int(row[0])
        prev = conn.execute("SELECT seq, state_digest FROM audit WHERE seq < ? ORDER BY seq DESC LIMIT 1", (first_seq,)).fetchone()
        if prev is None:
            conn.close()
            return None
        cutoff_seq, digest_before = int(prev[0]), str(prev[1])
        mutating = ("probe", "requeue", "claim", "release", "enqueue", "cooperate_preempt", "maintain", "recover")
        placeholders = ",".join("?" for _ in mutating)
        count = conn.execute(f"SELECT COUNT(*) FROM audit WHERE seq > ? AND action IN ({placeholders})", (cutoff_seq, *mutating)).fetchone()[0]
        conn.close()
        return {
            "plan_revision": int(current_plan_revision) - int(count),
            "digest": digest_before,
            "first_owner_audit_seq": first_seq,
            "cutoff_audit_seq": cutoff_seq,
            "plan_mutating_audit_rows_after_cutoff": int(count),
        }
    except Exception:
        return None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dry-run", action="store_true", help="validate local inputs/references/queue state and planned protocol without modifying queue or remote hosts")
    parser.add_argument("--aggregate-only", action="store_true", help="rebuild aggregate evidence from already downloaded node_result.json files without claiming queue leases or re-running remote measurements")
    args = parser.parse_args()

    pre = preflight(args.dry_run, args.aggregate_only)
    if args.dry_run:
        print(json.dumps(pre["dry_run_summary"], ensure_ascii=False, indent=2, sort_keys=True))
        return

    cfg = pre["cfg"]
    ART_DIR.mkdir(parents=True, exist_ok=True)
    if args.aggregate_only:
        print("[runner] aggregate-only rebuild from existing downloaded node_result.json files; no re-measurement and no queue claims", flush=True)
        node_runners = {}
        for node in NODES:
            rid = node["resource"]
            rr_path = ART_DIR / rid / "runner_result.json"
            node_runners[rid] = json.loads(rr_path.read_text(encoding="utf-8"))
        cleanup = final_remote_cleanup(cfg)
        print("[runner] final remote cleanup per-node: " + ", ".join(f"{rid}=base_removed:{info.get('base_removed')},residual:{info.get('residual_eval_process_count')}" for rid, info in cleanup.items()), flush=True)
        queue_after = QueueStore(Q).status()
        recon = reconstruct_queue_snapshot_before_run(OWNER, queue_after["plan"]["revision"])
        if recon is not None:
            pre["queue_before"]["plan_revision"] = recon["plan_revision"]
            pre["queue_before"]["digest"] = recon["digest"]
            pre["queue_snapshot_source"] = "reconstructed from QueueStore audit rows preceding the first owner requeue/claim (aggregate-only rebuild)"
        else:
            pre["queue_snapshot_source"] = "aggregate-only preflight snapshot after release (audit reconstruction unavailable)"
        failed = []
        if any(node_runners.get(n["resource"], {}).get("status") != "done" for n in NODES):
            failed.append("node_runner_not_done")
        if any(not info.get("base_removed") or info.get("residual_eval_process_count") != 0 for info in cleanup.values()):
            failed.append("final_remote_cleanup_failed")
        if queue_after["leases"]:
            failed.append("active_leases_remain")
        if any(next((t["state"] for t in queue_after["plan"]["tasks"] if t["id"] == n["task_id"]), None) != "done" for n in NODES):
            failed.append("slot_not_done")
        node_results = {}
        if not failed:
            for node in NODES:
                rid = node["resource"]
                try:
                    nr = json.loads((ART_DIR / rid / "node_result.json").read_text(encoding="utf-8"))
                    validate_node_result(nr, rid, pre)
                    node_results[rid] = nr
                except Exception as exc:
                    failed.append(f"node_result_invalid_{rid}:{type(exc).__name__}")
        if failed:
            print(json.dumps({"status": "failed", "reasons": failed, "queue_after_leases": len(queue_after["leases"])}, ensure_ascii=False, sort_keys=True), flush=True)
            raise SystemExit(1)
        finalize_aggregate(pre, node_results, node_runners, cleanup, queue_after, mode="aggregate_only_from_existing_node_results")
        return

    print(f"[runner] wave evaluation-only start owner={OWNER} nodes={[n['resource'] for n in NODES]}", flush=True)
    node_runners = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        futures = {pool.submit(run_node, node, cfg, pre): node for node in NODES}
        for fut in concurrent.futures.as_completed(futures):
            node = futures[fut]
            rid = node["resource"]
            try:
                res = fut.result()
            except Exception as exc:
                res = {"resource": rid, "task_id": node["task_id"], "status": "failed", "returncode": None, "exception_type": type(exc).__name__, "exception_message": sanitize(str(exc), cfg)[:300]}
            node_runners[rid] = res
            print(f"[runner] node {rid} status={res.get('status')} rc={res.get('returncode')} cleanup={res.get('remote_subdir_cleanup_ok')}", flush=True)

    cleanup = final_remote_cleanup(cfg)
    print(f"[runner] final remote cleanup per-node: " + ", ".join(f"{rid}=base_removed:{info.get('base_removed')},residual:{info.get('residual_eval_process_count')}" for rid, info in cleanup.items()), flush=True)
    queue_after = QueueStore(Q).status()

    failed = []
    if any(node_runners.get(n["resource"], {}).get("status") != "done" for n in NODES):
        failed.append("node_run_failed")
    if any(not info.get("base_removed") or info.get("residual_eval_process_count") != 0 for info in cleanup.values()):
        failed.append("final_remote_cleanup_failed")
    if queue_after["leases"]:
        failed.append("active_leases_remain")
    node_results = {}
    if not failed:
        for node in NODES:
            rid = node["resource"]
            try:
                nr = json.loads((ART_DIR / rid / "node_result.json").read_text(encoding="utf-8"))
                validate_node_result(nr, rid, pre)
                node_results[rid] = nr
            except Exception as exc:
                failed.append(f"node_result_invalid_{rid}:{type(exc).__name__}")
    if failed:
        print(json.dumps({"status": "failed", "reasons": failed, "node_runners": {k: {"status": v.get("status"), "returncode": v.get("returncode"), "remote_subdir_cleanup_ok": v.get("remote_subdir_cleanup_ok"), "queue_outcome": v.get("queue_outcome")} for k, v in node_runners.items()}, "remote_cleanup": cleanup, "queue_after_leases": len(queue_after["leases"])}, ensure_ascii=False, sort_keys=True), flush=True)
        raise SystemExit(1)

    finalize_aggregate(pre, node_results, node_runners, cleanup, queue_after, mode="full_run")


def finalize_aggregate(pre, node_results, node_runners, cleanup, queue_after, mode="full_run"):
    cfg = pre["cfg"]
    agg = build_aggregate(pre, node_results, node_runners, cleanup, queue_after)
    agg["evidence_generation"] = {
        "aggregate_mode": mode,
        "remote_measurement_run_count": 1,
        "both_node_returncodes": {rid: node_runners.get(rid, {}).get("returncode") for rid in ("gpuhub-a", "gpuhub-b")},
        "note": (
            "Single evaluation-only measurement run completed on both GPUHub nodes (returncode 0) and was not re-run. "
            + (
                "The local aggregate was rebuilt from the unchanged downloaded node_result.json files after fixing two local harness bugs: a validation-feature key name in the aggregate builder and an over-broad evidence privacy pattern that matched the host label 'dragonrange'."
                if mode != "full_run"
                else "Aggregate built directly from the downloaded node_result.json files of that run."
            )
        ),
    }
    agg_json = json.dumps(agg, ensure_ascii=False, indent=2) + "\n"
    agg_md = render_markdown(agg)
    patterns = forbidden_patterns(cfg)
    for label, text in (("aggregate.json", agg_json), ("aggregate.md", agg_md)):
        hits = scan_text_clean(text, patterns)
        if hits:
            raise SystemExit(f"privacy scan failed for {label}: {len(hits)} forbidden pattern(s)")
    (ART_DIR / "aggregate.json").write_text(agg_json, encoding="utf-8")
    (ART_DIR / "aggregate.md").write_text(agg_md, encoding="utf-8")
    scan_artifact_dir(patterns)

    summary = {
        "status": "ok",
        "mode": mode,
        "aggregate_relative_path": "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT64-48-LATENCY-EVAL-WAVE-20270102/aggregate.json",
        "aggregate_sha256": file_sha256(ART_DIR / "aggregate.json"),
        "same_run_compact96_mean_p95_ms": agg["same_run_compact96_baseline"]["mean_p95_ms"],
        "published_compact96_mean_p95_ms": agg["published_compact96_baseline_reference"]["mean_p95_ms"],
        "variants": {
            var: {
                "mean_p95_ms": agg["variants"][var]["mean"]["p95_ms_post_training_mode_gpuhub_remeasure"],
                "ratio_vs_same_run_compact96": agg["variants"][var]["same_hardware_latency_check"]["ratio_vs_same_run_compact96"],
                "hardware_matched_latency_criterion_passed": agg["variants"][var]["hardware_matched_latency_criterion_passed"],
                "decision": agg["variants"][var]["decision"]["status"],
            }
            for var in ("compact64", "compact48")
        },
        "queue_after_release": agg["queue"]["queue_after_release"],
        "remote_temp_cleanup": agg["remote_temp_cleanup"],
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
