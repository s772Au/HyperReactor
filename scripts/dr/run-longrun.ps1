[CmdletBinding()]
param(
    [string]$Repo = '',
    [ValidateRange(1, 10000)] [int]$Rounds = 10,
    [ValidateRange(1, 3600)] [int]$SampleSeconds = 2,
    [ValidateSet('test:desktop', 'test:resident', 'test:browser', 'test:firefox', 'test:infra', 'test:host', 'test:runtime-boundaries')]
    [string]$NpmScript = 'test:desktop',
    [string]$OutputDirectory = '',
    [ValidateRange(1, 86400)] [int]$RoundTimeoutSeconds = 900
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not [Environment]::Is64BitOperatingSystem) {
    throw 'The Dragonrange long-run harness requires a 64-bit Windows host.'
}
if ([string]::IsNullOrWhiteSpace($Repo)) { $Repo = (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)) }
$repoPath = (Resolve-Path -LiteralPath $Repo).Path
if (-not (Test-Path -LiteralPath (Join-Path $repoPath 'package.json'))) {
    throw "Repository does not contain package.json: $repoPath"
}
if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
    $stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssZ')
    $OutputDirectory = Join-Path $repoPath (Join-Path 'artifacts/dr-longrun' $stamp)
}
New-Item -ItemType Directory -Force -Path $OutputDirectory | Out-Null

function Get-ProcessTreeIds {
    param([Parameter(Mandatory = $true)][int]$RootId)
    $children = @{}
    foreach ($row in @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue)) {
        $parent = [int]$row.ParentProcessId
        if (-not $children.ContainsKey($parent)) { $children[$parent] = [System.Collections.Generic.List[int]]::new() }
        $children[$parent].Add([int]$row.ProcessId)
    }
    $ids = [System.Collections.Generic.HashSet[int]]::new()
    $pending = [System.Collections.Generic.Queue[int]]::new()
    [void]$ids.Add($RootId)
    $pending.Enqueue($RootId)
    while ($pending.Count -gt 0) {
        $parent = $pending.Dequeue()
        if ($children.ContainsKey($parent)) {
            foreach ($child in $children[$parent]) {
                if ($ids.Add($child)) { $pending.Enqueue($child) }
            }
        }
    }
    return @($ids)
}

function Get-TreeSnapshot {
    param(
        [Parameter(Mandatory = $true)][int]$RootId,
        [Parameter(Mandatory = $true)][int]$Round,
        [Parameter(Mandatory = $true)][string]$Phase
    )
    $now = [DateTime]::UtcNow.ToString('o')
    foreach ($id in @(Get-ProcessTreeIds -RootId $RootId)) {
        try {
            $p = Get-Process -Id $id -ErrorAction Stop
            $private = $null
            $working = $null
            $handles = $null
            $threads = $null
            try { $private = [int64]$p.PrivateMemorySize64 } catch {}
            try { $working = [int64]$p.WorkingSet64 } catch {}
            try { $handles = [int]$p.HandleCount } catch {}
            try { $threads = [int]$p.Threads.Count } catch {}
            [pscustomobject]@{
                timestamp_utc = $now
                round = $Round
                phase = $Phase
                pid = [int]$p.Id
                name = [string]$p.ProcessName
                working_set_bytes = $working
                private_bytes = $private
                handle_count = $handles
                thread_count = $threads
            }
        } catch {
            # A short-lived child can disappear between the CIM and Get-Process calls.
        }
    }
}

function Get-CandidateSnapshot {
    $names = @('hr-host', 'node', 'cargo', 'rustc', 'chrome', 'msedge', 'firefox')
    $now = [DateTime]::UtcNow.ToString('o')
    foreach ($p in @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $names -contains $_.ProcessName.ToLowerInvariant() })) {
        [pscustomobject]@{
            timestamp_utc = $now
            pid = [int]$p.Id
            name = [string]$p.ProcessName
            working_set_bytes = $(try { [int64]$p.WorkingSet64 } catch { $null })
            private_bytes = $(try { [int64]$p.PrivateMemorySize64 } catch { $null })
            handle_count = $(try { [int]$p.HandleCount } catch { $null })
            thread_count = $(try { [int]$p.Threads.Count } catch { $null })
        }
    }
}

function Stop-ProcessTree {
    param([int]$RootId)
    foreach ($id in @(Get-ProcessTreeIds -RootId $RootId | Sort-Object -Descending)) {
        try { Stop-Process -Id $id -Force -ErrorAction SilentlyContinue } catch {}
    }
}

