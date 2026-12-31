"""Small, credential-free resource and task queue state machine.

The module deliberately models capacity and audit state only. It never opens
an SSH connection, calls a provider, or reads a credential. Provider adapters
may project their observations into this schema later.
"""
from __future__ import annotations

import copy
import hashlib
import json
import argparse
from pathlib import Path
from typing import Any

SCHEMA = "hyperreactor.resource-plan/1"
RESOURCE_STATES = {"ready", "queued", "busy", "offline", "expired", "unknown"}
TASK_STATES = {"queued", "running", "done", "failed", "expired", "cancelled"}
RESOURCE_KINDS = {"laptop", "gpuhub", "subscription"}
EVENT_KINDS = {"created", "probed", "admitted", "checkpointed", "released", "expired", "failed"}
MAX_RESOURCES = 64
MAX_TASKS = 256
MAX_EVENTS = 4096


class PlanError(ValueError):
    """A plan violates the public schema or a state transition guard."""


def _keys(value: Any, expected: set[str], label: str) -> None:
    if not isinstance(value, dict) or set(value) != expected:
        raise PlanError(f"invalid {label} keys")


def _string(value: Any, label: str, *, max_bytes: int = 256) -> str:
    if not isinstance(value, str) or not value or len(value.encode("utf-8")) > max_bytes:
        raise PlanError(f"invalid {label}")
    return value


def _nonnegative_int(value: Any, label: str) -> int:
    if type(value) is not int or value < 0:
        raise PlanError(f"invalid {label}")
    return value


def _positive_int(value: Any, label: str) -> int:
    value = _nonnegative_int(value, label)
    if value == 0:
        raise PlanError(f"invalid {label}")
    return value


def _optional_sha(value: Any, label: str) -> str | None:
    if value is None:
        return None
    value = _string(value, label, max_bytes=64)
    if len(value) != 64 or any(char not in "0123456789abcdefABCDEF" for char in value):
        raise PlanError(f"invalid {label}")
    return value.lower()


def _identifier(value: Any, label: str, *, max_bytes: int = 160) -> str:
    value = _string(value, label, max_bytes=max_bytes)
    if value.lower() != value or value[0] not in "abcdefghijklmnopqrstuvwxyz0123456789":
        raise PlanError(f"invalid {label}")
    if any(char not in "abcdefghijklmnopqrstuvwxyz0123456789-._" for char in value):
        raise PlanError(f"invalid {label}")
    return value


def _validate_runtime(runtime: Any) -> None:
    _keys(runtime, {"run_id", "profile_id", "observation_id"}, "task.context.runtime")
    for key in ("run_id", "profile_id", "observation_id"):
        _identifier(runtime[key], f"task.context.runtime.{key}")


def _validate_capacity(capacity: Any, kind: str) -> None:
    _keys(capacity, {"cpu_threads", "ram_gib", "gpu_count", "gpu_vram_gib", "subscription_concurrency"}, "capacity")
    for key in ("cpu_threads", "ram_gib", "gpu_count", "gpu_vram_gib", "subscription_concurrency"):
        _nonnegative_int(capacity[key], f"capacity.{key}")
    if kind == "subscription":
        if capacity["subscription_concurrency"] == 0:
            raise PlanError("subscription must expose concurrency")
    elif capacity["subscription_concurrency"] != 0:
        raise PlanError("non-subscription resource cannot expose subscription concurrency")


def _validate_resource(resource: Any) -> None:
    _keys(resource, {"id", "kind", "architecture", "labels", "capacity", "state", "expires_at_us", "probe_at_us"}, "resource")
    resource_id = _string(resource["id"], "resource.id", max_bytes=96)
    if resource_id.lower() != resource_id or any(char not in "abcdefghijklmnopqrstuvwxyz0123456789-_" for char in resource_id):
        raise PlanError("resource.id must be lowercase ascii")
    kind = _string(resource["kind"], "resource.kind")
    if kind not in RESOURCE_KINDS:
        raise PlanError("unsupported resource kind")
    _string(resource["architecture"], "resource.architecture", max_bytes=32)
    labels = resource["labels"]
    if not isinstance(labels, list) or len(labels) > 32 or any(not isinstance(label, str) for label in labels):
        raise PlanError("invalid resource.labels")
    _validate_capacity(resource["capacity"], kind)
    if resource["state"] not in RESOURCE_STATES:
        raise PlanError("unsupported resource.state")
    for key in ("expires_at_us", "probe_at_us"):
        value = resource[key]
        if value is not None:
            _nonnegative_int(value, f"resource.{key}")
    if kind == "subscription" and resource["architecture"] != "api":
        raise PlanError("subscription architecture must be api")


