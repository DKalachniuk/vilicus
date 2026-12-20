# Run from any directory. Each invocation appends one release run to the CSV history.
param(
    [string]$HistoryPath = (Join-Path $PSScriptRoot '../.benchmarks/terminal-history.csv'),
    [ValidateRange(0, 65535)][int]$CpuWorkers = 0
)
$ErrorActionPreference = 'Stop'
$historyFile = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($HistoryPath)
$saved = @{}
foreach ($name in 'Path', 'RUSTUP_TOOLCHAIN', 'NO_COLOR', 'VILICUS_BENCH_CPU_WORKERS') {
    $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    if ($CpuWorkers -gt [Environment]::ProcessorCount) { throw 'CPU workers exceed the available logical processors.' }
    $env:VILICUS_BENCH_CPU_WORKERS = "$CpuWorkers"
    . ./scripts/dev-env.ps1
    $stamp = [DateTime]::UtcNow.ToString('o')
    $rustc = rustc -V
    $target = ((rustc -vV | Select-String '^host: ') -replace '^host: ', '')
    $revision = git rev-parse --short HEAD
    $dirty = [bool](git status --porcelain)
    $machine = [Environment]::MachineName
    # Bump when fixtures or units change, so comparisons stay meaningful.
    $suite = 'terminal-v1'

    function Invoke-Workload([string[]]$CargoArgs) {
        $output = & cargo test --release --locked @CargoArgs -- --ignored --exact --nocapture --test-threads=1
        if ($LASTEXITCODE -ne 0) { throw ($output -join [Environment]::NewLine) }
        $found = foreach ($line in $output) {
            if ($line -match 'VILICUS_BENCH (\{.*\})') { $Matches[1] | ConvertFrom-Json }
        }
        if (-not $found) { throw "No measurements for $CargoArgs" }
        $found
    }

    $metrics = @(
        Invoke-Workload @('-p', 'vilicus', '--bin', 'vilicus', 'terminal::tests::perf::terminal_workloads')
        Invoke-Workload @('-p', 'vilicus-client', '--test', 'terminal_perf', 'key_round_trip')
        Invoke-Workload @('-p', 'vilicus', '--bin', 'vilicus', 'terminal::tests::perf::acknowledged_frame')
    )
    $previous = @{}
    if (Test-Path -LiteralPath $historyFile) {
        foreach ($row in (Import-Csv -LiteralPath $historyFile)) {
            if ($row.Suite -eq $suite -and $row.Machine -eq $machine -and $row.Target -eq $target -and
                [int]$row.CpuWorkers -eq $CpuWorkers) {
                $previous[$row.Case] = $row
            }
        }
    }
    $rows = foreach ($metric in $metrics) {
        [pscustomobject]@{
            StartedUtc = $stamp; Suite = $suite; Machine = $machine; Target = $target
            Rustc = $rustc; Revision = $revision; Dirty = $dirty; Case = $metric.case
            CpuWorkers = $CpuWorkers; Samples = $metric.samples; Unit = $metric.unit
            Median = ([double]$metric.median).ToString('R', [CultureInfo]::InvariantCulture)
            P95 = if ($null -ne $metric.p95) { ([double]$metric.p95).ToString('R', [CultureInfo]::InvariantCulture) }
        }
    }
    [void][IO.Directory]::CreateDirectory((Split-Path -Parent $historyFile))
    $rows | Export-Csv -LiteralPath $historyFile -Append
    $rows | Select-Object Case, Unit, Samples, @{n='Median';e={'{0:N3}' -f [double]$_.Median}},
        @{n='P95';e={if ($_.P95) { '{0:N3}' -f [double]$_.P95 }}},
        @{n='Median vs previous';e={
            $last = $previous[$_.Case]
            if ($last -and [double]$last.Median -gt 0) {
                '{0:+0.0%;-0.0%;0.0%}' -f (([double]$_.Median / [double]$last.Median) - 1)
            }
        }} | Format-Table -AutoSize
    Write-Host "History saved to $historyFile"
} finally {
    foreach ($name in $saved.Keys) {
        if ($null -eq $saved[$name]) {
            Remove-Item "Env:$name" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')
        }
    }
    Pop-Location
}