$sha = (& git -C $repoPath rev-parse HEAD 2>$null).Trim()
$tool = (& node --version 2>$null).Trim()
$rust = (& rustc --version 2>$null).Trim()
$metadata = [ordered]@{
    schema = 'hyperreactor.dr-longrun/1'
    started_utc = [DateTime]::UtcNow.ToString('o')
    repository = $repoPath
    commit = $sha
    os = [Environment]::OSVersion.VersionString
    architecture = $env:PROCESSOR_ARCHITECTURE
    npm_script = $NpmScript
    rounds_requested = $Rounds
    sample_seconds = $SampleSeconds
    round_timeout_seconds = $RoundTimeoutSeconds
    node = $tool
    rustc = $rust
    samples_file = (Join-Path $OutputDirectory 'process-samples.jsonl')
}
$metadata | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $OutputDirectory 'run.json') -Encoding utf8

$samplesPath = Join-Path $OutputDirectory 'process-samples.jsonl'
$results = [System.Collections.Generic.List[object]]::new()
for ($round = 1; $round -le $Rounds; $round++) {
    $roundLog = Join-Path $OutputDirectory ("round-{0:D4}.log" -f $round)
    $started = [DateTime]::UtcNow
    $proc = $null
    $exitCode = $null
    $timedOut = $false
    try {
        $proc = Start-Process -FilePath 'npm.cmd' -ArgumentList @('run', $NpmScript) -WorkingDirectory $repoPath -RedirectStandardOutput $roundLog -RedirectStandardError ($roundLog + '.err') -PassThru
        foreach ($sample in @(Get-TreeSnapshot -RootId $proc.Id -Round $round -Phase 'started')) { $sample | ConvertTo-Json -Compress | Add-Content -LiteralPath $samplesPath -Encoding utf8 }
        while (-not $proc.HasExited) {
            Start-Sleep -Seconds $SampleSeconds
            foreach ($sample in @(Get-TreeSnapshot -RootId $proc.Id -Round $round -Phase 'running')) { $sample | ConvertTo-Json -Compress | Add-Content -LiteralPath $samplesPath -Encoding utf8 }
            if (([DateTime]::UtcNow - $started).TotalSeconds -ge $RoundTimeoutSeconds) {
                $timedOut = $true
                Stop-ProcessTree -RootId $proc.Id
                break
            }
            $proc.Refresh()
        }
        # Wait even when HasExited was observed in the polling loop. A
        # Process object can report the terminal state before its cached exit
        # code has been populated, which otherwise records a successful npm
        # run as exit_code=null. The bounded wait still preserves the timeout
        # path for a process tree that did not actually terminate.
        if ($proc.HasExited) {
            $proc.WaitForExit()
        } else {
            $proc.WaitForExit(10000) | Out-Null
        }
        $proc.Refresh()
        $exitCode = if ($proc.HasExited) { [int]$proc.ExitCode } else { $null }
        foreach ($sample in @(Get-TreeSnapshot -RootId $proc.Id -Round $round -Phase 'finished')) { $sample | ConvertTo-Json -Compress | Add-Content -LiteralPath $samplesPath -Encoding utf8 }
    } catch {
        $_ | Out-String | Set-Content -LiteralPath ($roundLog + '.runner-error') -Encoding utf8
    } finally {
        if ($null -ne $proc -and -not $proc.HasExited) { Stop-ProcessTree -RootId $proc.Id }
    }
    $candidates = @(Get-CandidateSnapshot)
    $candidates | ForEach-Object { $_ | Add-Member -NotePropertyName round -NotePropertyValue $round -Force; $_ | ConvertTo-Json -Compress | Add-Content -LiteralPath (Join-Path $OutputDirectory 'candidate-processes.jsonl') -Encoding utf8 }
    $result = [pscustomobject]@{
        round = $round
        started_utc = $started.ToString('o')
        finished_utc = [DateTime]::UtcNow.ToString('o')
        exit_code = $exitCode
        timed_out = $timedOut
        passed = (-not $timedOut -and $exitCode -eq 0)
        candidate_process_count = $candidates.Count
        log = (Split-Path -Leaf $roundLog)
    }
    $results.Add($result)
    $result | ConvertTo-Json -Compress | Add-Content -LiteralPath (Join-Path $OutputDirectory 'round-results.jsonl') -Encoding utf8
}

$summary = [ordered]@{
    schema = 'hyperreactor.dr-longrun-summary/1'
    finished_utc = [DateTime]::UtcNow.ToString('o')
    rounds_requested = $Rounds
    rounds_passed = @($results | Where-Object passed).Count
    rounds_failed = @($results | Where-Object { -not $_.passed }).Count
    process_samples = $samplesPath
    candidate_processes = (Join-Path $OutputDirectory 'candidate-processes.jsonl')
    results = $results
    interpretation = 'Process metrics are evidence for this run only. Candidate processes may belong to other local work and are recorded without automatic termination.'
}
$summary | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $OutputDirectory 'summary.json') -Encoding utf8
$summary | ConvertTo-Json -Depth 6
if ($summary.rounds_failed -gt 0) { exit 1 }