def _validate_allocation(allocation: Any) -> None:
    _keys(allocation, {"resource_id", "cpu_threads", "ram_gib", "gpu_vram_gib", "gpu_indices", "subscription_concurrency"}, "allocation")
    _string(allocation["resource_id"], "allocation.resource_id", max_bytes=96)
    _nonnegative_int(allocation["cpu_threads"], "allocation.cpu_threads")
    _nonnegative_int(allocation["ram_gib"], "allocation.ram_gib")
    _nonnegative_int(allocation["gpu_vram_gib"], "allocation.gpu_vram_gib")
    _nonnegative_int(allocation["subscription_concurrency"], "allocation.subscription_concurrency")
    indices = allocation["gpu_indices"]
    if not isinstance(indices, list) or len(indices) > 16 or any(type(index) is not int or index < 0 for index in indices):
        raise PlanError("invalid allocation.gpu_indices")
    if len(indices) != len(set(indices)):
        raise PlanError("allocation.gpu_indices must be unique")


def _validate_task(task: Any) -> None:
    _keys(task, {"id", "purpose", "priority", "state", "required", "allocation", "queued_at_us", "deadline_us", "lease_expires_at_us", "context", "checkpoint"}, "task")
    task_id = _string(task["id"], "task.id", max_bytes=96)
    if task_id.lower() != task_id or any(char not in "abcdefghijklmnopqrstuvwxyz0123456789-_" for char in task_id):
        raise PlanError("task.id must be lowercase ascii")
    _string(task["purpose"], "task.purpose", max_bytes=512)
    priority = _nonnegative_int(task["priority"], "task.priority")
    if priority > 100:
        raise PlanError("task.priority must be 0..100")
    if task["state"] not in TASK_STATES:
        raise PlanError("unsupported task.state")
    _validate_allocation(task["required"])
    if task["allocation"] is not None:
        _validate_allocation(task["allocation"])
    for key in ("queued_at_us", "deadline_us", "lease_expires_at_us"):
        value = task[key]
        if value is not None:
            _nonnegative_int(value, f"task.{key}")
    context = task["context"]
    base_context_keys = {"resume_ref", "owner_label", "notes"}
    if set(context) not in (base_context_keys, base_context_keys | {"runtime"}):
        raise PlanError("invalid task.context keys")
    _string(context["resume_ref"], "task.context.resume_ref", max_bytes=256)
    _string(context["owner_label"], "task.context.owner_label", max_bytes=128)
    _string(context["notes"], "task.context.notes", max_bytes=1024)
    if "runtime" in context:
        _validate_runtime(context["runtime"])
    checkpoint = task["checkpoint"]
    if checkpoint is not None:
        _keys(checkpoint, {"label", "sha256", "saved_at_us"}, "task.checkpoint")
        _string(checkpoint["label"], "task.checkpoint.label", max_bytes=256)
        _optional_sha(checkpoint["sha256"], "task.checkpoint.sha256")
        _nonnegative_int(checkpoint["saved_at_us"], "task.checkpoint.saved_at_us")


def _validate_event(event: Any) -> None:
    _keys(event, {"seq", "at_us", "kind", "task_id", "resource_id", "detail"}, "event")
    _positive_int(event["seq"], "event.seq")
    _nonnegative_int(event["at_us"], "event.at_us")
    if event["kind"] not in EVENT_KINDS:
        raise PlanError("unsupported event.kind")
    if event["task_id"] is not None:
        _string(event["task_id"], "event.task_id", max_bytes=96)
    _string(event["resource_id"], "event.resource_id", max_bytes=96)
    _string(event["detail"], "event.detail", max_bytes=512)


