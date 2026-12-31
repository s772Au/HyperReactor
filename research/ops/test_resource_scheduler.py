import copy
import hashlib
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

import resource_scheduler as scheduler


def resource(resource_id, kind, *, state="ready", expires_at_us=None, subscription_concurrency=0):
    return {
        "id": resource_id,
        "kind": kind,
        "architecture": "api" if kind == "subscription" else "amd64",
        "labels": ["synthetic", kind],
        "capacity": {
            "cpu_threads": 32 if kind == "gpuhub" else 0,
            "ram_gib": 120 if kind == "gpuhub" else 0,
            "gpu_count": 2 if kind == "gpuhub" else 0,
            "gpu_vram_gib": 48 if kind == "gpuhub" else 0,
            "subscription_concurrency": subscription_concurrency,
        },
        "state": state,
        "expires_at_us": expires_at_us,
        "probe_at_us": None,
    }


def task(task_id, resource_id="gpuhub-a", *, priority=10, state="queued", queued_at_us=1):
    return {
        "id": task_id,
        "purpose": "synthetic replay",
        "priority": priority,
        "state": state,
        "required": {
            "resource_id": resource_id,
            "cpu_threads": 4,
            "ram_gib": 8,
            "gpu_vram_gib": 4,
            "gpu_indices": [0],
            "subscription_concurrency": 0,
        },
        "allocation": None,
        "queued_at_us": queued_at_us,
        "deadline_us": None,
        "lease_expires_at_us": None,
        "context": {
            "resume_ref": "task://synthetic-replay",
            "owner_label": "test",
            "notes": "public synthetic fixture",
        },
        "checkpoint": None,
    }


def plan_with_tasks(*tasks):
    return {
        "schema": scheduler.SCHEMA,
        "revision": 1,
        "resources": [
            resource("gpuhub-a", "gpuhub"),
            resource("gpuhub-b", "gpuhub"),
            resource("dragonrange", "laptop"),
            resource("deepseek-go-1", "subscription", subscription_concurrency=10),
            resource("deepseek-go-2", "subscription", subscription_concurrency=10),
            resource("deepseek-pro", "subscription", subscription_concurrency=30),
        ],
        "tasks": list(tasks),
        "events": [],
    }


