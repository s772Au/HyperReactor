#!/usr/bin/env bash
# HyperReactor Linux portability verification.
#
# One command from the repository root (or anywhere):
#     bash scripts/verify-linux-portability.sh
# For CI jobs which already compile all targets and run npm test:
#     bash scripts/verify-linux-portability.sh --fixtures-only
# This runs only the Linux fixtures (steps 2-7), with the same result checks.
#
# Needs: Linux x86_64, stable Rust, a C toolchain, pkg-config, libssl-dev
# (bundled SQLite / native-tls), Node.js and npm, procps (pgrep) and a mounted
# procfs. Debian/Ubuntu: sudo apt-get install -y build-essential pkg-config
# libssl-dev procps git
#
# No model key, account or paid endpoint is used. The first run needs access
# to the Cargo and npm registries.
#
# Optional browser leg: if /usr/bin/chromium is executable, the script also
# runs the system-Chromium adapter suite and seven host-process checks. If it
# is absent those checks are reported as skipped, never as passing.
#
# Every test command is guarded by its result counts: libtest summary lines and
# passed figures must equal the expected values, and Node test summaries (TAP or spec) must report
# their expected tests/pass counts with zero failed or skipped. A filter that
# matches zero tests is a failure, not a pass. If a suite intentionally changes
# size, review it and update the expected count; never widen a timeout or weaken
# an assertion to make the guard pass.
#
# The branch's evidence was gathered on WSL2 Ubuntu 22.04.5 (Node v24.24.0 via
# /opt/node24; system default v22.23.1; browser leg with Chrome for Testing
# 159.0.8154.112 at /usr/bin/chromium).
# This script is the handoff for a clean Debian run; read its SKIPPED lines.

set -euo pipefail

