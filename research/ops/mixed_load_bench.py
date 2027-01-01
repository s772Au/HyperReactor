"""Mixed device/model load runner for the resource-coordinated scheduler.

The default mode is credential-free and deterministic. ``--real-provider`` is
an explicit opt-in that reads a key from the named environment variable and
sends a bounded text request to the configured endpoint. The runner prints
only aggregate timings and state counts. It never writes prompts, responses,
keys, SSH material or local paths to the result.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

import resource_scheduler as scheduler


def _allocation(resource_id: str, *, gpu_index: int | None = None, subscription: bool = False) -> dict[str, Any]:
    return {
        "resource_id": resource_id,
        "cpu_threads": 1 if not subscription else 0,
        "ram_gib": 1 if not subscription else 0,
        "gpu_vram_gib": 1 if gpu_index is not None else 0,
        "gpu_indices": [] if gpu_index is None else [gpu_index],
        "subscription_concurrency": 1 if subscription else 0,
    }


def _task(task_id: str, resource_id: str, required: dict[str, Any], queued_at_us: int, *, device: str, model: str) -> dict[str, Any]:
    return {
        "id": task_id,
        "purpose": "mixed scheduler pressure benchmark",
        "priority": 50,
        "state": "queued",
        "required": {**required, "resource_id": resource_id},
        "allocation": None,
        "queued_at_us": queued_at_us,
        "deadline_us": None,
        "lease_expires_at_us": None,
        "context": {
            "resume_ref": "task://mixed-load-bench",
            "owner_label": "benchmark",
            "notes": f"device={device};model={model}",
        },
        "checkpoint": None,
    }


def _load_plan(path: Path, resource_ids: list[str]) -> dict[str, Any]:
    plan = json.loads(path.read_text(encoding="utf-8"))
    plan = scheduler.validate_plan(plan)
    known = {item["id"] for item in plan["resources"]}
    missing = [item for item in resource_ids if item not in known]
    if missing:
        raise scheduler.PlanError("resource plan is missing: " + ",".join(missing))
    now_us = time.monotonic_ns() // 1_000
    for resource_id in resource_ids:
        plan = scheduler.probe_resource(plan, resource_id, "ready", now_us)
    return plan


def _percentile(values: list[float], percentile: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    position = (len(ordered) - 1) * percentile
    lower = int(position)
    upper = min(lower + 1, len(ordered) - 1)
    fraction = position - lower
    return ordered[lower] + (ordered[upper] - ordered[lower]) * fraction


def _provider_request(url: str, key: str, model: str, branch: int, timeout_s: float) -> tuple[bool, float]:
    body = json.dumps({
        "model": model,
        "messages": [{"role": "user", "content": f"scheduler benchmark branch {branch}"}],
        "max_tokens": 8,
        "stream": False,
    }).encode("utf-8")
    request = urllib.request.Request(
        url,
        data=body,
        method="POST",
        headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
    )
    started = time.perf_counter()
    try:
        with urllib.request.urlopen(request, timeout=timeout_s) as response:
            response.read(4096)
        return True, (time.perf_counter() - started) * 1_000
    except (OSError, urllib.error.HTTPError, urllib.error.URLError):
        return False, (time.perf_counter() - started) * 1_000


def run(args: argparse.Namespace) -> dict[str, Any]:
    devices = [item for item in args.devices.split(",") if item]
    pools = [item for item in args.model_pools.split(",") if item]
    if not devices or not pools:
        raise scheduler.PlanError("devices and model pools must be non-empty")
    resource_ids = list(dict.fromkeys(devices + pools))
    plan = _load_plan(Path(args.plan), resource_ids)
    latencies: list[float] = []
    admitted = refused = completed = failed = 0
    per_device = {device: {"admitted": 0, "refused": 0} for device in devices}
    provider_url = args.provider_url.rstrip("/") if args.provider_url else None
    key = os.environ.get(args.key_env) if args.real_provider else None
    if args.real_provider and (not provider_url or not key):
        raise scheduler.PlanError("--real-provider requires --provider-url and a non-empty --key-env")
    started = time.perf_counter()
    futures: list[tuple[str, str, str, concurrent.futures.Future[tuple[bool, float]]]] = []
    peak_inflight = 0
    executor = concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.workers)) if args.real_provider else None
    try:
        for branch in range(args.branches):
            device = devices[branch % len(devices)]
            pool = pools[branch % len(pools)]
            gpu_count = next(item["capacity"]["gpu_count"] for item in plan["resources"] if item["id"] == device)
            gpu_index = branch % gpu_count if gpu_count else None
            now_us = time.monotonic_ns() // 1_000
            device_task = f"bench-device-{branch}"
            provider_task = f"bench-provider-{branch}"
            plan["tasks"].extend([
                _task(device_task, device, _allocation(device, gpu_index=gpu_index), now_us, device=device, model=pool),
                _task(provider_task, pool, _allocation(pool, subscription=True), now_us, device=device, model=pool),
            ])
            try:
                plan = scheduler.admit(plan, device_task, now_us, lease_us=args.lease_us)
                plan = scheduler.admit(plan, provider_task, now_us, lease_us=args.lease_us)
            except scheduler.PlanError:
                refused += 1
                per_device[device]["refused"] += 1
                for task_id in (device_task, provider_task):
                    task = next(item for item in plan["tasks"] if item["id"] == task_id)
                    if task["state"] == "running":
                        plan = scheduler.release_task(plan, task_id, now_us, outcome="cancelled", detail="capacity refusal cleanup")
                continue
            admitted += 1
            per_device[device]["admitted"] += 1
            if executor is None:
                completed += 1
                now_us = time.monotonic_ns() // 1_000
                plan = scheduler.release_task(plan, provider_task, now_us)
                plan = scheduler.release_task(plan, device_task, now_us)
            else:
                # Keep both leases until the provider future settles. Releasing
                # here would make a live run report capacity that the endpoint
                # never actually held and would erase contention under load.
                futures.append((device, device_task, provider_task, executor.submit(
                    _provider_request, provider_url, key, args.model, branch, args.timeout_s
                )))
                peak_inflight = max(peak_inflight, len(futures))
    finally:
        if executor is not None:
            for device, device_task, provider_task, future in futures:
                try:
                    ok, latency = future.result()
                except Exception:
                    ok, latency = False, 0.0
                latencies.append(latency)
                if ok:
                    completed += 1
                else:
                    failed += 1
                now_us = time.monotonic_ns() // 1_000
                outcome = "done" if ok else "failed"
                plan = scheduler.release_task(plan, provider_task, now_us, outcome=outcome)
                plan = scheduler.release_task(plan, device_task, now_us, outcome=outcome)
            executor.shutdown(wait=True)
    elapsed_ms = (time.perf_counter() - started) * 1_000
    return {
        "schema": "hyperreactor.mixed-load-bench.v1",
        "mode": "real-provider" if args.real_provider else "synthetic",
        "branches": args.branches,
        "workers": args.workers,
        "devices": devices,
        "model_pools": pools,
        "admitted": admitted,
        "refused": refused,
        "completed": completed,
        "failed": failed,
        "peak_inflight": peak_inflight,
        "elapsed_ms": round(elapsed_ms, 3),
        "latency_ms": {
            "p50": None if not latencies else round(_percentile(latencies, 0.50) or 0.0, 3),
            "p95": None if not latencies else round(_percentile(latencies, 0.95) or 0.0, 3),
            "samples": len(latencies),
        },
        "per_device": per_device,
    }


def _main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run a credential-free or explicitly live mixed device/model load")
    parser.add_argument("--plan", type=Path, default=Path(__file__).with_name("resource-plan.example.json"))
    parser.add_argument("--devices", default="gpuhub-a,gpuhub-b,dragonrange")
    parser.add_argument("--model-pools", default="deepseek-go-1,deepseek-go-2,deepseek-pro")
    parser.add_argument("--branches", type=int, default=64)
    parser.add_argument("--workers", type=int, default=16)
    parser.add_argument("--lease-us", type=int, default=60_000_000)
    parser.add_argument("--timeout-s", type=float, default=30.0)
    parser.add_argument("--real-provider", action="store_true")
    parser.add_argument("--provider-url")
    parser.add_argument("--key-env", default="DEEPSEEK_API_KEY")
    parser.add_argument("--model", default="deepseek-chat")
    args = parser.parse_args(argv)
    if args.branches <= 0 or args.workers <= 0 or args.lease_us <= 0:
        parser.error("branches, workers and lease-us must be positive")
    try:
        print(json.dumps(run(args), ensure_ascii=False, sort_keys=True))
    except (OSError, json.JSONDecodeError, scheduler.PlanError) as exc:
        parser.error(str(exc))
    return 0


if __name__ == "__main__":
    raise SystemExit(_main())

