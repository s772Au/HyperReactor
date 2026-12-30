#!/usr/bin/env bash
# HyperReactor Linux portability verification.
#
# One command from the repository root (or anywhere):
#     bash scripts/verify-linux-portability.sh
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
# Verify each libtest harness and the one opt-in npm benchmark by name.
# Require one complete Node TAP or spec summary per suite. Review changes in
# suite size before updating expected counts. Keep timeouts and assertions
# intact. Test the checks offline with bash scripts/test-linux-counts.sh.
#
# The branch's evidence was gathered on WSL2 Ubuntu 22.04.5 (Node v24.24.0 via
# /opt/node24; system default v22.23.1; browser leg with Chrome for Testing
# 159.0.8154.112 at /usr/bin/chromium).
# This script is the handoff for a clean Debian run; read its SKIPPED lines.

set -euo pipefail

# rustup installs cargo and rustc in ~/.cargo/bin, which non-login shells may not see.
if [[ -d "$HOME/.cargo/bin" ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

cd "$(dirname "${BASH_SOURCE[0]}")/.."
ROOT=$PWD

say() { printf '\n== %s ==\n' "$*"; }

LOG_DIR=$(mktemp -d "${TMPDIR:-/tmp}/hr-linux-verify.XXXXXX")
trap 'rm -rf "$LOG_DIR"' EXIT

# shellcheck source=scripts/linux-test-counts.sh
source "$ROOT/scripts/linux-test-counts.sh"

run_cargo_tests() {
  local label=$1
  local expected_lines=$2
  local expected_passed=$3
  shift 3
  local log="$LOG_DIR/cargo-$label.log"
  run_logged "$label" "$log" cargo test --locked --manifest-path kernel/Cargo.toml --all-features "$@"
  check_cargo_result "$label" "$expected_lines" "$expected_passed" "$log"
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
git rev-parse --short=12 HEAD 2>/dev/null || true
uname -sr
if [[ -r /etc/os-release ]]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  echo "${PRETTY_NAME:-unknown distribution}"
fi

missing=()
for tool in rustc cargo gcc node npm pgrep git; do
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
npm -v
pgrep --version | head -n 1
if [[ -x /usr/bin/chromium ]]; then
  echo "chromium: $(/usr/bin/chromium --version 2>/dev/null | head -n 1)"
else
  echo "chromium: /usr/bin/chromium is not executable; step 9 will be reported as skipped"
fi

if [[ $(node -e 'console.log(Number(process.versions.node.split(".")[0]))') -lt 24 ]]; then
  echo "WARN: Node.js 24 is the documented runtime; this host has $(node -v)." >&2
fi

say "step 1: cargo check, all features and all targets"
cargo check --locked --manifest-path kernel/Cargo.toml --all-features --all-targets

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

say "step 8: locked JavaScript dependencies and the default npm test suite"
npm ci --ignore-scripts --no-audit --no-fund
run_logged "npm-test" "$LOG_DIR/npm-test.log" npm test
check_cargo_result "npm-test" 37 1517 "$LOG_DIR/npm-test.log"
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