fixtures_only=false
if (( $# )); then
  if [[ $# != 1 || $1 != --fixtures-only ]]; then
    echo "usage: bash scripts/verify-linux-portability.sh [--fixtures-only]" >&2
    exit 2
  fi
  fixtures_only=true
fi

# rustup installs cargo and rustc in ~/.cargo/bin, which non-login shells may not see.
if [[ -d "$HOME/.cargo/bin" ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

cd "$(dirname "${BASH_SOURCE[0]}")/.."
ROOT=$PWD

say() { printf '\n== %s ==\n' "$*"; }

LOG_DIR=$(mktemp -d "${TMPDIR:-/tmp}/hr-linux-verify.XXXXXX")
trap 'rm -rf "$LOG_DIR"' EXIT

# Run a command, keep its output for result-count checking, and fail on its exit code.
run_logged() {
  local label=$1
  local log=$2
  shift 2
  local rc
  set +e
  "$@" 2>&1 | tee "$log"
  rc=${PIPESTATUS[0]}
  set -e
  if (( rc != 0 )); then
    echo "FAIL: [$label] exited with status $rc" >&2
    exit "$rc"
  fi
}

# Require the exact libtest summary (lines, passed, zero failed). A filter that
# matches zero tests exits 0 with "0 passed", which must never count as a pass.
check_cargo_result() {
  local label=$1
  local expected_lines=$2
  local expected_passed=$3
  local log=$4
  local counts lines passed failed ignored
  counts=$(awk '
    /^test result: / {
      lines++
      for (i = 1; i <= NF; i++) {
        if ($i == "passed;") passed += $(i - 1)
        if ($i == "failed;") failed += $(i - 1)
        if ($i == "ignored;") ignored += $(i - 1)
      }
    }
    END { printf "%d %d %d %d", lines + 0, passed + 0, failed + 0, ignored + 0 }
  ' "$log")
  read -r lines passed failed ignored <<<"$counts"
  if (( lines != expected_lines || passed != expected_passed || failed != 0 )); then
    echo "FAIL: [$label] expected $expected_lines libtest result line(s) with $expected_passed passed and 0 failed; saw $lines line(s): $passed passed, $failed failed, $ignored ignored." >&2
    echo "A zero-test filter or an unexpected suite size is a failure here. Review the tests; do not widen timeouts or weaken assertions to make this pass." >&2
    exit 1
  fi
  echo "COUNT: [$label] $passed passed, $failed failed, $ignored ignored ($lines libtest result line(s))."
}

run_cargo_tests() {
  local label=$1
  local expected_lines=$2
  local expected_passed=$3
  shift 3
  local log="$LOG_DIR/cargo-$label.log"
  run_logged "$label" "$log" cargo test --locked --manifest-path kernel/Cargo.toml --all-features "$@"
  check_cargo_result "$label" "$expected_lines" "$expected_passed" "$log"
}

# Node's test runner prints either TAP ("# tests N", Node 22 / non-TTY) or the
# spec reporter ("ℹ tests N", Node 24 default). Require every counted test to
# pass and none to be skipped; an empty Node suite must not become a green step.
check_node_result() {
  local label=$1
  local expected_tests=$2
  local expected_passed=$3
  local log=$4
  local counts tests passed failed cancelled skipped todo
  counts=$(awk '
    ($1 == "#" || $1 == "ℹ") && $2 == "tests" && $3 ~ /^[0-9]+$/ { tests = $3 }
    ($1 == "#" || $1 == "ℹ") && $2 == "pass" && $3 ~ /^[0-9]+$/ { passed = $3 }
    ($1 == "#" || $1 == "ℹ") && $2 == "fail" && $3 ~ /^[0-9]+$/ { failed = $3 }
    ($1 == "#" || $1 == "ℹ") && $2 == "cancelled" && $3 ~ /^[0-9]+$/ { cancelled = $3 }
    ($1 == "#" || $1 == "ℹ") && $2 == "skipped" && $3 ~ /^[0-9]+$/ { skipped = $3 }
    ($1 == "#" || $1 == "ℹ") && $2 == "todo" && $3 ~ /^[0-9]+$/ { todo = $3 }
    END { printf "%d %d %d %d %d %d", tests + 0, passed + 0, failed + 0, cancelled + 0, skipped + 0, todo + 0 }
  ' "$log")
  read -r tests passed failed cancelled skipped todo <<<"$counts"
  if (( tests != expected_tests || passed != expected_passed || failed != 0 || cancelled != 0 || skipped != 0 || todo != 0 )); then
    echo "FAIL: [$label] expected tests=$expected_tests pass=$expected_passed with 0 failed/cancelled/skipped/todo; saw tests=$tests pass=$passed fail=$failed cancelled=$cancelled skipped=$skipped todo=$todo." >&2
    exit 1
  fi
  echo "COUNT: [$label] $passed/$tests passed, 0 failed, 0 skipped."
}

run_node_tests() {
  local label=$1
  local expected_tests=$2
  local expected_passed=$3
  shift 3
  local log="$LOG_DIR/node-$label.log"
  run_logged "$label" "$log" "$@"
  check_node_result "$label" "$expected_tests" "$expected_passed" "$log"
}

if [[ $(uname -s) != Linux ]]; then
  echo "This script checks Linux behavior and must run on Linux (uname -s=$(uname -s))." >&2
  exit 2
fi

say "step 0: environment and prerequisites"
git rev-parse HEAD 2>/dev/null || true
uname -srm
if [[ -r /etc/os-release ]]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  echo "${PRETTY_NAME:-unknown distribution}"
fi

missing=()
tools=(rustc cargo gcc node pgrep git)
if [[ $fixtures_only == false ]]; then
  tools+=(npm)
fi
for tool in "${tools[@]}"; do
  command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
done
if (( ${#missing[@]} )); then
  echo "Missing required tools: ${missing[*]}" >&2
  echo "Debian/Ubuntu: sudo apt-get install -y build-essential pkg-config libssl-dev procps git" >&2
  echo "Install stable Rust and Node.js 24 (the documented runtime)." >&2
  exit 2
fi
[[ -r /proc/self/status ]] || { echo "procfs (/proc) is required by the W0 process checks." >&2; exit 2; }

rustc -V
cargo -V
node -v
pgrep --version | head -n 1
if [[ $fixtures_only == false ]]; then
  npm -v
  if [[ -x /usr/bin/chromium ]]; then
    echo "chromium: $(/usr/bin/chromium --version 2>/dev/null | head -n 1)"
  else
    echo "chromium: /usr/bin/chromium is not executable; step 9 will be reported as skipped"
  fi
fi

if [[ $(node -e 'console.log(Number(process.versions.node.split(".")[0]))') -lt 24 ]]; then
  echo "WARN: Node.js 24 is the documented runtime; this host has $(node -v)." >&2
fi

if [[ $fixtures_only == false ]]; then
  say "step 1: cargo check, all features and all targets"
  cargo check --locked --manifest-path kernel/Cargo.toml --all-features --all-targets
fi

say "step 2: program routing and cutover on Linux (contract_slots)"
run_cargo_tests contract_slots 1 15 --test contract_slots

say "step 3: portable artifact hashing; managed worker tests stay Windows-gated (managed_lifecycle)"
run_cargo_tests managed_lifecycle 1 1 --test managed_lifecycle

say "step 4: W7 program frames after the device scene is observed (w7_program_frames)"
run_cargo_tests w7_program_frames 1 3 --test w7_program_frames

say "step 5: change_watch admission checks synchronised with scripted frame replies"
run_cargo_tests change_watch-saturated 1 1 --test change_watch -- --exact saturated_shared_watcher_keeps_the_waiting_peer_ahead_of_newer_changes
run_cargo_tests change_watch-waiting 1 1 --test change_watch -- --exact a_waiting_change_coalesces_without_recharging_and_rechecks_burst_or_revoke

say "step 6: Unix local-page URL encoding and the adapter boundary"
run_cargo_tests file_url-relative 1 1 --lib -- --exact adapter::file_url::tests::local_file_url_resolves_a_relative_benchmark_fixture
run_cargo_tests file_url-escapes 1 1 --lib -- --exact adapter::file_url::tests::local_file_url_escapes_original_path_bytes_once
run_cargo_tests host-process-local-page-url 1 1 --test host_process -- --exact local_page_url_preserves_unix_file_names_at_the_adapter_boundary

say "step 7: W0 host/adapter shutdown in private Linux process groups"
run_cargo_tests w0_process 1 8 --test w0_process -- --test-threads=1

if [[ $fixtures_only == true ]]; then
  say "Linux fixtures passed (steps 2-7 only). All-target, npm and browser checks were not run."
  exit 0
fi

say "step 8: locked JavaScript dependencies and the default npm test suite"
npm ci --ignore-scripts --no-audit --no-fund
run_logged "npm-test" "$LOG_DIR/npm-test.log" npm test
check_cargo_result "npm-test" 38 1529 "$LOG_DIR/npm-test.log"
check_node_result "desktop-adapter" 12 12 "$LOG_DIR/npm-test.log"

if [[ -x /usr/bin/chromium ]]; then
  say "step 9: system Chromium browser fixtures"
  run_node_tests adapter-launch 2 2 env HRT_TEST_SYSTEM_CHROMIUM=1 node --test browser/adapter-launch.test.mjs
  run_node_tests adapter-linux 60 60 npm run test:adapter:linux
  run_logged "host-process-linux" "$LOG_DIR/cargo-host-process-linux.log" npm run test:host-process:linux
  check_cargo_result "host-process-linux" 2 7 "$LOG_DIR/cargo-host-process-linux.log"
else
  say "SKIPPED: /usr/bin/chromium is not executable"
  echo "The browser adapter and the seven Chromium host-process checks did not run."
  echo "Install system Chromium at /usr/bin/chromium and rerun to verify them."
fi

say "done"
echo "All non-skipped checks finished. SKIPPED lines, if any, are not passes."
