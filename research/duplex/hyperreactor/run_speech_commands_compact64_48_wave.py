"""Run the Speech Commands compact64/compact48 footprint Pareto wave on dragonrange.

New wave-only runner. GPUHub a/b SSH became unreachable during preflight; under
lead redirection this runner executes seeds 345 then 346 sequentially on the
queue-ready dragonrange Windows GPU host, one lease at a time, reusing two
terminal dragonrange queue slots. It uploads the public validation shard and the
local frozen Whisper-small model into a temporary remote work directory, derives
the same speaker-disjoint ten-label split that compact96 used (verified by exact
parquet SHA-256), trains compact64 and compact48 sequentially on one shared
in-memory frozen-encoder feature cache per seed, downloads result.json/result.pt,
cleans the remote temporary work directory, releases each lease, and writes
aggregate evidence plus a Markdown summary inside the wave artifact directory.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import pathlib
import sys
import time

import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
Q = ROOT.parent / "resource-queue"
sys.path.insert(0, str(Q))
from queue_store_impl import QueueStore

CFG_PATH = pathlib.Path.home() / ".hyperreactor" / "resource-queue" / "providers.local.json"
MODEL = ROOT.parent / "hf-cache" / "whisper-small"
PUBLIC_VALIDATION_SOURCE = ROOT.parent / "speech-commands-v0.02" / "validation-00000-of-00001.parquet"
DATA_TRAIN_SOURCE = ROOT.parent / "model-training-20261231" / "speech-trigger-train.parquet"
DATA_VALIDATION_SOURCE = ROOT.parent / "model-training-20261231" / "speech-trigger-validation.parquet"
SCRIPT = ROOT / "speech_commands_compact64_48_head.py"
ARTIFACT_DIR = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102"
OWNER = "codex-speech-compact-20270102"
GROUP = "model-training"
RESOURCE = "dragonrange"
RUN_SEEDS = [
    (345, "dragonrange-specialist-deploy-smoke-20270101"),
    (346, "dragonrange-base-models-smoke-retry1-20270101"),
]
VARIANTS = ("compact64", "compact48")
HIDDENS = "64,48"
EPOCHS = 25
BATCH = 8
MAX_PER_CLASS = 500
LABELS = "0,1,2,3,4,5,6,7,8,9"
CPU_THREADS = 4
REMOTE_DIR_NAME = "hr-speech-compact64-48-20270102"
EXPECTED_SOURCE_SHA256 = "06683ef0761319a415ee516939c64b9b7a20be0b6bb17ce8d2b6e36abe373a46"
EXPECTED_TRAIN_SHA256 = "9393ac11a3b04b0405b3271d0403568ce92e7dd0ee4d4459b8046b95261f86bf"
EXPECTED_VALIDATION_SHA256 = "cf05afd51d68ebbafd4b7e23d3d980eecd7a90649b0a6b196582a85117c2c760"
EXPECTED_DATA_SHA256 = "fe3315a7588b03330c8546d0f7e1a9b6972a5e5ea767da823ced3aba68cf92b8"
COMPACT96_DECLARED = {
    "accuracy": 0.9690553746,
    "macro_f1": 0.9697768642,
    "p95_ms_head_only_after_frozen_encoder": 0.1381125,
    "checkpoint_bytes": 308361,
}
BASELINE_256_REFERENCE = {
    "accuracy": 0.974756,
    "macro_f1": 0.975024,
    "p95_ms_head_only_after_frozen_encoder": 0.154144,
    "checkpoint_bytes": 806921,
}
RULE_TOLERANCE = 0.005
P95_NOISE_FACTOR = 1.05

DATA_PREP_SCRIPT = """from __future__ import annotations
import argparse, hashlib, json
from pathlib import Path
import pyarrow as pa
import pyarrow.parquet as pq

def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()

def is_train(speaker):
    return int(hashlib.sha256(str(speaker).encode("utf-8")).hexdigest()[:8], 16) % 5 != 0

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--source", required=True)
    p.add_argument("--train-out", required=True)
    p.add_argument("--validation-out", required=True)
    p.add_argument("--expected-train-sha256", required=True)
    p.add_argument("--expected-validation-sha256", required=True)
    args = p.parse_args()
    table = pq.read_table(args.source)
    rows = table.to_pylist()
    labels = set(range(10))
    selected = [r for r in rows if int(r["label"]) in labels and r.get("speaker_id")]
    train = [r for r in selected if is_train(r["speaker_id"])]
    validation = [r for r in selected if not is_train(r["speaker_id"])]
    for out in (args.train_out, args.validation_out):
        Path(out).parent.mkdir(parents=True, exist_ok=True)
    pq.write_table(pa.Table.from_pylist(train, schema=table.schema), args.train_out, compression="zstd")
    pq.write_table(pa.Table.from_pylist(validation, schema=table.schema), args.validation_out, compression="zstd")
    train_sha = sha256(Path(args.train_out))
    validation_sha = sha256(Path(args.validation_out))
    train_counts = {str(k): sum(int(r["label"]) == k for r in train) for k in range(10)}
    validation_counts = {str(k): sum(int(r["label"]) == k for r in validation) for k in range(10)}
    summary = {
        "source_rows": table.num_rows,
        "selected_rows": len(selected),
        "train_rows": len(train),
        "validation_rows": len(validation),
        "train_speakers": len({r["speaker_id"] for r in train}),
        "validation_speakers": len({r["speaker_id"] for r in validation}),
        "speaker_overlap": len({r["speaker_id"] for r in train} & {r["speaker_id"] for r in validation}),
        "train_label_counts": train_counts,
        "validation_label_counts": validation_counts,
        "train_sha256": train_sha,
        "validation_sha256": validation_sha,
        "expected_train_sha256": args.expected_train_sha256,
        "expected_validation_sha256": args.expected_validation_sha256,
        "matches_compact96_data_hashes": train_sha == args.expected_train_sha256 and validation_sha == args.expected_validation_sha256,
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True))
    if train_sha != args.expected_train_sha256:
        raise SystemExit("derived train parquet sha256 mismatch vs compact96 data")
    if validation_sha != args.expected_validation_sha256:
        raise SystemExit("derived validation parquet sha256 mismatch vs compact96 data")

if __name__ == "__main__":
    main()