def validate_plan(plan: Any) -> dict[str, Any]:
    """Validate and return a deep copy of a resource plan."""
    _keys(plan, {"schema", "revision", "resources", "tasks", "events"}, "plan")
    if plan["schema"] != SCHEMA:
        raise PlanError("unsupported plan schema")
    _positive_int(plan["revision"], "plan.revision")
    resources = plan["resources"]
    tasks = plan["tasks"]
    events = plan["events"]
    if not isinstance(resources, list) or len(resources) > MAX_RESOURCES:
        raise PlanError("invalid resource count")
    if not isinstance(tasks, list) or len(tasks) > MAX_TASKS:
        raise PlanError("invalid task count")
    if not isinstance(events, list) or len(events) > MAX_EVENTS:
        raise PlanError("invalid event count")
    resource_ids: set[str] = set()
    for resource in resources:
        _validate_resource(resource)
        if resource["id"] in resource_ids:
            raise PlanError("duplicate resource id")
        resource_ids.add(resource["id"])
    task_ids: set[str] = set()
    runtime_ids: set[str] = set()
    for task in tasks:
        _validate_task(task)
        if task["id"] in task_ids:
            raise PlanError("duplicate task id")
        task_ids.add(task["id"])
        runtime = task["context"].get("runtime")
        if runtime is not None:
            for key in ("run_id", "profile_id", "observation_id"):
                if runtime[key] in runtime_ids:
                    raise PlanError("duplicate task runtime id")
                runtime_ids.add(runtime[key])
        if task["required"]["resource_id"] not in resource_ids:
            raise PlanError("task requirement references unknown resource")
        allocation = task["allocation"]
        if allocation is not None and allocation["resource_id"] not in resource_ids:
            raise PlanError("task allocation references unknown resource")
    previous_seq = 0
    for event in events:
        _validate_event(event)
        if event["seq"] <= previous_seq:
            raise PlanError("event sequence must increase")
        previous_seq = event["seq"]
        if event["task_id"] is not None and event["task_id"] not in task_ids:
            raise PlanError("event references unknown task")
        if event["resource_id"] not in resource_ids:
            raise PlanError("event references unknown resource")
    return copy.deepcopy(plan)


def _resource(plan: dict[str, Any], resource_id: str) -> dict[str, Any]:
    for resource in plan["resources"]:
        if resource["id"] == resource_id:
            return resource
    raise PlanError("unknown resource")


def _task(plan: dict[str, Any], task_id: str) -> dict[str, Any]:
    for task in plan["tasks"]:
        if task["id"] == task_id:
            return task
    raise PlanError("unknown task")


def _append_event(plan: dict[str, Any], now_us: int, kind: str, task: dict[str, Any] | None, resource_id: str, detail: str) -> None:
    if len(plan["events"]) >= MAX_EVENTS:
        plan["events"].pop(0)
    next_seq = plan["events"][-1]["seq"] + 1 if plan["events"] else 1
    plan["events"].append({"seq": next_seq, "at_us": now_us, "kind": kind, "task_id": task["id"] if task else None, "resource_id": resource_id, "detail": detail})
    plan["revision"] += 1


def _active_allocations(plan: dict[str, Any], resource_id: str, *, exclude_task: str | None = None) -> list[dict[str, Any]]:
    return [
        task["allocation"]
        for task in plan["tasks"]
        if task["id"] != exclude_task and task["state"] == "running" and task["allocation"] and task["allocation"]["resource_id"] == resource_id
    ]


