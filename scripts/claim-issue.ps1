# Claim a new issue after the worker has checked PR history and active ownership.
param([Parameter(Mandatory)][ValidateRange(1, 2147483647)][int]$Issue)

$ErrorActionPreference = 'Stop'
$repo = 'drussilla/vilicus'

function Read-GitHubJson([string[]]$Arguments) {
    $json = & gh @Arguments
    if ($LASTEXITCODE -ne 0) { throw "GitHub request failed for issue #$Issue." }
    ($json -join "`n") | ConvertFrom-Json
}

$query = 'query { repository(owner:"drussilla",name:"vilicus") { planningStatuses(first:100) { nodes { id name } } } }'
$statuses = Read-GitHubJson @('api', 'graphql', '-f', "query=$query")
$target = @($statuses.data.repository.planningStatuses.nodes | Where-Object name -eq 'In progress')
if ($target.Count -ne 1 -or !$target[0].id) { throw 'Could not resolve the In progress issue status.' }

# The scheduled worker runs on the controller machine. Serialize simultaneous pickups
# there so the second caller sees the first caller's status change.
$locked = $false
$mutex = [System.Threading.Mutex]::new($false, "vilicus-drussilla-issue-$Issue")
try {
    try { $locked = $mutex.WaitOne(0) }
    catch [System.Threading.AbandonedMutexException] { $locked = $true }
    if (!$locked) { throw "Another worker is claiming issue #$Issue." }

    $ticket = Read-GitHubJson @('api', "repos/$repo/issues/$Issue")
    if ($ticket.number -ne $Issue -or !$ticket.node_id -or $ticket.pull_request -or
        $ticket.state -ne 'open' -or $ticket.user.login -ne 'drussilla' -or
        $ticket.labels.name -contains 'ai:hold' -or @($ticket.assignees | Where-Object login -ne 'drussilla').Count -gt 0) {
        throw "Issue #$Issue is outside the worker's queue."
    }
    if ($ticket.status.name -notin @('Backlog','Todo')) {
        throw "Issue #$Issue must be in Backlog or Todo for a new pickup. Current status: '$($ticket.status.name)'."
    }

    $mutation = 'mutation($issue:ID!, $status:ID!) { setIssueStatus(input:{issueId:$issue,statusId:$status}) { issue { id status { id name } } } }'
    $result = Read-GitHubJson @('api', 'graphql', '-f', "query=$mutation", '-f', "issue=$($ticket.node_id)", '-f', "status=$($target[0].id)")
    $updated = $result.data.setIssueStatus.issue
    if ($updated.id -cne $ticket.node_id -or $updated.status.id -cne $target[0].id) {
        throw "GitHub did not confirm the status change for issue #$Issue."
    }
    "Claimed issue #$Issue ($($ticket.status.name) → $($updated.status.name))."
} finally {
    if ($locked) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}
