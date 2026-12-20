# Offline regression checks for the GitHub merge decision.
$ErrorActionPreference = 'Stop'
$gate = Join-Path $PSScriptRoot '../merge-issue-pr.ps1'
$repo = 'drussilla/vilicus'
$sha = '0123456789abcdef0123456789abcdef01234567'

function gh {
    $global:LASTEXITCODE = 0
    $command = $args -join ' '
    $result = switch -Wildcard ($command) {
        'pr view *closingIssuesReferences' { $pr }
        'api */compare/*' { @{ behind_by = 0 } }
        'api */workflows/*' { @{ workflow_runs = @($run) } }
        'api */jobs?*' { @{ jobs = $jobs } }
        'pr checks *' { @{ name = 'CI'; bucket = $bucket } }
        'issue view *' { $ticket }
        'pr merge *' {
            if ($command -ne "pr merge 20 --repo $repo --merge --match-head-commit $sha") {
                throw "Unexpected merge arguments: $command"
            }
            $mergeCalls.Add($command)
            return
        }
        'pr view *state,mergeCommit' { @{ state = 'MERGED'; mergeCommit = @{ oid = 'merge-sha' } } }
        default { throw "Unexpected GitHub call: $command" }
    }
    ConvertTo-Json -InputObject $result -Depth 8 -Compress
}

$requiredJobs = 'Format', 'Dependencies (cargo-deny)', 'Build and test (windows)', 'Build and test (linux)'
$cases = 'eligible', 'verify only', 'held', 'foreign issue', 'old head', 'pending check', 'review requested', 'draft'
$cases += $requiredJobs | ForEach-Object { "missing $_" }
foreach ($case in $cases) {
    $pr = @{
        state = 'OPEN'; isDraft = $false; isCrossRepository = $false; author = @{login='drussilla'}
        headRefName = 'vilicus/issue-10'; headRefOid = $sha; baseRefName = 'main'
        mergeStateStatus = 'CLEAN'; reviewDecision = ''
        closingIssuesReferences = @(@{url="https://github.com/$repo/issues/10"})
    }
    $run = @{
        id = 100; run_number = 1; status = 'completed'; conclusion = 'success'; head_sha = $sha
        head_branch = $pr.headRefName; head_repository = @{full_name=$repo}; pull_requests = @(@{number=20})
    }
    $ticket = @{state='OPEN'; author=@{login='drussilla'}; labels=@(); assignees=@()}
    $jobs = $requiredJobs | Where-Object { $case -ne "missing $_" } | ForEach-Object {
        @{name=$_; conclusion='success'}
    }
    $bucket = 'pass'
    $mergeCalls = [System.Collections.Generic.List[string]]::new()
    switch ($case) {
        'held' { $ticket.labels = @(@{name='ai:hold'}) }
        'foreign issue' { $pr.closingIssuesReferences[0].url = 'https://github.com/other/project/issues/10' }
        'old head' { $run.head_sha = 'different-sha' }
        'pending check' { $bucket = 'pending' }
        'review requested' { $pr.reviewDecision = 'CHANGES_REQUESTED' }
        'draft' { $pr.isDraft = $true }
    }
    $passed = $true
    try { & $gate -Issue 10 -PullRequest 20 -Merge:($case -ne 'verify only') | Out-Null }
    catch { $passed = $false }
    if ($passed -ne ($case -in @('eligible','verify only')) -or $mergeCalls.Count -ne [int]($case -eq 'eligible')) {
        throw "Unexpected result for '$case': passed=$passed, merge calls=$($mergeCalls.Count)"
    }
}
'Merge decision checks passed.'