class ResourceSchedulerTests(unittest.TestCase):
    def test_plan_schema_and_digest_are_stable(self):
        plan = plan_with_tasks(task("low"))
        scheduler.validate_plan(plan)
        self.assertEqual(scheduler.state_digest(plan), scheduler.state_digest(copy.deepcopy(plan)))

    def test_validation_rejects_unknown_keys_and_resource_reference(self):
        plan = plan_with_tasks(task("bad", resource_id="missing"))
        with self.assertRaises(scheduler.PlanError):
            scheduler.validate_plan(plan)
        plan = plan_with_tasks(task("ok"))
        plan["extra"] = True
        with self.assertRaises(scheduler.PlanError):
            scheduler.validate_plan(plan)

    def test_priority_order_is_deterministic(self):
        plan = plan_with_tasks(
            task("first", priority=50, queued_at_us=5),
            task("urgent", priority=80, queued_at_us=100),
            task("tie-a", priority=50, queued_at_us=5),
        )
        self.assertEqual(scheduler.next_queued_task(plan), "urgent")
        plan["tasks"][1]["state"] = "running"
        self.assertEqual(scheduler.next_queued_task(plan), "first")

    def test_admission_reserves_capacity_and_rejects_gpu_collision(self):
        plan = plan_with_tasks(task("one"), task("two", priority=1))
        running = scheduler.admit(plan, "one", 10, lease_us=100)
        self.assertEqual(running["tasks"][0]["state"], "running")
        with self.assertRaises(scheduler.PlanError):
            scheduler.admit(running, "two", 11, lease_us=100)

    def test_admission_materializes_isolated_runtime_ids(self):
        plan = plan_with_tasks(task("one"), task("two", resource_id="gpuhub-b"))
        first = scheduler.admit(plan, "one", 10, lease_us=100)
        second = scheduler.admit(first, "two", 11, lease_us=100)
        runtime_one = second["tasks"][0]["context"]["runtime"]
        runtime_two = second["tasks"][1]["context"]["runtime"]
        self.assertTrue(runtime_one["profile_id"].startswith("profile-one-"))
        self.assertTrue(runtime_one["observation_id"].startswith("obs-one-"))
        self.assertNotEqual(runtime_one["profile_id"], runtime_two["profile_id"])
        for value in runtime_one.values():
            self.assertNotIn("/", value)
            self.assertNotIn("\\\\", value)

    def test_runtime_context_rejects_private_path_values(self):
        plan = plan_with_tasks(task("one"))
        plan["tasks"][0]["context"]["runtime"] = {
            "run_id": "run-one",
            "profile_id": "C:/private/profile",
            "observation_id": "obs-one",
        }
        with self.assertRaises(scheduler.PlanError):
            scheduler.validate_plan(plan)

    def test_release_finishes_and_allows_next_task_to_admit(self):
        plan = plan_with_tasks(task("one"), task("two", priority=1))
        running = scheduler.admit(plan, "one", 10, lease_us=100)
        released = scheduler.release_task(running, "one", 20)
        self.assertEqual(released["tasks"][0]["state"], "done")
        self.assertIsNone(released["tasks"][0]["allocation"])
        admitted_next = scheduler.admit(released, "two", 21, lease_us=100)
        self.assertEqual(admitted_next["tasks"][1]["state"], "running")
        with self.assertRaises(scheduler.PlanError):
            scheduler.release_task(admitted_next, "one", 22)

    def test_release_records_failed_and_cancelled_outcomes(self):
        for outcome in ("failed", "cancelled"):
            plan = plan_with_tasks(task("one"))
            running = scheduler.admit(plan, "one", 10, lease_us=100)
            released = scheduler.release_task(running, "one", 20, outcome=outcome, detail="synthetic outcome")
            self.assertEqual(released["tasks"][0]["state"], outcome)
            expected_event = "failed" if outcome == "failed" else "released"
            self.assertEqual(released["events"][-1]["kind"], expected_event)

    def test_subscription_routing_prefers_largest_free_pool_and_honours_preference(self):
        plan = plan_with_tasks()
        self.assertEqual(scheduler.route_subscription(plan, 20), "deepseek-pro")
        self.assertEqual(scheduler.route_subscription(plan, 5, preferred="deepseek-go-2"), "deepseek-go-2")

    def test_resource_expiry_releases_running_task(self):
        plan = plan_with_tasks(task("one"))
        for item in plan["resources"]:
            if item["id"] == "gpuhub-a":
                item["expires_at_us"] = 100
        running = scheduler.admit(plan, "one", 10, lease_us=1000)
        cleaned = scheduler.cleanup_expired(running, 100)
        self.assertEqual(cleaned["tasks"][0]["state"], "expired")
        self.assertIsNone(cleaned["tasks"][0]["allocation"])
        self.assertEqual(cleaned["resources"][0]["state"], "expired")
        self.assertEqual(cleaned["events"][-1]["kind"], "expired")

    def test_checkpoint_records_digest_without_private_path(self):
        plan = plan_with_tasks(task("one"))
        digest = hashlib.sha256(b"fixture").hexdigest()
        checked = scheduler.save_checkpoint(plan, "one", 20, "before-replay", digest)
        self.assertEqual(checked["tasks"][0]["checkpoint"]["sha256"], digest)
        self.assertNotIn("path", checked["tasks"][0]["checkpoint"])

    def test_probe_event_can_be_resource_only(self):
        plan = plan_with_tasks()
        probed = scheduler.probe_resource(plan, "dragonrange", "unknown", 42)
        scheduler.validate_plan(probed)
        self.assertIsNone(probed["events"][-1]["task_id"])
        self.assertEqual(probed["resources"][2]["state"], "unknown")


if __name__ == "__main__":
    unittest.main()
