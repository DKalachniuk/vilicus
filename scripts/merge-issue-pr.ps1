# Verify a Vilicus issue PR. Pass -Merge to merge the verified head on GitHub.
param(
    [Parameter(Mandatory)][ValidateRange(1, 2147483647)][int]$Issue,
    [Parameter(Mandatory)][ValidateRange(1, 2147483647)][int]$PullRequest,
    [switch]$Merge
)

$ErrorActionPreference = 'Stop'
$repo = 'drussilla/vilicus'
$branch = "vilicus/issue-$Issue"

function Read-GitHubJson([string[]]$Arguments) {
    $json = & gh @Arguments
    if ($LASTEXITCODE -ne 0) { throw "GitHub lookup failed ($($Arguments[0]))." }
    ($json -join "`n") | ConvertFrom-Json
}

$pr = Read-GitHubJson @('pr', 'view', "$PullRequest", '--repo', $repo, '--json',
    'author,baseRefName,headRefName,headRefOid,isCrossRepository,isDraft,state,reviewDecision,mergeStateStatus,closingIssuesReferences')
if ($pr.state -ne 'OPEN' -or $pr.isDraft -or $pr.isCrossRepository -or
    $pr.author.login -ne 'drussilla' -or $pr.baseRefName -cne 'main' -or $pr.headRefName -cne $branch -or
    $pr.closingIssuesReferences.Count -ne 1 -or $pr.closingIssuesReferences[0].url -ne "https://github.com/$repo/issues/$Issue") {
    throw "Expected an open, ready, same-repository $branch PR by drussilla closing only #$Issue against main."
}
if ($pr.mergeStateStatus -ne 'CLEAN' -or $pr.reviewDecision -in @('CHANGES_REQUESTED', 'REVIEW_REQUIRED')) {
    throw "GitHub reports merge state '$($pr.mergeStateStatus)' and review decision '$($pr.reviewDecision)'."
}

$sha = $pr.headRefOid
$comparison = Read-GitHubJson @('api', "repos/$repo/compare/main...$sha")
if ($comparison.behind_by -ne 0) { throw 'Update the issue branch from main and test the new head.' }

# Use the Actions workflow identity and PR association as well as the displayed check names.
$runs = Read-GitHubJson @('api', "repos/$repo/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$sha&per_page=100")
$run = $runs.workflow_runs | Where-Object {
    $_.head_sha -eq $sha -and $_.head_branch -ceq $branch -and $_.head_repository.full_name -eq $repo -and
    ($_.pull_requests.number -contains $PullRequest)
} | Sort-Object -Property run_number -Descending | Select-Object -First 1
if (-not $run -or $run.status -ne 'completed' -or $run.conclusion -ne 'success') {
    throw "Waiting for a successful pull_request CI run on $sha."
}
$latest = Read-GitHubJson @('api', "repos/$repo/actions/runs/$($run.id)/jobs?filter=latest&per_page=100")
foreach ($name in 'Format', 'Dependencies (cargo-deny)', 'Build and test (windows)', 'Build and test (linux)') {
    $job = @($latest.jobs | Where-Object name -CEQ $name)
    if ($job.Count -ne 1 -or $job[0].conclusion -ne 'success') { throw "Missing successful CI job '$name'." }
}
$checks = @(Read-GitHubJson @('pr', 'checks', "$PullRequest", '--repo', $repo, '--json', 'bucket,name'))
if ($checks.Count -eq 0 -or @($checks | Where-Object bucket -ne 'pass').Count -gt 0) {
    throw 'All current PR checks must pass before merge.'
}

$ticket = Read-GitHubJson @('issue', 'view', "$Issue", '--repo', $repo, '--json', 'author,state,assignees,labels')
if ($ticket.state -ne 'OPEN' -or $ticket.author.login -ne 'drussilla' -or
    $ticket.labels.name -contains 'ai:hold' -or @($ticket.assignees | Where-Object login -ne 'drussilla').Count -gt 0) {
    throw "Issue #$Issue is closed, held, or outside the worker's queue."
}
if ($Merge) {
    & gh pr merge $PullRequest --repo $repo --merge --match-head-commit $sha
    if ($LASTEXITCODE -ne 0) { throw 'GitHub refused the merge. Recheck the PR before retrying.' }
    $result = Read-GitHubJson @('pr', 'view', "$PullRequest", '--repo', $repo, '--json', 'state,mergeCommit')
    if ($result.state -ne 'MERGED') { throw "PR #$PullRequest is still $($result.state). Recheck on the next pass." }
    "Merged PR #$PullRequest at $($result.mergeCommit.oid)."
} else {
    "PR #$PullRequest passed the issue and CI checks at $sha."
}