def _fits(resource: dict[str, Any], requested: dict[str, Any], active: list[dict[str, Any]]) -> bool:
    capacity = resource["capacity"]
    if requested["cpu_threads"] + sum(item["cpu_threads"] for item in active) > capacity["cpu_threads"]:
        return False
    if requested["ram_gib"] + sum(item["ram_gib"] for item in active) > capacity["ram_gib"]:
        return False
    if len(requested["gpu_indices"]) + sum(len(item["gpu_indices"]) for item in active) > capacity["gpu_count"]:
        return False
    if requested["gpu_vram_gib"] + sum(item["gpu_vram_gib"] for item in active) > capacity["gpu_vram_gib"]:
        return False
    used_gpu = {index for item in active for index in item["gpu_indices"]}
    if used_gpu.intersection(requested["gpu_indices"]):
        return False
    if requested["subscription_concurrency"] + sum(item["subscription_concurrency"] for item in active) > capacity["subscription_concurrency"]:
        return False
    return True


def admit(plan: Any, task_id: str, now_us: int, *, lease_us: int) -> dict[str, Any]:
    """Admit one queued task when its resource and expiry guards pass."""
    if type(now_us) is not int or now_us < 0 or type(lease_us) is not int or lease_us <= 0:
        raise PlanError("invalid admission clock or lease")
    result = validate_plan(plan)
    task = _task(result, task_id)
    if task["state"] != "queued":
        raise PlanError("only queued tasks can be admitted")
    if task["deadline_us"] is not None and now_us >= task["deadline_us"]:
        task["state"] = "expired"
        _append_event(result, now_us, "expired", task, task["required"]["resource_id"], "task deadline elapsed before admission")
        return result
    resource = _resource(result, task["required"]["resource_id"])
    if resource["state"] != "ready" or resource["expires_at_us"] is not None and now_us >= resource["expires_at_us"]:
        raise PlanError("resource is unavailable or expired")
    active = _active_allocations(result, resource["id"])
    if not _fits(resource, task["required"], active):
        raise PlanError("resource capacity is occupied")
    if "runtime" not in task["context"]:
        base = task["id"][:48]
        stamp = str(now_us)
        task["context"]["runtime"] = {
            "run_id": f"run-{base}-{stamp}",
            "profile_id": f"profile-{base}-{stamp}",
            "observation_id": f"obs-{base}-{stamp}",
        }
    task["allocation"] = copy.deepcopy(task["required"])
    task["state"] = "running"
    task["lease_expires_at_us"] = now_us + lease_us
    _append_event(result, now_us, "admitted", task, resource["id"], "capacity and lease admitted")
    return result


def next_queued_task(plan: Any) -> str | None:
    """Return the deterministic next task id, or ``None`` for an empty queue."""
    result = validate_plan(plan)
    queued = [task for task in result["tasks"] if task["state"] == "queued"]
    if not queued:
        return None
    queued.sort(key=lambda task: (-task["priority"], task["queued_at_us"] or 0, task["id"]))
    return queued[0]["id"]


def release_task(plan: Any, task_id: str, now_us: int, *, outcome: str = "done", detail: str = "task completed") -> dict[str, Any]:
    """Finish one running task and release its reservation.

    ``outcome`` is one of ``done``, ``failed``, or ``cancelled``. Only a
    running task can be released, which makes duplicate completion a visible
    error instead of silently double-freeing capacity.
    """
    if outcome not in {"done", "failed", "cancelled"}:
        raise PlanError("unsupported task outcome")
    if type(now_us) is not int or now_us < 0:
        raise PlanError("invalid release clock")
    result = validate_plan(plan)
    task = _task(result, task_id)
    if task["state"] != "running" or task["allocation"] is None:
        raise PlanError("only running tasks can be released")
    _string(detail, "release.detail", max_bytes=512)
    resource_id = task["allocation"]["resource_id"]
    task["state"] = outcome
    task["allocation"] = None
    task["lease_expires_at_us"] = None
    event_kind = "failed" if outcome == "failed" else "released"
    _append_event(result, now_us, event_kind, task, resource_id, detail)
    return result


