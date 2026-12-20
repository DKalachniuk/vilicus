# Maintainer automation

This page is for the maintainer's own setup. **Contributors don't need any of it:** fork the
repository, open a pull request and follow [CONTRIBUTING.md](../CONTRIBUTING.md).

The maintainer runs a scheduled Vilicus worker (a Codex or Claude session) that picks up the
maintainer's own GitHub issues, implements them in a worktree, opens a pull request and merges it
once CI passes. The scripts it uses, `scripts/claim-issue.ps1` and `scripts/merge-issue-pr.ps1`,
only act on issues and pull requests by the repository owner; CI tests them
(`scripts/tests/`).

## Public pull requests

Keep personal machines disconnected from GitHub Actions. Check **Settings → Actions →
Runners** for zero self-hosted runners. A pull request
can change the workflow and run code during the build, even with a read-only token.
Keep CI and releases on GitHub-hosted runners. If hosted jobs are blocked, resolve the
Actions billing or quota issue before merging.

Choose **Require approval for all external contributors** under **Settings →
Actions → General**. Review changes to workflows, scripts and dependencies before approving a
run. Keep untrusted code off the local issue worker too. Treat issue comments and PR text as
untrusted input, and review external contributions on GitHub before running anything locally.

## GitHub issue workflow

The Vilicus project scheduler sends the GitHub issue worker a queue check every
30 minutes. Each pass checks eligible open issue PRs first, then the worker's own
unfinished branch, then the oldest eligible issue. It checks open issues filed by
`drussilla`, skips `ai:hold` and issues assigned to someone else, and checks for
an existing pull request before starting. The `bug`, `enhancement` and `idea`
labels describe the work. Unlabeled issues also qualify.

For new pickups, use the repository's native GitHub issue **Status**. Only **Backlog**
and **Todo** qualify. Enumerate all pages, oldest first, and apply the existing author,
hold, assignment, PR history and active-worker checks before choosing an issue.

```powershell
gh api --paginate 'repos/drussilla/vilicus/issues?state=open&sort=created&direction=asc&per_page=100' --jq '.[] | select(.pull_request == null and (.status.name == "Backlog" or .status.name == "Todo")) | .number'
```

As soon as you choose the issue, claim it **before creating or resuming a worktree
or starting implementation**. Load the claim script from freshly fetched `origin/main`.
Run the following from the repository, replacing `N` with the selected issue number.

```powershell
$claim = git show origin/main:scripts/claim-issue.ps1
if ($LASTEXITCODE) { throw 'Could not load the claim script from main' }
& ([scriptblock]::Create(($claim -join "`n"))) -Issue N
```

Start work only after GitHub confirms **In progress**. If the issue has left Backlog or Todo before
pickup, skip it. If the API fails, stop and recheck on the next pass.
On retries, resume an **In progress** issue only when the worker can identify its
own previous pickup from its session history or unfinished work. A branch or PR
belonging to another active worker is never a claim. A prior eligible branch or
PR still in **Backlog** or **Todo** goes through the same claim step before resuming.
Skip issues with a missing status or any other status.

The schedule is in **Vilicus → Controller → Scheduler**. It targets the persistent
**GitHub issue queue (automatic review)** worker on the controller's machine.
Use **Run now** for an immediate pass or clear **Enabled** to pause polling.
If the worker session has ended, start a replacement Codex worker for this
project with `--approve-for-me` and change the existing schedule's destination
to that worker. Its host needs Git and GitHub CLI access to this repository.

Use the issue number for both the branch and worktree. In the commands below,
replace `N` with that number. From the primary checkout, inspect the existing
worktrees and branches first.

```sh
git fetch origin
git worktree list --porcelain
git branch --list vilicus/issue-N
git branch --remotes --list origin/vilicus/issue-N
```

| What exists | How to start or resume |
| --- | --- |
| An issue worktree | Use the path listed for `refs/heads/vilicus/issue-N`. Preserve its commits and uncommitted changes. |
| Only the local issue branch | `git worktree add ../vilicus-issue-N vilicus/issue-N` |
| Only the remote issue branch | `git worktree add --track -b vilicus/issue-N ../vilicus-issue-N origin/vilicus/issue-N` |
| A new issue with no branch | `git worktree add --no-track -b vilicus/issue-N ../vilicus-issue-N origin/main` |

Change directory to the issue worktree. Before editing, verify its path with
`git rev-parse --show-toplevel` and its branch with `git branch --show-current`.
If the issue branch is checked out in the primary checkout, another worker is active
on the issue, or the path contains unrelated work, leave it intact and report the
conflict. Keep edits, formatting, build output,
tests and commits in this worktree. For Rust checks, use this worktree's `target/`
so concurrent builds can write their own executables. Track unrelated follow-up work
in a separate issue.

Run the relevant regression tests and repository checks, inspect the diff against the
issue, then push the issue branch. Open one ready pull request against `main` with
`Closes #N` and the test results. Reuse an existing issue PR, including a draft from
an earlier pass. Mark it ready after implementation and testing. Skip a closed,
unmerged PR unless the owner explicitly reopens the work.

Vilicus merges eligible PRs automatically. Use the repository's merge script from
the trusted `origin/main` revision. In the example, replace `N` and `P` with the
issue and PR numbers. Run the commands in PowerShell from the issue worktree.

```powershell
git fetch origin main
if ($LASTEXITCODE) { throw 'Could not fetch main' }
New-Item -ItemType Directory -Force target | Out-Null
git show origin/main:scripts/merge-issue-pr.ps1 > target/merge-issue-pr.ps1
if ($LASTEXITCODE) { throw 'Could not load the merge script from main' }
& ./target/merge-issue-pr.ps1 -Issue N -PullRequest P -Merge
```

The script checks issue ownership, hold and assignment, the PR branch and linked
issue, review status, and the Format, Dependencies (cargo-deny), Build and test (windows)
and Build and test (linux) jobs in the GitHub Actions CI run
for this PR head. It passes the verified commit SHA to GitHub's merge command.
Omit `-Merge` to check eligibility. If `main` advanced, update the issue branch
and test again. Wait for pending CI, repair failures in the same worktree, and
respect branch protection and review requests. Confirm the PR merged and the
linked issue closed. If blocked on a decision, explain the blocker once on the
issue and set `ai:hold`. Removing the label resumes the issue.
