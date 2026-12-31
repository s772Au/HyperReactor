#!/usr/bin/env python3
"""Structural checks for the Windows/Linux x64 gate manifest and CI drafts."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
CI_DIR = HERE.parent
REPO = CI_DIR.parent.parent
if str(CI_DIR) not in sys.path:
    sys.path.insert(0, str(CI_DIR))

import run_gate


class PlatformMatrixTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.manifest = run_gate.load_manifest(REPO / "scripts" / "ci" / "gates.json", REPO)

    def step(self, layer: str, step_id: str):
        steps = {step.id: step for step in self.manifest.layers[layer].steps}
        self.assertIn(step_id, steps, f'{layer} must contain {step_id}')
        return steps[step_id]

    def test_windows_and_linux_have_complementary_fast_and_integration_layers(self) -> None:
        self.assertTrue({'fast-windows', 'integration-windows', 'fast-linux', 'integration-linux'} <= set(self.manifest.layers))
        for layer in ('fast-windows', 'integration-windows', 'fast-linux', 'integration-linux'):
            self.assertGreater(len(self.manifest.layers[layer].steps), 0)

    def test_shared_adapter_ipc_suite_runs_on_both_integration_platforms(self) -> None:
        for layer in ('integration-windows', 'integration-linux'):
            step = self.step(layer, 'ipc-adapter')
            self.assertEqual(step.run, ("npm", "run", "test:adapter"))
            self.assertEqual(step.kind, 'cargo-test')
            self.assertTrue(step.expect_tests)
            self.assertTrue({"rust", "ipc", "adapter"} <= set(step.features))

    def test_shared_storage_wait_and_cancellation_suites_run_on_both_integration_platforms(self) -> None:
        for layer in ('integration-windows', 'integration-linux'):
            step = self.step(layer, 'platform-contracts')
            self.assertEqual(step.run, ('npm', 'run', 'test:platform'))
            self.assertEqual(step.kind, 'cargo-test')
            self.assertTrue(step.expect_tests)
            self.assertTrue({'rust', 'sqlite', 'paths', 'persistence', 'waiting', 'cancellation'} <= set(step.features))

    def test_windows_only_managed_lifecycle_is_gated_on_windows(self) -> None:
        step = self.step('integration-windows', 'managed-lifecycle-windows')
        self.assertEqual(step.run, ('cargo', 'test', '--locked', '--all-features', '--manifest-path', 'kernel/Cargo.toml', '--test', 'managed_lifecycle', '--', '--test-threads=2'))
        self.assertEqual(step.kind, 'cargo-test')
        self.assertTrue(step.expect_tests)
        self.assertTrue({'windows', 'process', 'managed'} <= set(step.features))
        # Linux only runs the portable hash test of this Windows-only subsystem.
        self.assertNotIn('managed-lifecycle-windows', {s.id for s in self.manifest.layers['integration-linux'].steps})
        self.assertEqual(self.step('integration-linux', 'linux-managed-hash').run, ('cargo', 'test', '--locked', '--all-features', '--manifest-path', 'kernel/Cargo.toml', '--test', 'managed_lifecycle'))

    def test_complexity_ratchet_and_ci_tool_tests_are_enforced_in_fast_layers(self) -> None:
        complexity = self.step('fast-windows', 'quality-complexity')
        self.assertEqual(complexity.run, ('python', 'scripts/ci/complexity_gate.py'))
        self.assertEqual(complexity.kind, 'tool')
        self.assertFalse(complexity.expect_tests)
        # Linux complexity needs its own clean baseline; it is not assumed equal to Windows.
        self.assertNotIn('quality-complexity', {s.id for s in self.manifest.layers['fast-linux'].steps})
        for layer in ('fast-windows', 'fast-linux'):
            unit = self.step(layer, 'ci-unit-tests')
            self.assertEqual(unit.run, ('python', '-m', 'unittest', 'discover', '-s', 'scripts/ci/tests', '-p', 'test_*.py'))
            self.assertEqual(unit.kind, 'tool')
            self.assertFalse(unit.expect_tests)

    def test_linux_extended_adopts_both_pr248_browser_gaps(self) -> None:
        launch = self.step("extended-linux", "adapter-launch")
        self.assertEqual(launch.run, ("env", "HRT_TEST_SYSTEM_CHROMIUM=1", "node", "--test", "browser/adapter-launch.test.mjs"))
        self.assertEqual(launch.kind, 'node-test')
        self.assertTrue(launch.expect_tests)
        host = self.step("extended-linux", "host-process-linux")
        self.assertEqual(host.run, ("npm", "run", "test:host-process:linux"))
        self.assertEqual(host.kind, 'cargo-test')
        self.assertTrue(host.expect_tests)
        for step_id in ('browser-rust', 'browser-js', 'resident-release'):
            self.step('extended-linux', step_id)

    @staticmethod
    def draft(name: str) -> str:
        return (CI_DIR / "workflows" / name).read_text(encoding="utf-8")

    def test_ci_draft_is_pinned_windows_linux_matrix_with_linux_prerequisites(self) -> None:
        text = self.draft("ci.yml")
        for token in ('windows-2025', 'ubuntu-24.04', 'fast-windows', 'integration-windows', 'fast-linux', 'integration-linux'):
            self.assertIn(token, text)
        for dependency in ('build-essential', 'pkg-config', 'libssl-dev', 'procps'):
            self.assertIn(dependency, text)
        self.assertIn("test -r /proc/self/status", text)
        self.assertNotIn('runs-on: ubuntu-latest', text)
        self.assertNotIn('runs-on: windows-latest', text)

    def test_extended_and_release_drafts_keep_an_explicit_pinned_linux_x64_job(self) -> None:
        extended = self.draft("extended.yml")
        self.assertIn("extended-linux:", extended)
        self.assertIn("test -x /usr/bin/chromium", extended)
        self.assertIn("--layer extended-linux", extended)
        release = self.draft("release.yml")
        self.assertIn("runs-on: ubuntu-24.04", release)
        self.assertIn("linux-core:", release)
        self.assertIn("runs-on: [self-hosted, linux, x64, chromium]", release)
        self.assertNotIn("runs-on: ubuntu-latest", release)


if __name__ == "__main__":
    unittest.main()
