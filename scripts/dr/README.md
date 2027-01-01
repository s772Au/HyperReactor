# Dragonrange long-run harness

`run-longrun.ps1` repeats a selected Windows acceptance command and records a
per-process sample while the command is running. The sample includes working
set, private bytes, handle count, and thread count for the command's process
tree. After every round it records candidate `hr-host`, Node, Cargo, browser,
and Firefox processes without terminating processes that do not belong to the
round. This keeps the evidence useful when Dragonrange is also running another
job.

Run from a clean checkout on Dragonrange:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/dr/run-longrun.ps1 `
  -Rounds 30 -SampleSeconds 2 -NpmScript test:desktop
```

For the resident process boundary, use the release suite explicitly:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/dr/run-longrun.ps1 `
  -Rounds 10 -SampleSeconds 5 -NpmScript test:resident -RoundTimeoutSeconds 900
```

For the sensor and effect-router paths, use the infrastructure suite. It
includes the tracking, motion-sensor, duplex-intent, admission and harness
examples without granting any live device effect:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/dr/run-longrun.ps1 `
  -Rounds 10 -SampleSeconds 2 -NpmScript test:infra -RoundTimeoutSeconds 1200
```

`test:host` and `test:runtime-boundaries` are also accepted for repeated host
and lifecycle checks. Keep each scenario in its own output directory so the
process samples and round results remain attributable.

The output directory contains `run.json`, `round-results.jsonl`,
`process-samples.jsonl`, `candidate-processes.jsonl`, one stdout/stderr pair per
round, and `summary.json`. Publish only the summary and a redacted metric
extract. Keep raw logs and paths on the private host. A passing round means the
selected command returned zero before its timeout. It does not prove that the
entire machine has no unrelated process leak.

The harness does not retry a failed round and does not kill candidate processes
outside the child process tree it started. This preserves the evidence for
failure diagnosis and avoids disturbing another concurrent test batch.

