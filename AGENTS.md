# Notes for coding agents

- Read [CLAUDE.md](CLAUDE.md) first: the crate map, the toolchain, the gotchas and the frozen
  cross-version contracts.
- Before every commit run `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings` and
  `cargo test --workspace` (on Windows from PowerShell, after `. .\scripts\dev-env.ps1`). See
  [CONTRIBUTING.md](CONTRIBUTING.md) for the rest.
- Keep one change per branch and pull request, and never touch the real user profile in tests
  (scratch names, temp folders; see CLAUDE.md).

## Maintainer's issue queue

When you work for the repository owner on issues in `drussilla/vilicus`: track each independent
task in a GitHub issue, use one `vilicus/issue-N` branch in its own worktree, created or resumed
**before the first edit**, and keep the primary checkout free for the user. Vilicus owns the
issue through merge. Follow [maintainer automation](docs/maintainers.md#github-issue-workflow)
for pickup, claiming, checkout, retries and the merge script.
