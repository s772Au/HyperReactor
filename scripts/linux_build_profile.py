"""Time a Linux Cargo workload in a temporary export of a trusted local commit."""

import argparse
import io
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
TESTS = ("contract_doc", "contract_tg", "ring_autonomy", "regress_emission_time")
EDIT = b"\n// Local incremental compilation measurement.\n"


def export_commit(root, commit, destination):
    archive = subprocess.check_output(["git", "archive", "--format=tar", commit], cwd=root)
    with tarfile.open(fileobj=io.BytesIO(archive)) as snapshot:
        snapshot.extractall(destination, filter="data")


def phases(workload):
    if workload == "build":
        args = ["--bin", "hr-host"]
        yield "clean", args, None
        yield "unchanged", args, None
        yield "bin-comment", args, "kernel/src/bin/hr-host.rs"
        yield "lib-comment", args, "kernel/src/lib.rs"
    elif workload in ("check", "check-touch", "lib"):
        args = ["--lib"] if workload == "lib" else ["--all-targets", "--keep-going"]
        for name in ("clean", "unchanged"):
            yield name, args, None
        if workload == "check-touch":
            yield "lib-touch", args, "kernel/src/lib.rs"
            yield "post-touch", args, None
    else:
        args = [item for test in TESTS for item in ("--test", test)]
        yield "compile-tests", [*args, "--no-run"], None
        yield "run-tests", args, None


def allocated_kib(target):
    return int(subprocess.check_output(["du", "-sk", target]).split()[0])


def measure(command, source, env):
    # wait4 reports per-invocation CPU and the largest individual RSS in KiB
    # on Linux. RUSAGE_CHILDREN would retain the maximum across earlier phases.
    start = time.monotonic()
    with subprocess.Popen(command, cwd=source, env=env, stdout=sys.stderr) as child:
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
    return {
        "exit_code": child.returncode,
        "wall_s": round(time.monotonic() - start, 4),
        "user_s": round(usage.ru_utime, 4),
        "system_s": round(usage.ru_stime, 4),
        "max_rss_kib": usage.ru_maxrss,
    }


def profile(args, root):
    incremental = args.incremental
    if incremental is None:
        incremental = int(args.workload in ("build", "check-touch"))
    subcommand = "test" if args.workload == "lib" else args.workload
    if args.workload == "check-touch":
        subcommand = "check"
    command = ["cargo", subcommand, "--offline", "--locked", "--all-features",
               "--manifest-path", "kernel/Cargo.toml", "--jobs", str(args.jobs), "--timings"]
    with tempfile.TemporaryDirectory(prefix="hr-build-") as scratch:
        source = Path(scratch) / "source"
        target = Path(scratch) / "target"
        export_commit(root, args.commit, source)
        target.mkdir()
        # Cargo can redirect intermediate objects independently of target-dir.
        env = dict(os.environ, CARGO_TARGET_DIR=str(target), CARGO_BUILD_BUILD_DIR=str(target),
                   CARGO_INCREMENTAL=str(incremental))
        metadata = {
            "commit": args.commit,
            "machine": platform.machine(),
            "rustc": subprocess.check_output(["rustc", "-V"], cwd=source, text=True).strip(),
            "cargo": subprocess.check_output(["cargo", "-V"], cwd=source, text=True).strip(),
            "incremental": incremental,
        }
        timing = target / "cargo-timings" / "cargo-timing.html"
        for name, extra, edit in phases(args.workload):
            if name == "lib-touch":
                os.utime(source / edit)
            elif edit:
                with (source / edit).open("r+b") as file:
                    file.seek(0, os.SEEK_END)
                    file.write(EDIT)
            before = allocated_kib(target)
            # A failed invocation might not regenerate Cargo's latest-report link.
            timing.unlink(missing_ok=True)
            result = measure(command + extra, source, env)
            record = dict(metadata, phase=name, command=command + extra, **result,
                          target_before_kib=before, target_after_kib=allocated_kib(target))
            print(json.dumps(record), flush=True)
            if args.timings_dir and timing.exists():
                shutil.copyfile(timing, args.timings_dir / (name + ".html"))
            code = result["exit_code"]
            if code:
                return code if code > 0 else 128 - code
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workload", choices=("build", "check", "check-touch", "lib", "test"),
                        help="hr-host builds, all-target checks, all-target checks before and "
                             "after touching lib.rs, cold/warm library tests, or separate "
                             "compile and run costs for four integration suites")
    parser.add_argument("--commit", default="HEAD", help="trusted local revision (default HEAD)")
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--incremental", choices=(0, 1), type=int,
                        help="Cargo incremental compilation (default 1 for build and check-touch, "
                             "0 otherwise)")
    parser.add_argument("--timings-dir", type=Path, help="new directory for Cargo HTML reports")
    args = parser.parse_args(argv)
    if sys.platform != "linux":
        parser.error("Linux is required for wait4 RSS and disk measurements")
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    resolved = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", "--end-of-options", args.commit + "^{commit}"],
        cwd=ROOT, stdout=subprocess.PIPE, text=True,
    )
    if resolved.returncode:
        parser.error("cannot resolve a local commit")
    args.commit = resolved.stdout.strip()
    if args.timings_dir:
        try:
            args.timings_dir.mkdir()
        except OSError as error:
            parser.error(str(error))
    return profile(args, ROOT)


if __name__ == "__main__":
    sys.exit(main())