def cleanup_expired(plan: Any, now_us: int) -> dict[str, Any]:
    """Expire stale leases and resource reservations without touching secrets."""
    if type(now_us) is not int or now_us < 0:
        raise PlanError("invalid cleanup clock")
    result = validate_plan(plan)
    expired_resources = set()
    for resource in result["resources"]:
        if resource["expires_at_us"] is not None and now_us >= resource["expires_at_us"]:
            was_expired = resource["state"] == "expired"
            resource["state"] = "expired"
            expired_resources.add(resource["id"])
            if not was_expired:
                _append_event(result, now_us, "expired", None, resource["id"], "resource lease elapsed")
    for task in result["tasks"]:
        lease_expired = task["lease_expires_at_us"] is not None and now_us >= task["lease_expires_at_us"]
        resource_expired = task["state"] == "running" and task["allocation"] and task["allocation"]["resource_id"] in expired_resources
        if task["state"] == "running" and (lease_expired or resource_expired):
            task["state"] = "expired"
            resource_id = task["allocation"]["resource_id"]
            task["allocation"] = None
            task["lease_expires_at_us"] = None
            detail = "resource lease elapsed" if resource_expired and not lease_expired else "task lease elapsed"
            _append_event(result, now_us, "expired", task, resource_id, detail)
    return result


def route_subscription(plan: Any, concurrency: int, *, preferred: str | None = None) -> str:
    """Choose a subscription pool by deterministic free concurrency."""
    concurrency = _positive_int(concurrency, "subscription concurrency")
    result = validate_plan(plan)
    candidates = []
    for resource in result["resources"]:
        if resource["kind"] != "subscription" or resource["state"] != "ready":
            continue
        if preferred is not None and resource["id"] != preferred:
            continue
        active = _active_allocations(result, resource["id"])
        used = sum(item["subscription_concurrency"] for item in active)
        free = resource["capacity"]["subscription_concurrency"] - used
        if free >= concurrency:
            candidates.append((-free, resource["id"]))
    if not candidates:
        raise PlanError("no subscription pool has free concurrency")
    return min(candidates)[1]


def save_checkpoint(plan: Any, task_id: str, now_us: int, label: str, sha256: str) -> dict[str, Any]:
    """Record a resumable checkpoint by label and digest, never by private path."""
    result = validate_plan(plan)
    task = _task(result, task_id)
    _string(label, "checkpoint.label", max_bytes=256)
    digest = _optional_sha(sha256, "checkpoint.sha256")
    if digest is None or type(now_us) is not int or now_us < 0:
        raise PlanError("checkpoint requires time and SHA-256")
    task["checkpoint"] = {"label": label, "sha256": digest, "saved_at_us": now_us}
    resource_id = task["allocation"]["resource_id"] if task["allocation"] else task["required"]["resource_id"]
    _append_event(result, now_us, "checkpointed", task, resource_id, f"checkpoint {label}")
    return result


def probe_resource(plan: Any, resource_id: str, state: str, now_us: int) -> dict[str, Any]:
    """Apply an adapter's redacted probe result, including DR unknown/offline."""
    result = validate_plan(plan)
    resource = _resource(result, resource_id)
    if state not in RESOURCE_STATES:
        raise PlanError("unsupported probe state")
    if type(now_us) is not int or now_us < 0:
        raise PlanError("invalid probe clock")
    resource["state"] = state
    resource["probe_at_us"] = now_us
    _append_event(result, now_us, "probed", None, resource_id, f"probe state={state}")
    return result


def state_digest(plan: Any) -> str:
    """Stable SHA-256 over canonical plan state for audit handoff."""
    validated = validate_plan(plan)
    encoded = json.dumps(validated, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


def _main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Validate a credential-free HyperReactor resource plan")
    parser.add_argument("command", choices=("validate", "digest"))
    parser.add_argument("plan", type=Path)
    args = parser.parse_args(argv)
    try:
        plan = json.loads(args.plan.read_text(encoding="utf-8"))
        validated = validate_plan(plan)
    except (OSError, json.JSONDecodeError, PlanError) as exc:
        parser.error(str(exc))
    if args.command == "validate":
        print(f"valid schema={validated['schema']} revision={validated['revision']}")
    else:
        print(state_digest(validated))
    return 0


if __name__ == "__main__":
    raise SystemExit(_main())
