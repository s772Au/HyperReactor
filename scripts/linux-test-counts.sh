# Result checks shared by verify-linux-portability.sh and test-linux-counts.sh.

# Both callers enable pipefail. Preserve the command's status, and never
# count a partial log when tee could not finish writing it.
run_logged() {
  local label=$1 log=$2
  shift 2
  local -a status
  if ! "$@" 2>&1 | tee "$log"; then
    status=("${PIPESTATUS[@]}")
    if (( status[0] != 0 )); then
      echo "FAIL: [$label] exited with status ${status[0]}" >&2
      return "${status[0]}"
    fi
    echo "FAIL: [$label] could not record the full test log" >&2
    return "${status[1]}"
  fi
}

# Node 24 defaults to the spec reporter even when output is piped. Older
# Node versions use TAP. Require one complete summary from either reporter.
check_node_result() {
  local label=$1
  local expected_tests=$2
  local expected_passed=$3
  local log=$4
  local counts tests passed failed cancelled skipped todo
  if ! counts=$(awk '
    # FORCE_COLOR keeps the spec reporter colors even through tee.
    /\033/ { gsub(/\033\[[0-9;]*m/, "") }
    ($1 == "#" || $1 == "ℹ") && $2 ~ /^(tests|pass|fail|cancelled|skipped|todo)$/ {
      if (NF != 3 || $3 !~ /^[0-9]+$/ || ($2 in count) || (fields && prefix != $1)) bad = 1
      prefix = $1
      count[$2] = $3
      fields++
    }
    END {
      if (bad || fields != 6) exit 1
      printf "%d %d %d %d %d %d", count["tests"], count["pass"], count["fail"],
        count["cancelled"], count["skipped"], count["todo"]
    }
  ' "$log"); then
    echo "FAIL: [$label] expected one complete Node TAP or spec summary." >&2
    return 1
  fi
  read -r tests passed failed cancelled skipped todo <<<"$counts"
  if (( tests == 0 || passed != tests || tests != expected_tests || passed != expected_passed || failed != 0 || cancelled != 0 || skipped != 0 || todo != 0 )); then
    echo "FAIL: [$label] expected Node tests=$expected_tests pass=$expected_passed with 0 failed/cancelled/skipped/todo; saw tests=$tests pass=$passed fail=$failed cancelled=$cancelled skipped=$skipped todo=$todo." >&2
    return 1
  fi
  echo "COUNT: [$label] $passed/$tests passed, 0 failed, 0 skipped."
}

# Keep suite sizes at the call sites. The only intentional skip in npm test
# is a profiling benchmark. A different skipped test must not take its place.
check_cargo_result() {
  local label=$1
  local expected_lines=$2
  local expected_passed=$3
  local log=$4
  local expected_ignored=0 allowed=''
  if [[ $label == npm-test ]]; then
    expected_ignored=1
    allowed=host::assembly::tests::phase12_microbench_materialize_owned_vs_shared
  fi
  local counts lines passed failed ignored
  if ! counts=$(awk -v allowed="$allowed" '
    # Recovery tests may launch a one-test subprocess and intentionally
    # stop it before it emits a summary. Keep the outer harness count.
    pending && /^running 1 test$/ { next }
    /^running [0-9]+ tests?$/ {
      if (pending || $2 == 0) bad = 1
      pending = $2
      next
    }
    /^test [^ ]+ \.\.\. ignored(,|$)/ {
      if (!pending || $2 != allowed) bad = 1
      skipped++
    }
    /^test result:/ {
      if ($0 !~ /^test result: ok\. [0-9]+ passed; [0-9]+ failed; [0-9]+ ignored; 0 measured; [0-9]+ filtered out; finished in [0-9]+(\.[0-9]+)?s$/ ||
          $4 == 0 || pending != $4 + $6 + $8 || skipped + 0 != $8) bad = 1
      pending = 0
      skipped = 0
      lines++
      passed += $4
      failed += $6
      ignored += $8
    }
    END {
      if (bad || pending || !lines) exit 1
      printf "%d %d %d %d", lines, passed, failed, ignored
    }
  ' "$log"); then
    echo "FAIL: [$label] incomplete libtest harness or unexpected ignored test (allowed: ${allowed:-none})." >&2
    return 1
  fi
  read -r lines passed failed ignored <<<"$counts"
  if (( lines != expected_lines || passed != expected_passed || failed != 0 || ignored != expected_ignored )); then
    echo "FAIL: [$label] expected $expected_lines libtest result line(s) with $expected_passed passed, 0 failed, $expected_ignored ignored; saw $lines line(s): $passed passed, $failed failed, $ignored ignored." >&2
    return 1
  fi
  echo "COUNT: [$label] $passed passed, $failed failed, $ignored ignored ($lines libtest result line(s))."
}
