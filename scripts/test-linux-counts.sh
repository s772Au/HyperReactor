#!/usr/bin/env bash
# Run with bash scripts/test-linux-counts.sh. No browser or Cargo build needed.
set -euo pipefail

# shellcheck source=scripts/linux-test-counts.sh
source "$(dirname "${BASH_SOURCE[0]}")/linux-test-counts.sh"

expect_rejection() {
  local label=$1
  shift
  if "$@" >/dev/null 2>&1; then
    echo "FAIL: accepted $label" >&2
    exit 1
  fi
}

# Use the actual Node reporters, including a non-test line like npm emits.
work=$(mktemp -d "${TMPDIR:-/tmp}/hr-linux-counts.XXXXXX")
trap 'rm -rf "$work"' EXIT
echo 'require("node:test")("one", () => {});' >"$work/one.test.cjs"
for reporter in tap spec; do
  log="$work/$reporter.log"
  echo "> node --test" >"$log"
  FORCE_COLOR=0 node --test --test-reporter="$reporter" "$work/one.test.cjs" >>"$log"
  check_node_result "$reporter" 1 1 "$log"
  expect_rejection "wrong $reporter total" check_node_result "$reporter" 2 2 "$log"
  expect_rejection "duplicate $reporter summary" check_node_result "$reporter" 1 1 <(cat "$log" "$log")
  expect_rejection "truncated $reporter summary" check_node_result "$reporter" 1 1 <(sed '/ todo /d' "$log")
  for field in fail cancelled skipped todo; do
    expect_rejection "$reporter $field" check_node_result "$reporter" 1 1 <(sed "s/ $field 0$/ $field 1/" "$log")
  done
done
FORCE_COLOR=1 node --test --test-reporter=spec "$work/one.test.cjs" >"$work/color.log"
check_node_result color 1 1 "$work/color.log"
echo 'require("node:test").skip("deferred", () => {});' >>"$work/one.test.cjs"
FORCE_COLOR=1 node --test --test-reporter=spec "$work/one.test.cjs" >"$work/skip.log"
expect_rejection "colored summary with a skipped test" check_node_result skip 1 1 "$work/skip.log"
expect_rejection "mixed reporters" check_node_result mixed 1 1 <(sed 's/^# pass /ℹ pass /' "$work/tap.log")
expect_rejection "invalid count" check_node_result invalid 1 1 <(sed 's/ todo 0$/ todo ?/' "$work/tap.log")
expect_rejection "missing summary" check_node_result empty 1 1 /dev/null
expect_rejection "empty suite" check_node_result zero 0 0 <(sed -E 's/ (tests|pass) 1$/ \1 0/' "$work/tap.log")
echo "Node result checks passed."

# Exercise the npm aggregate and the single-harness case with filtered tests.
one='running 1 test
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 0.00s'
two='running 3 tests
test host::assembly::tests::phase12_microbench_materialize_owned_vs_shared ... ignored, profiling
running 1 test
test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s'
printf '%s\n' "$one" "$two" >"$work/cargo.log"
check_cargo_result filtered 1 1 <(echo "$one")
check_cargo_result npm-test 2 3 "$work/cargo.log"
expect_rejection "extra ignored" check_cargo_result cargo 2 3 "$work/cargo.log"
expect_rejection "missing ignored" check_cargo_result npm-test 1 1 <(echo "$one")
expect_rejection "substituted ignored test" check_cargo_result npm-test 2 3 <(
  sed 's/phase12_microbench_materialize_owned_vs_shared/unexpected_skip/' "$work/cargo.log"
)
expect_rejection "missing ignored test name" check_cargo_result npm-test 2 3 <(
  sed '/^test .* \.\.\. ignored/d' "$work/cargo.log"
)
expect_rejection "duplicate ignored record" check_cargo_result npm-test 2 3 <(
  sed '/^test .* \.\.\. ignored/p' "$work/cargo.log"
)
expect_rejection "wrong harness count" check_cargo_result npm-test 1 3 "$work/cargo.log"
expect_rejection "wrong pass count" check_cargo_result npm-test 2 4 "$work/cargo.log"
expect_rejection "failed test" check_cargo_result cargo 1 1 <(echo "${one/0 failed/1 failed}")
expect_rejection "missing ignored field" check_cargo_result cargo 1 1 <(echo "${one/0 ignored;/}")
expect_rejection "empty harness in aggregate" check_cargo_result npm-test 2 2 <(echo "${one/1 passed/0 passed}"; echo "$two")
expect_rejection "partial Cargo result" check_cargo_result cargo 1 1 <(echo "${one%% 0 measured*}")
expect_rejection "missing header" check_cargo_result cargo 1 1 <(echo "$one" | tail -n 1)
expect_rejection "unfinished harness" check_cargo_result npm-test 2 3 <(cat "$work/cargo.log"; echo "running 1 test")
# The aggregate is correct, but the first harness gained a pass and the second lost one.
expect_rejection "shifted counts" check_cargo_result npm-test 2 3 <(
  echo "${one/1 passed/2 passed}"
  echo "${two/2 passed/1 passed}"
)
echo "Cargo result checks passed."

run_logged success "$work/command.log" printf 'complete\n' >"$work/stdout"
cmp "$work/stdout" "$work/command.log"
grep -qx complete "$work/command.log"
expect_rejection "failed log write" run_logged unwritable "$work" echo 'complete'
if run_logged failed "$work/command.log" bash -c 'exit 42' 2>"$work/error"; then
  echo "FAIL: lost the command failure" >&2
  exit 1
else
  [[ $? == 42 ]]
fi
echo "Command and log checks passed."