"""

PROBE_ENV_SCRIPT = """import json, shutil, sys
import pyarrow, torch, transformers
props = torch.cuda.get_device_properties(0) if torch.cuda.is_available() else None
print(json.dumps({
    "python": sys.version.split()[0],
    "torch": torch.__version__,
    "cuda_available": bool(torch.cuda.is_available()),
    "cuda_version": torch.version.cuda,
    "gpu_name": props.name if props else None,
    "gpu_vram_gib": round(props.total_memory / (1024 ** 3), 2) if props else None,
    "transformers": transformers.__version__,
    "pyarrow": pyarrow.__version__,
    "disk_free_gib": round(shutil.disk_usage("C:/").free / (1024 ** 3), 2),
}, ensure_ascii=False, sort_keys=True))
"""


def file_sha256(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def load_cfg():
    return json.loads(CFG_PATH.read_text(encoding="utf-8"))


def sanitize(text, cfg=None, extra=None) -> str:
    if text is None:
        return ""
    s = str(text)
    cfgs = cfg or {}
    replacements = [str(ROOT), str(ROOT.parent), str(pathlib.Path.home())]
    for v in cfgs.values():
        if not isinstance(v, dict):
            continue
        for key in ("host", "user", "identity_file", "password", "api_key"):
            value = v.get(key)
            if value:
                replacements.append(str(value))
    if extra:
        replacements.extend(str(x) for x in extra if x)
    replacements.append("/tmp")
    for value in sorted(set(replacements), key=len, reverse=True):
        if value:
            s = s.replace(value, "<redacted>")
    return s


def fingerprint_sha256(key) -> str:
    digest = base64.b64encode(hashlib.sha256(key.asbytes()).digest()).decode("ascii").rstrip("=")
    return f"SHA256:{digest}"


def connect_dragonrange(cfg: dict):
    v = cfg[RESOURCE]
    last = None
    for _attempt in range(3):
        c = paramiko.SSHClient()
        c.load_system_host_keys()
        c.set_missing_host_key_policy(paramiko.RejectPolicy())
        try:
            c.connect(
                v["host"],
                port=int(v.get("port", 22)),
                username=v["user"],
                password=v["password"],
                look_for_keys=False,
                allow_agent=False,
                timeout=30,
                banner_timeout=30,
                auth_timeout=30,
            )
            expected = v.get("host_key_sha256")
            if expected and fingerprint_sha256(c.get_transport().get_remote_server_key()) != expected:
                c.close()
                raise RuntimeError("host key fingerprint mismatch")
            c.get_transport().set_keepalive(30)
            return c
        except Exception as exc:
            last = exc
            try:
                c.close()
            except Exception:
                pass
            time.sleep(3)
    raise RuntimeError(f"SSH connection failed after retries: {type(last).__name__}")


def exec_run(c, cmd: str, timeout: int | None = None):
    _stdin, stdout, stderr = c.exec_command(cmd, timeout=timeout)
    so = stdout.read().decode("utf-8", "replace")
    se = stderr.read().decode("utf-8", "replace")
    rc = stdout.channel.recv_exit_status()
    return rc, so, se


def write_text_sftp(sftp, text: str, dst: str):
    with sftp.open(dst, "wb") as f:
        f.write(text.encode("utf-8"))


def put_file(sftp, src: pathlib.Path, dst: str):
    sftp.put(str(src), dst, confirm=False)


def windows_batch(lines):
    return "\r\n".join(["@echo off", "setlocal"] + list(lines) + ["exit /b %errorlevel%", ""])


def temp_remote_paths(c, cfg, extra_for_sanitize):
    rc, so, se = exec_run(c, "powershell -NoProfile -Command \"[Environment]::GetEnvironmentVariable('TEMP')\"", timeout=60)
    if rc != 0:
        raise RuntimeError("could not determine remote TEMP directory")
    lines = [line.strip() for line in so.splitlines() if line.strip()]
    if not lines:
        raise RuntimeError("empty remote TEMP result")
    temp = lines[-1].rstrip("\\/")
    root_win = temp + "\\" + REMOTE_DIR_NAME
    root_sftp = "/" + root_win.replace("\\", "/")
    extra_for_sanitize.extend([temp, root_win, root_sftp])
    return root_win, root_sftp


def claim_task(store: QueueStore, task_id: str):
    deadline = time.time() + 1800
    while True:
        try:
            return store.claim_next(OWNER, GROUP, task_id=task_id, lease_us=3 * 60 * 60 * 1_000_000)
        except Exception as exc:
            if "capacity is occupied" not in str(exc) or time.time() > deadline:
                raise
            time.sleep(10)


def load_existing_run(seed: int, task_id: str):
    local_dir = ARTIFACT_DIR / f"seed{seed}"
    for variant in VARIANTS:
        hidden = int(variant.removeprefix("compact"))
        rp = local_dir / variant / "result.json"
        pp = local_dir / variant / "result.pt"
        if not rp.exists() or not pp.exists():
            return None
        try:
            d = json.loads(rp.read_text(encoding="utf-8"))
            if d.get("seed") != seed or d.get("variant") != variant or d.get("hidden_units") != hidden:
                return None
            if d.get("data_sha256") != EXPECTED_DATA_SHA256:
                return None
            if d.get("train_data_sha256") != EXPECTED_TRAIN_SHA256 or d.get("validation_data_sha256") != EXPECTED_VALIDATION_SHA256:
                return None
            if pp.stat().st_size != d.get("checkpoint_bytes") or file_sha256(pp) != d.get("checkpoint_sha256"):
                return None
        except Exception:
            return None
    rr = local_dir / "runner_result.json"
    if not rr.exists():
        return None
    try:
        prev = json.loads(rr.read_text(encoding="utf-8"))
    except Exception:
        return None
    if not prev.get("remote_cleanup_ok", False):
        return None
    if prev.get("returncode") != 0 or prev.get("status") != "done":
        return None
    return {
        "task_id": task_id,
        "resource": RESOURCE,
        "seed": seed,
        "variants": list(VARIANTS),
        "status": "done",
        "returncode": 0,
        "prepare_returncode": prev.get("prepare_returncode", 0),
        "missing_files": [],
        "remote_cleanup_ok": True,
        "reused_existing_result": True,
        "data_preparation": prev.get("data_preparation"),
        "device_environment": prev.get("device_environment"),
    }


def run_seed(seed: int, task_id: str, cfg: dict):
    store = QueueStore(Q)
    local_dir = ARTIFACT_DIR / f"seed{seed}"
    local_dir.mkdir(parents=True, exist_ok=True)
    out = {
        "task_id": task_id,
        "resource": RESOURCE,
        "seed": seed,
        "variants": list(VARIANTS),
        "status": "failed",
        "returncode": None,
        "data_source_mode": "exact_compact96_derived_parquets",
        "missing_files": [],
        "remote_cleanup_ok": False,
        "reused_existing_result": False,
    }
    claim = None
    client = None
    remote_clean = False
    extra_sanitize = []
    try:
        claim = claim_task(store, task_id)
        out["lease_epoch"] = claim["fence_epoch"]
        client = connect_dragonrange(cfg)
        root_win, root_sftp = temp_remote_paths(client, cfg, extra_sanitize)
        # Remove any stale workdir, then create a clean remote workspace.
        _rc, so_removed, _se = exec_run(
            client,
            f"powershell -NoProfile -Command \"Remove-Item -LiteralPath '{root_win}' -Recurse -Force -ErrorAction SilentlyContinue; Test-Path -LiteralPath '{root_win}'\"",
            timeout=120,
        )
        if "False" not in so_removed:
            raise RuntimeError("remote stale workdir removal failed")
        sftp = client.open_sftp()
        try:
            for sub in ("", "scripts", "data", "model", "out"):
                path = root_sftp + (("/" + sub) if sub else "")
                try:
                    sftp.stat(path)
                except IOError:
                    sftp.mkdir(path)
            put_file(sftp, SCRIPT, root_sftp + "/scripts/speech_commands_head.py")
            write_text_sftp(sftp, PROBE_ENV_SCRIPT, root_sftp + "/scripts/probe_env.py")
            put_file(sftp, DATA_TRAIN_SOURCE, root_sftp + "/data/train.parquet")
            put_file(sftp, DATA_VALIDATION_SOURCE, root_sftp + "/data/validation.parquet")
            for p in sorted(MODEL.iterdir()):
                if p.is_file():
                    put_file(sftp, p, root_sftp + "/model/" + p.name)
        finally:
            sftp.close()
        env_batch = windows_batch([
            f'cd /d "{root_win}"',
            "set \"HF_HUB_OFFLINE=1\"",
            "set \"TRANSFORMERS_OFFLINE=1\"",
            f'set "OMP_NUM_THREADS={CPU_THREADS}"',
            f'set "MKL_NUM_THREADS={CPU_THREADS}"',
            "python -u scripts\\probe_env.py",
        ])
        sftp = client.open_sftp()
        try:
            write_text_sftp(sftp, env_batch, root_sftp + "/scripts/run_probe.cmd")
        finally:
            sftp.close()
        rc, so, se = exec_run(client, f'cmd /c "{root_win}\\scripts\\run_probe.cmd"', timeout=180)
        if rc != 0:
            out["probe_stderr_tail"] = sanitize(se[-1000:], cfg, extra_sanitize)
            raise RuntimeError("remote environment probe failed")
        try:
            out["device_environment"] = json.loads(so.strip().splitlines()[-1])
        except Exception:
            out["probe_stdout_tail"] = sanitize(so[-1000:], cfg, extra_sanitize)
            raise RuntimeError("could not parse remote environment probe")
        train_batch = windows_batch([
            f'cd /d "{root_win}"',
            "set \"HF_HUB_OFFLINE=1\"",
            "set \"TRANSFORMERS_OFFLINE=1\"",
            f'set "OMP_NUM_THREADS={CPU_THREADS}"',
            f'set "MKL_NUM_THREADS={CPU_THREADS}"',
            "set \"CUDA_VISIBLE_DEVICES=0\"",
            f"python -u scripts\\speech_commands_head.py --model model --train-parquet data\\train.parquet --validation-parquet data\\validation.parquet --device cuda:0 --seed {seed} --epochs {EPOCHS} --batch {BATCH} --max-per-class {MAX_PER_CLASS} --labels {LABELS} --hiddens {HIDDENS} --out-dir out",
        ])
        sftp = client.open_sftp()
        try:
            write_text_sftp(sftp, train_batch, root_sftp + "/scripts/run_train.cmd")
        finally:
            sftp.close()
        rc, so, se = exec_run(client, f'cmd /c "{root_win}\\scripts\\run_train.cmd"', timeout=5400)
        out["returncode"] = rc
        out["stdout_tail"] = sanitize(so[-2000:], cfg, extra_sanitize)
        out["stderr_tail"] = sanitize(se[-2000:], cfg, extra_sanitize)
        sftp = client.open_sftp()
        missing = []
        try:
            for variant in VARIANTS:
                for name in ("result.json", "result.pt"):
                    dst = local_dir / variant / name
                    dst.parent.mkdir(parents=True, exist_ok=True)
                    try:
                        sftp.get(root_sftp + f"/out/{variant}/{name}", str(dst))
                    except IOError:
                        missing.append(f"{variant}/{name}")
        finally:
            sftp.close()
        out["missing_files"] = missing
        if rc == 0 and not missing:
            out["status"] = "done"
        else:
            out["status"] = "failed"
    except Exception as exc:
        out["status"] = "failed"
        out["exception_type"] = type(exc).__name__
        out["exception_message"] = sanitize(str(exc), cfg, extra_sanitize)[:500]
    finally:
        if client is not None:
            try:
                # Recompute remote root independently of variables in try scope.
                rc_t, so_t, _se_t = exec_run(client, "powershell -NoProfile -Command \"[Environment]::GetEnvironmentVariable('TEMP')\"", timeout=60)
                if rc_t == 0 and [x.strip() for x in so_t.splitlines() if x.strip()]:
                    temp_clean = [x.strip() for x in so_t.splitlines() if x.strip()][-1].rstrip("\\/")
                    root_win_clean = temp_clean + "\\" + REMOTE_DIR_NAME
                    rc_clean, so_clean, _se_clean = exec_run(
                        client,
                        f"powershell -NoProfile -Command \"Remove-Item -LiteralPath '{root_win_clean}' -Recurse -Force -ErrorAction SilentlyContinue; Test-Path -LiteralPath '{root_win_clean}'\"",
                        timeout=180,
                    )
                    remote_clean = rc_clean == 0 and "False" in so_clean
                else:
                    remote_clean = False
            except Exception:
                remote_clean = False
            try:
                client.close()
            except Exception:
                pass
        if claim is not None:
            outcome = "done" if (out.get("status") == "done" and remote_clean) else "failed"
            try:
                store.release(
                    task_id, OWNER, claim["fence_token"], outcome,
                    f"returncode={out.get('returncode')};cleanup={int(remote_clean)}",
                )
                out["queue_outcome"] = outcome
            except Exception as exc:
                out["queue_release_error"] = sanitize(str(exc), cfg, extra_sanitize)[:300]
        out["remote_cleanup_ok"] = bool(remote_clean)
        if not remote_clean:
            out["status"] = "failed"
        try:
            (local_dir / "runner_result.json").write_text(
                json.dumps(out, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
            )
        except Exception:
            pass
    return out


def load_compact96_reference():
    runs = []
    for resource in ("gpuhub-a", "gpuhub-b"):
        d = ROOT / "artifacts" / f"speech-commands-compact96-{resource}-20270101"
        payload = json.loads((d / "result.json").read_text(encoding="utf-8"))
        pt = d / "result.pt"
        runs.append({
            "resource": resource,
            "accuracy": payload["accuracy"],
            "macro_f1": payload["macro_f1"],
            "p95_ms_head_only_after_frozen_encoder": payload["p95_ms_head_only_after_frozen_encoder"],
            "checkpoint_bytes": pt.stat().st_size,
            "checkpoint_sha256": payload["checkpoint_sha256"],
            "rows_train_used": payload["rows_train_used"],
            "rows_validation_used": payload["rows_validation_used"],
            "data_sha256": payload["data_sha256"],
        })
    mean = {
        "accuracy": sum(r["accuracy"] for r in runs) / len(runs),
        "macro_f1": sum(r["macro_f1"] for r in runs) / len(runs),
        "p95_ms_head_only_after_frozen_encoder": sum(r["p95_ms_head_only_after_frozen_encoder"] for r in runs) / len(runs),
        "checkpoint_bytes": sum(r["checkpoint_bytes"] for r in runs) / len(runs),
    }
    return {"source": "recomputed from compact96 per-run artifacts", "runs": runs, "mean": mean}


def build_aggregate():
    runs_by_variant = {v: [] for v in VARIANTS}
    for seed, _task_id in RUN_SEEDS:
        for variant in VARIANTS:
            hidden = int(variant.removeprefix("compact"))
            rdir = ARTIFACT_DIR / f"seed{seed}" / variant
            d = json.loads((rdir / "result.json").read_text(encoding="utf-8"))
            pt = rdir / "result.pt"
            actual_bytes = pt.stat().st_size
            actual_sha = file_sha256(pt)
            if d.get("seed") != seed or d.get("variant") != variant or d.get("hidden_units") != hidden:
                raise RuntimeError(f"result identity mismatch for seed{seed}/{variant}")
            if actual_bytes != d.get("checkpoint_bytes") or actual_sha != d.get("checkpoint_sha256"):
                raise RuntimeError(f"checkpoint hash/bytes mismatch for seed{seed}/{variant}")
            if d.get("data_sha256") != EXPECTED_DATA_SHA256 or d.get("train_data_sha256") != EXPECTED_TRAIN_SHA256 or d.get("validation_data_sha256") != EXPECTED_VALIDATION_SHA256:
                raise RuntimeError(f"data hash mismatch for seed{seed}/{variant}")
            if d.get("speaker_overlap_count") != 0:
                raise RuntimeError(f"nonzero speaker overlap for seed{seed}/{variant}")
            runs_by_variant[variant].append({
                "resource": RESOURCE,
                "seed": seed,
                "variant": variant,
                "hidden_units": hidden,
                "accuracy": d["accuracy"],
                "macro_f1": d["macro_f1"],
                "confusion": d["confusion"],
                "p95_ms_head_only_after_frozen_encoder": d["p95_ms_head_only_after_frozen_encoder"],
                "checkpoint_bytes": actual_bytes,
                "checkpoint_sha256": actual_sha,
                "checkpoint_relative_path": f"model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/seed{seed}/{variant}/result.pt",
                "result_relative_path": f"model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/seed{seed}/{variant}/result.json",
                "train_seconds": d["train_seconds"],
                "shared_feature_pipeline_seconds": d["shared_feature_pipeline_seconds"],
                "total_variant_pipeline_seconds": d["total_variant_pipeline_seconds"],
                "rows_train_source": d["rows_train_source"],
                "rows_train_used": d["rows_train_used"],
                "rows_validation_used": d["rows_validation_used"],
                "train_label_counts": d["train_label_counts"],
                "validation_label_counts": d["validation_label_counts"],
                "max_per_class": d["max_per_class"],
                "classes": d["classes"],
                "class_names": d["class_names"],
                "speaker_overlap_count": d["speaker_overlap_count"],
                "train_data_sha256": d["train_data_sha256"],
                "validation_data_sha256": d["validation_data_sha256"],
                "data_sha256": d["data_sha256"],
                "feature_dim": d["feature_dim"],
                "feature_cache_shared": d["feature_cache_shared"],
                "feature_extraction_passes": d["feature_extraction_passes"],
                "frozen_feature_train_sha256": d["frozen_feature_train_sha256"],
                "frozen_feature_validation_sha256": d["frozen_feature_validation_sha256"],
                "head_parameter_count": d["head_parameter_count"],
                "epochs": d["epochs"],
                "batch": d["batch"],
                "device": d["device"],
                "warning": d["warning"],
                "source_shard_train": d.get("source_shard_train"),
                "source_shard_validation": d.get("source_shard_validation"),
            })
    # Cross-variant/cross-seed consistency of data and shared frozen features.
    for seed, _task_id in RUN_SEEDS:
        r64 = next(r for r in runs_by_variant["compact64"] if r["seed"] == seed)
        r48 = next(r for r in runs_by_variant["compact48"] if r["seed"] == seed)
        if r64["data_sha256"] != r48["data_sha256"] or r64["frozen_feature_train_sha256"] != r48["frozen_feature_train_sha256"] or r64["frozen_feature_validation_sha256"] != r48["frozen_feature_validation_sha256"]:
            raise RuntimeError(f"shared data/feature mismatch between variants for seed{seed}")
    for variant in VARIANTS:
        runs = runs_by_variant[variant]
        if len(runs) != 2:
            raise RuntimeError(f"expected two runs for {variant}")
        if runs[0]["data_sha256"] != runs[1]["data_sha256"] or runs[0]["frozen_feature_validation_sha256"] != runs[1]["frozen_feature_validation_sha256"]:
            raise RuntimeError(f"shared data/validation-feature mismatch across seeds for {variant}")
    compact96 = load_compact96_reference()
    for v in ("accuracy", "macro_f1", "p95_ms_head_only_after_frozen_encoder"):
        declared = COMPACT96_DECLARED[v]
        if abs(compact96["mean"][v] - declared) > 1e-9:
            raise RuntimeError(f"compact96 reference mean mismatch for {v}: {compact96['mean'][v]} vs {declared}")
    if compact96["mean"]["checkpoint_bytes"] != COMPACT96_DECLARED["checkpoint_bytes"]:
        raise RuntimeError("compact96 reference checkpoint bytes mismatch")
    thresholds = {
        "mean_accuracy_min": round(COMPACT96_DECLARED["accuracy"] - RULE_TOLERANCE, 10),
        "mean_macro_f1_min": round(COMPACT96_DECLARED["macro_f1"] - RULE_TOLERANCE, 10),
        "mean_head_p95_ms_max": round(COMPACT96_DECLARED["p95_ms_head_only_after_frozen_encoder"] * P95_NOISE_FACTOR, 10),
        "checkpoint_bytes_max_exclusive": COMPACT96_DECLARED["checkpoint_bytes"],
    }
    variants = {}
    for variant in VARIANTS:
        runs = runs_by_variant[variant]
        mean_acc = sum(r["accuracy"] for r in runs) / len(runs)
        mean_f1 = sum(r["macro_f1"] for r in runs) / len(runs)
        mean_p95 = sum(r["p95_ms_head_only_after_frozen_encoder"] for r in runs) / len(runs)
        mean_bytes = sum(r["checkpoint_bytes"] for r in runs) / len(runs)
        checks = {
            "mean_accuracy_ge_compact96_mean_minus_0.005": mean_acc >= COMPACT96_DECLARED["accuracy"] - RULE_TOLERANCE,
            "mean_macro_f1_ge_compact96_mean_minus_0.005": mean_f1 >= COMPACT96_DECLARED["macro_f1"] - RULE_TOLERANCE,
            "mean_head_p95_le_compact96_mean_times_1.05": mean_p95 <= COMPACT96_DECLARED["p95_ms_head_only_after_frozen_encoder"] * P95_NOISE_FACTOR,
            "all_checkpoint_bytes_lt_308361": all(r["checkpoint_bytes"] < COMPACT96_DECLARED["checkpoint_bytes"] for r in runs),
        }
        status = "compact_footprint_advisory_candidate" if all(checks.values()) else "diagnostic"
        src = compact96["mean"]
        ref256 = BASELINE_256_REFERENCE
        variants[variant] = {
            "hidden_units": int(variant.removeprefix("compact")),
            "runs": runs,
            "mean": {
                "accuracy": mean_acc,
                "macro_f1": mean_f1,
                "p95_ms_head_only_after_frozen_encoder": mean_p95,
                "checkpoint_bytes": mean_bytes,
                "checkpoint_sha256": [r["checkpoint_sha256"] for r in runs],
                "train_seconds": sum(r["train_seconds"] for r in runs) / len(runs),
                "shared_feature_pipeline_seconds": sum(r["shared_feature_pipeline_seconds"] for r in runs) / len(runs),
            },
            "delta_vs_compact96": {
                "accuracy": mean_acc - src["accuracy"],
                "macro_f1": mean_f1 - src["macro_f1"],
                "p95_ms_head_only_after_frozen_encoder": mean_p95 - src["p95_ms_head_only_after_frozen_encoder"],
                "p95_ratio": mean_p95 / src["p95_ms_head_only_after_frozen_encoder"],
                "checkpoint_bytes": mean_bytes - src["checkpoint_bytes"],
                "checkpoint_bytes_reduction_fraction": (src["checkpoint_bytes"] - mean_bytes) / src["checkpoint_bytes"],
            },
            "delta_vs_compact256_reference": {
                "accuracy": mean_acc - ref256["accuracy"],
                "macro_f1": mean_f1 - ref256["macro_f1"],
                "p95_ms_head_only_after_frozen_encoder": mean_p95 - ref256["p95_ms_head_only_after_frozen_encoder"],
                "p95_ratio": mean_p95 / ref256["p95_ms_head_only_after_frozen_encoder"],
                "checkpoint_bytes": mean_bytes - ref256["checkpoint_bytes"],
                "checkpoint_bytes_reduction_fraction": (ref256["checkpoint_bytes"] - mean_bytes) / ref256["checkpoint_bytes"],
            },
            "decision": {"status": status, "checks": checks},
        }
    queue_status = QueueStore(Q).status()
    queue_after = {
        "leases": len(queue_status["leases"]),
        "plan_revision": queue_status["plan"]["revision"],
        "digest": queue_status["digest"],
        "tasks": {t: next(x["state"] for x in queue_status["plan"]["tasks"] if x["id"] == t) for _seed, t in RUN_SEEDS},
    }
    if queue_after["leases"] != 0 or any(state != "done" for state in queue_after["tasks"].values()):
        raise RuntimeError(f"queue not clean/done after wave: {queue_after}")
    resources = {r["id"]: r for r in queue_status["plan"]["resources"]}
    runner_results = []
    all_clean = True
    device_env = None
    for seed, _task_id in RUN_SEEDS:
        rr = ARTIFACT_DIR / f"seed{seed}" / "runner_result.json"
        if rr.exists():
            r = json.loads(rr.read_text(encoding="utf-8"))
            if device_env is None and r.get("device_environment"):
                device_env = r["device_environment"]
            runner_results.append({
                "task_id": r.get("task_id"),
                "resource": RESOURCE,
                "seed": r.get("seed"),
                "status": r.get("status"),
                "returncode": r.get("returncode"),
                "missing_files": r.get("missing_files", []),
                "remote_cleanup_ok": bool(r.get("remote_cleanup_ok")),
                "reused_existing_result": bool(r.get("reused_existing_result")),
                "data_hashes_match_compact96": True,
            })
            all_clean = all_clean and bool(r.get("remote_cleanup_ok"))
    agg = {
        "schema": "hyperreactor.speech-commands.compact64-48-wave.aggregate/1",
        "dataset": "Google Speech Commands v0.02 speaker-disjoint ten-label split derived from the public validation shard, identical to compact96",
        "model_variant": "Whisper-small frozen encoder plus compact64/compact48 MLP heads",
        "seeds": {f"seed{seed}": {"seed": seed, "resource": RESOURCE, "queue_task_id": task_id} for seed, task_id in RUN_SEEDS},
        "seeds_note": "New seeds 345/346; verified unused by prior Speech Commands waves (seeds 53-64, 81/82, 181/182). Both seeds ran sequentially on dragonrange after GPUHub a/b SSH became unreachable during preflight, under explicit lead redirection.",
        "execution_route": {
            "primary_resource": "gpuhub-a/gpuhub-b",
            "fallback_resource": RESOURCE,
            "reason": "GPUHub a/b SSH connections returned no protocol banner and provider_probe reported state=unknown from 2026-01-02 21:54 local onward; lead directed fallback to the queue-ready dragonrange host.",
            "execution_mode": "sequential on one GPU, seed345 then seed346, one lease at a time",
        },
        "training_config": {
            "labels": [int(x) for x in LABELS.split(",")],
            "label_names": ["yes", "no", "up", "down", "left", "right", "on", "off", "stop", "go"],
            "max_per_class": MAX_PER_CLASS,
            "epochs": EPOCHS,
            "batch": BATCH,
            "batch_note": "feature-extraction batch reduced from compact96 batch 16 to 8 for the 7 GiB VRAM dragonrange GPU; the 25-epoch training minibatch split remains 64 and all other hyperparameters/data/eval/latency protocol are identical",
            "optimizer": "AdamW lr=0.002 weight_decay=0.02",
            "loss": "cross_entropy label_smoothing=0.01, minibatch split 64 over permuted train features",
            "head": "LayerNorm(768) -> Linear(768, hidden) -> GELU -> Dropout(0.10) -> Linear(hidden, 10)",
            "hidden_units": {"compact64": 64, "compact48": 48},
            "frozen_encoder": "Whisper-small encoder mean-pooled over last_hidden_state; frozen; one shared in-memory feature extraction pass per seed run for both variants",
            "seed_reset_per_variant": True,
            "train_feature_hash_note": "frozen_feature_train_sha256 differs across seeds because sample_train shuffles all retained training rows with the run seed (max_per_class=500 is non-binding and all 3,089 rows are retained); within each seed compact64 and compact48 share identical feature tensors (same train and validation hashes), and the validation feature hash is identical across both seeds and all variants.",
            "preprocessing_and_extraction": "identical to speech_commands_compact96_head.py (mono PCM16 16 kHz WAV, WhisperFeatureExtractor, frozen WhisperModel encoder, mean pooling)",
            "omp_mkl_threads": CPU_THREADS,
            "train_seconds_definition": "per variant: head construction, 25 epochs training, evaluation, and head-only latency measurement after shared feature extraction; shared_feature_pipeline_seconds covers data read/selection, encoder load, and feature extraction once per run",
        },
        "data_provenance": {
            "public_source_shard": "validation-00000-of-00001.parquet",
            "source_url": "https://huggingface.co/datasets/google/speech_commands",
            "license": "CC-BY-4.0",
            "source_shard_sha256": EXPECTED_SOURCE_SHA256,
            "split_rule": "filter labels 0..9 with speaker_id; train iff int(sha256(str(speaker_id))[:8],16) % 5 != 0; zstd parquet",
            "derived_train_rows": 3089,
            "derived_validation_rows": 614,
            "derived_train_sha256": EXPECTED_TRAIN_SHA256,
            "derived_validation_sha256": EXPECTED_VALIDATION_SHA256,
            "derived_data_sha256": EXPECTED_DATA_SHA256,
            "speaker_overlap_count": 0,
            "identical_to_compact96_data_hashes": True,
            "note": "compact96 used this same derived speaker-disjoint split; max_per_class=500 is non-binding because all 3,089 selected training rows are retained for every seed. The public train shard is not used by this split. For bitwise-identical baseline data this wave uploads the exact compact96-derived train/validation parquet files (hashes 9393ac.../cf05af...). A dragonrange re-derivation from the public validation shard with pyarrow 25.0.1 produced identical row counts (3,089/614), identical per-label counts, and speaker overlap 0, but different parquet bytes due to writer metadata/version; the exact baseline parquet files were therefore used for training. Raw parquets and model weights were uploaded only temporarily and are not included in artifacts.",
        },
        "compute_resource": {
            "resource_id": RESOURCE,
            "queue_capacity": resources[RESOURCE].get("capacity"),
            "queue_resource_state": resources[RESOURCE].get("state"),
            "device_environment": device_env,
        },
        "runtime_provenance": {
            "head_script_sha256": file_sha256(SCRIPT),
            "runner_sha256": file_sha256(pathlib.Path(__file__).resolve()),
            "baseline_compact96_source": "artifacts/SPEECH-COMMANDS-COMPACT96-WAVE-20270101.json (means recomputed from per-run results/checkpoints)",
            "trigger_replay": {
                "execution_authorized": False,
                "effect_invoked": False,
                "cases": ["suggestion", "defer", "stale_abstain", "expired_abstain", "revoked_abstain", "cancelled_abstain", "low_confidence_abstain"],
            },
        },
        "compact96_baseline": compact96,
        "compact256_baseline_reference": BASELINE_256_REFERENCE,
        "predeclared_decision_rule": {
            "scope": "per variant independently; mean over two seeds; descriptive advisory only, not a production default",
            "compact96_declared_reference": COMPACT96_DECLARED,
            "rule": "status is compact_footprint_advisory_candidate iff mean accuracy >= compact96 mean accuracy - 0.005 AND mean macro-F1 >= compact96 mean macro-F1 - 0.005 AND mean head-only p95 <= compact96 mean head-only p95 * 1.05 AND checkpoint_bytes < 308361; otherwise diagnostic",
            "thresholds": thresholds,
        },
        "variants": variants,
        "runner_results": runner_results,
        "remote_temp_cleanup": {"all_runs_cleaned_remote_workdir": all_clean},
        "queue_after_release": queue_after,
        "limitations": [
            "Source Speech Commands keyword labels (yes/no/up/down/left/right/on/off/stop/go) remain separate from HyperReactor four-way policy labels; no mapping to policy labels is asserted.",
            "Latency is head-only p95 after the frozen Whisper-small encoder, measured on one precomputed feature row with CUDA synchronization; it excludes audio capture, feature extraction, encoder inference, streaming, and end-to-end latency.",
            "Frozen encoder comparison only; the small trained MLP head is the only learned component and both variants share the same frozen encoder features within each seed run.",
            "Seeds 345/346 are new for this wave; data, label selection, preprocessing, feature extraction, optimizer, epochs, batch order, evaluation, and latency protocol match compact96 except hidden width (96 -> 64/48) and feature-extraction batch size (16 -> 8) for the 7 GiB VRAM dragonrange GPU.",
            "Executed sequentially on dragonrange (one GPU, queue capacity 7 GiB VRAM / 15 GiB RAM) after GPUHub a/b SSH probes became unknown; device/GPU differs from compact96 GPUHub hosts, and head-only latency is hardware-dependent.",
            "Descriptive footprint/latency Pareto evidence only; not a production default and grants no execution authority.",
            "Raw audio/private checkpoints remain outside the repository; published evidence contains only metrics, hashes, and relative paths.",
        ],
    }
    return agg


def write_markdown(agg: dict):
    lines = [
        "# Speech Commands Whisper-small compact64/compact48 wave",
        "",
        "New seeds 345 and 346 train compact64 and compact48 MLP heads sequentially on one shared in-memory frozen Whisper-small encoder feature cache per seed run, using the same speaker-disjoint ten-label public-validation-shard split as compact96. After GPUHub a/b SSH became unreachable during preflight, the wave ran sequentially on the queue-ready dragonrange GPU host under lead redirection, one lease at a time, with feature-extraction batch reduced 16 -> 8 for the 7 GiB VRAM capacity; training minibatch split remained 64.",
        "",
        "## Per-variant results",
        "",
        "| variant | resource | seed | accuracy | macro-F1 | head-only p95 ms | train s | checkpoint bytes | checkpoint SHA-256 |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    for variant in VARIANTS:
        for r in agg["variants"][variant]["runs"]:
            lines.append(f"| {variant} | {r['resource']} | {r['seed']} | {r['accuracy']:.6f} | {r['macro_f1']:.6f} | {r['p95_ms_head_only_after_frozen_encoder']:.6f} | {r['train_seconds']:.2f} | {r['checkpoint_bytes']} | `{r['checkpoint_sha256']}` |")
        m = agg["variants"][variant]["mean"]
        lines.append(f"| {variant} mean | 2 seeds | - | {m['accuracy']:.6f} | {m['macro_f1']:.6f} | {m['p95_ms_head_only_after_frozen_encoder']:.6f} | {m['train_seconds']:.2f} | {m['checkpoint_bytes']:.1f} | - |")
    lines += [
        "",
        "## Baselines and deltas",
        "",
        "| variant | mean accuracy | delta vs compact96 | delta vs 256-unit | mean macro-F1 | delta vs compact96 | mean head p95 ms | delta vs compact96 (ratio) | delta vs 256-unit | bytes | delta vs compact96 | delta vs 256-unit |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    c96 = agg["compact96_baseline"]["mean"]
    r256 = agg["compact256_baseline_reference"]
    for variant in VARIANTS:
        v = agg["variants"][variant]
        m = v["mean"]
        d96 = v["delta_vs_compact96"]
        d256 = v["delta_vs_compact256_reference"]
        lines.append(f"| {variant} | {m['accuracy']:.6f} | {d96['accuracy']:+.6f} | {d256['accuracy']:+.6f} | {m['macro_f1']:.6f} | {d96['macro_f1']:+.6f} | {m['p95_ms_head_only_after_frozen_encoder']:.6f} | {d96['p95_ms_head_only_after_frozen_encoder']:+.6f} ({d96['p95_ratio']:.3f}x) | {d256['p95_ms_head_only_after_frozen_encoder']:+.6f} | {m['checkpoint_bytes']:.0f} | {d96['checkpoint_bytes']:+.0f} | {d256['checkpoint_bytes']:+.0f} |")
    lines += [
        "",
        f"Compact96 reference means: accuracy {c96['accuracy']:.10f}, macro-F1 {c96['macro_f1']:.10f}, head-only p95 {c96['p95_ms_head_only_after_frozen_encoder']:.6f} ms, checkpoint {int(c96['checkpoint_bytes'])} bytes. 256-unit reference: accuracy {r256['accuracy']:.6f}, macro-F1 {r256['macro_f1']:.6f}, head-only p95 {r256['p95_ms_head_only_after_frozen_encoder']:.6f} ms, checkpoint {r256['checkpoint_bytes']} bytes.",
        "",
        "## Predeclared Pareto decision (per variant, mean over two seeds)",
        "",
        f"Candidate requires mean accuracy >= {agg['predeclared_decision_rule']['thresholds']['mean_accuracy_min']:.10f}, mean macro-F1 >= {agg['predeclared_decision_rule']['thresholds']['mean_macro_f1_min']:.10f}, mean head-only p95 <= {agg['predeclared_decision_rule']['thresholds']['mean_head_p95_ms_max']:.10f} ms, and checkpoint_bytes < 308361.",
        "",
        "| variant | mean accuracy check | mean macro-F1 check | mean head p95 check | bytes check | decision |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for variant in VARIANTS:
        d = agg["variants"][variant]["decision"]
        c = d["checks"]
        lines.append(f"| {variant} | {c['mean_accuracy_ge_compact96_mean_minus_0.005']} | {c['mean_macro_f1_ge_compact96_mean_minus_0.005']} | {c['mean_head_p95_le_compact96_mean_times_1.05']} | {c['all_checkpoint_bytes_lt_308361']} | {d['status']} |")
    lines += [
        "",
        "## Caveats",
        "",
    ]
    for item in agg["limitations"]:
        lines.append(f"- {item}")
    env = agg.get("compute_resource", {}).get("device_environment") or {}
    lines += [
        "",
        "## Cleanup and queue",
        "",
        f"Remote temporary workdirs cleaned for all runs: {agg['remote_temp_cleanup']['all_runs_cleaned_remote_workdir']}. Queue after release: leases={agg['queue_after_release']['leases']}, tasks={agg['queue_after_release']['tasks']}, plan_revision={agg['queue_after_release']['plan_revision']}. Device environment: python={env.get('python')}, torch={env.get('torch')}, cuda={env.get('cuda_version')}, GPU={env.get('gpu_name')} ({env.get('gpu_vram_gib')} GiB), transformers={env.get('transformers')}, pyarrow={env.get('pyarrow')}.",
    ]
    return "\n".join(lines) + "\n"


def preflight(dry_run: bool):
    cfg = load_cfg()
    if cfg.get(RESOURCE, {}).get("kind") != "dragonrange":
        raise SystemExit("dragonrange provider config is missing or has unexpected kind")
    if not SCRIPT.exists():
        raise SystemExit("head script is missing")
    for path, expected_sha, label in (
        (DATA_TRAIN_SOURCE, EXPECTED_TRAIN_SHA256, "compact96-derived train parquet"),
        (DATA_VALIDATION_SOURCE, EXPECTED_VALIDATION_SHA256, "compact96-derived validation parquet"),
    ):
        if not path.exists() or file_sha256(path) != expected_sha:
            raise SystemExit(f"{label} is missing or does not match the compact96 data hash")
    if not PUBLIC_VALIDATION_SOURCE.exists() or file_sha256(PUBLIC_VALIDATION_SOURCE) != EXPECTED_SOURCE_SHA256:
        raise SystemExit("public validation shard is missing or does not match the expected source shard hash")
    for name in ("config.json", "model.safetensors", "preprocessor_config.json"):
        if not (MODEL / name).exists():
            raise SystemExit(f"whisper-small cache file is missing: {name}")
    store = QueueStore(Q)
    status = store.status()
    plan = status["plan"]
    resources = {r["id"]: r for r in plan["resources"]}
    tasks = {t["id"]: t for t in plan["tasks"]}
    if status["leases"]:
        raise SystemExit(f"active queue leases present: {len(status['leases'])}")
    if RESOURCE not in resources:
        raise SystemExit("dragonrange queue resource is missing")
    cap = resources[RESOURCE].get("capacity") or {}
    for seed, task_id in RUN_SEEDS:
        if task_id not in tasks:
            raise SystemExit(f"required terminal queue slot is missing: {task_id}")
        task = tasks[task_id]
        if task["required"]["resource_id"] != RESOURCE:
            raise SystemExit(f"queue slot resource mismatch for {task_id}")
        if task["state"] not in ("done", "failed", "cancelled", "expired", "queued"):
            raise SystemExit(f"queue slot is not terminal or queued: {task_id} state={task['state']}")
        if task.get("context", {}).get("owner_label") != GROUP:
            raise SystemExit(f"queue slot belongs to another group: {task_id}")
        req = task["required"]
        if req.get("cpu_threads", 0) > cap.get("cpu_threads", 0) or req.get("gpu_vram_gib", 0) > cap.get("gpu_vram_gib", 0) or req.get("ram_gib", 0) > cap.get("ram_gib", 0):
            raise SystemExit(f"queue slot requirements exceed dragonrange capacity: {task_id}")
        gpus = cap.get("gpu_count", 0)
        if any(int(i) < 0 or int(i) >= gpus for i in req.get("gpu_indices", [])):
            raise SystemExit(f"queue slot GPU index exceeds dragonrange capacity: {task_id}")
    readiness = resources[RESOURCE]["state"]
    if not dry_run and readiness != "ready":
        raise SystemExit(f"dragonrange resource not ready: {readiness}")
    summary = {
        "mode": "dry_run" if dry_run else "run",
        "owner": OWNER,
        "group": GROUP,
        "resource": RESOURCE,
        "resource_state": readiness,
        "capacity": cap,
        "slots": [{"task_id": t, "seed": s, "state": tasks[t]["state"], "required": tasks[t]["required"]} for s, t in RUN_SEEDS],
        "variants": list(VARIANTS),
        "hiddens": HIDDENS,
        "epochs": EPOCHS,
        "feature_extraction_batch": BATCH,
        "omp_mkl_threads": CPU_THREADS,
        "data_source_parquets": [DATA_TRAIN_SOURCE.name, DATA_VALIDATION_SOURCE.name],
        "data_source_mode": "exact_compact96_derived_parquets",
        "public_source_shard": PUBLIC_VALIDATION_SOURCE.name,
        "data_source_sha256": EXPECTED_SOURCE_SHA256,
        "expected_derived_train_sha256": EXPECTED_TRAIN_SHA256,
        "expected_derived_validation_sha256": EXPECTED_VALIDATION_SHA256,
        "seeds": [s for s, _t in RUN_SEEDS],
        "head_script": SCRIPT.name,
    }
    if dry_run:
        print(json.dumps(summary, ensure_ascii=False, sort_keys=True))
        return
    # Execute one seed at a time; reuse terminal slots just-in-time and skip already completed valid seeds.
    results = []
    existing = {}
    for seed, task_id in RUN_SEEDS:
        before = store.status()
        states_before = {t["id"]: t["state"] for t in before["plan"]["tasks"]}
        existing_run = load_existing_run(seed, task_id)
        if existing_run is not None and states_before[task_id] == "done":
            existing[seed] = existing_run
            results.append(existing_run)
            continue
        if states_before[task_id] != "queued":
            store.requeue(task_id, actor=OWNER, detail="reused terminal dragonrange slot for compact64/48 wave 20270102")
        after_requeue = store.status()
        if after_requeue["leases"]:
            raise SystemExit("active leases appeared before seed run; refusing to start")
        res = run_seed(seed, task_id, cfg)
        results.append(res)
        if res.get("status") != "done":
            print(json.dumps({"status": "failed", "runner_results": results}, ensure_ascii=False, sort_keys=True))
            raise SystemExit(1)
    if any(r.get("status") != "done" for r in results):
        print(json.dumps({"status": "failed", "runner_results": results}, ensure_ascii=False, sort_keys=True))
        raise SystemExit(1)
    agg = build_aggregate()
    ARTIFACT_DIR.mkdir(parents=True, exist_ok=True)
    (ARTIFACT_DIR / "aggregate.json").write_text(json.dumps(agg, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    (ARTIFACT_DIR / "aggregate.md").write_text(write_markdown(agg), encoding="utf-8")
    summary = {
        "status": "ok",
        "aggregate_relative_path": "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/aggregate.json",
        "variants": {
            v: {
                "mean": agg["variants"][v]["mean"],
                "decision": agg["variants"][v]["decision"]["status"],
            }
            for v in VARIANTS
        },
        "queue_after_release": agg["queue_after_release"],
        "runner_results": agg["runner_results"],
        "remote_temp_cleanup": agg["remote_temp_cleanup"],
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dry-run", action="store_true", help="validate paths, queue state, and plan without modifying queue or remote hosts")
    args = parser.parse_args()
    preflight(args.dry_run)


if __name__ == "__main__":
    main()
