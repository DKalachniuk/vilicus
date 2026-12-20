# Exercise pickup against a simulated GitHub issue. No network or credentials needed.
$ErrorActionPreference = 'Stop'
$claim = Join-Path $PSScriptRoot '../claim-issue.ps1'

function gh {
    $global:LASTEXITCODE = 0
    $command = $args -join ' '
    if ($command -like '*query=query *planningStatuses*') {
        $response = @{data=@{repository=@{planningStatuses=@{nodes=@(@{id='status-4'; name='In progress'})}}}}
    } elseif ($command -eq 'api repos/drussilla/vilicus/issues/14') {
        $response = $mockIssue
    } elseif ($command -like '*setIssueStatus*') {
        if ($args -notcontains 'issue=issue-14' -or $args -notcontains 'status=status-4') {
            throw "Wrong mutation arguments: $command"
        }
        $writes.Add($command)
        if ($case -eq 'API failure') { $global:LASTEXITCODE = 1; return }
        $mockIssue.status = @{id='status-4';name='In progress'}
        $id = if ($case -eq 'unconfirmed') { 'wrong-id' } else { $mockIssue.node_id }
        $response = @{data=@{setIssueStatus=@{issue=@{id=$id;status=$mockIssue.status}}}}
    } else {
        throw "Unexpected GitHub call: $command"
    }
    ConvertTo-Json -InputObject $response -Depth 8 -Compress
}

foreach ($case in 'Backlog','Todo','In progress','In review','Done','missing status','held','assigned elsewhere','closed','foreign author','PR','API failure','unconfirmed') {
    $writes = [System.Collections.Generic.List[string]]::new()
    $mockIssue = @{number=14;node_id='issue-14';state='open';user=@{login='drussilla'};labels=@();assignees=@();status=@{name='Todo'}}
    switch ($case) {
        { $_ -in 'Backlog','Todo','In progress','In review','Done' } { $mockIssue.status.name = $case }
        'missing status' { $mockIssue.Remove('status') }
        'held' { $mockIssue.labels = @(@{name='ai:hold'}) }
        'assigned elsewhere' { $mockIssue.assignees = @(@{login='other'}) }
        'closed' { $mockIssue.state = 'closed' }
        'foreign author' { $mockIssue.user.login = 'other' }
        'PR' { $mockIssue.pull_request = @{url='pull/14'} }
    }
    $passed = $true
    try { & $claim -Issue 14 | Out-Null } catch { $passed = $false }
    $eligible = $case -in 'Backlog','Todo'
    $expectedWrites = [int]($eligible -or $case -in 'unconfirmed','API failure')
    if ($passed -ne $eligible -or $writes.Count -ne $expectedWrites) {
        throw "Unexpected pickup for '$case': success=$passed, writes=$($writes.Count)"
    }
    if ($eligible) {
        $claimedAgain = $true
        try { & $claim -Issue 14 | Out-Null } catch { $claimedAgain = $false }
        if ($claimedAgain -or $writes.Count -ne 1) { throw 'A second pickup claimed an In progress issue.' }
    }
}
'Issue pickup checks passed.'
