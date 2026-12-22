# Controller scheduler

Right-click a controller row and choose **Scheduler…**, or open its settings and select
**Scheduler**. Click **Add schedule**, set the interval in minutes, choose the destination,
enter a prompt, and **Save**. Turn on the controller for schedules to run. The background
helper keeps time while the desktop window is closed.

A project schedule defaults to **New session (project settings)**. The helper sends the saved
prompt directly to a fresh worker using the project controller's provider.
Existing **This controller** project schedules work this way after the hosting helper updates.
Choose an existing worker to reuse its session, or **New session each run** to specify a task
name and provider.

When a schedule starts a new Codex worker, Vilicus skips the startup update check so
an update prompt can't block the task. This applies even when **Skip permissions** is off.
Your usual Codex update settings still apply to sessions you start yourself.

Both new-session destinations show **Skip permissions**, ticked for new schedules. It starts
Claude with `--dangerously-skip-permissions`; for Codex it bypasses approvals and sandboxing.
Untick it to use the provider's configured permissions. A schedule saved before this option
existed keeps its previous behaviour until you change it: **New session each run** skips
permissions, and the project default follows the controller's own permission setting.
Each start counts toward the controller's daily allowance of three per task and ten per project.
Fresh workers close after completing their queued work. A worker selected as a schedule's
destination stays open for the next run. Completed turns are available through `read_session`.
The root scheduler sends prompts to the root controller, which can coordinate work across projects.

For example, target the same worker every 30 minutes with “Check PRs requesting my review.
Review revisions you haven’t seen and report your findings.” A separate schedule can send
“Summarize new production errors since your last check and link to the relevant logs.”

The first run is due one interval after saving a new or edited schedule. A busy destination
waits until idle. Missed intervals coalesce into one run when the helper resumes. The scheduler
shows the next due time and the last dispatch result. Clear **Enabled** to pause one schedule,
or use **Remove schedule**, then **Save**.

To run at set times instead of an interval, choose **Cron** next to **Every** and enter a cron
expression: minute, hour, day of month, month and day of week, in the local time of the machine
the controller runs on. `0 9 * * 1-5` runs at 09:00 on weekdays, `*/30 8-18 * * *` every half
hour from 08:00 to 18:30, and `0 8 1 * *` at 08:00 on the first of each month. Fields take
ranges, lists, steps (`*/15`), `JAN`–`DEC` and `SUN`–`SAT` (7 is Sunday too). The shorthands
`@hourly`, `@daily`, `@weekly`, `@monthly`, `@yearly` and `@weekdays` (midnight, Monday to
Friday) also work. When both day of month and day of week are restricted, a day matching either
runs. A missed time runs once when the helper resumes, like a missed interval. Cron schedules
need an updated helper; the app and MCP refuse them for older ones.

When the clocks change, a schedule that names its hours goes by the local time: a time skipped in
spring runs once, right after the change, and one that comes twice in autumn runs the first time
only. A schedule for every hour, such as `*/15 * * * *`, keeps its pace through both changes.

Select a saved schedule and click **Run now** to request a single pass, even with **Enabled**
cleared. The controller must be on and controllers must be resumed. A busy destination holds
the request until it is ready. Repeated requests while pending coalesce. An early manual run
keeps the existing periodic deadline. If the schedule is already due, one pass covers both.

Project and root controller agents and project workers can use `list_schedules`,
`create_schedule`, `update_schedule`, `delete_schedule` and `run_schedule` through Vilicus MCP.
Project controllers manage their own project. The root manages its own schedules by default and
can pass `project` to manage a project controller on its host. A worker manages the root
controller's schedules on its machine by default, and its own project controller's when it
passes its project's name as `project`. For example, call `create_schedule` with
`{"minutes":30,"prompt":"Review new production errors"}`, or with
`{"cron":"0 9 * * 1-5","prompt":"Summarize overnight alerts"}` to run at 09:00 on weekdays,
then call `run_schedule` with the returned `id`. Use `update_schedule` with the ID and just the
fields you want to change; an empty `cron` goes back to the interval.

Schedules a controller creates skip permission prompts unless it passes `skip_permissions`
`false`. A worker's never do, like the child sessions it starts: the schedules it creates have
normal permissions. It can run, pause, retime and delete a schedule of yours that skips
permissions, but changes its prompt or destination only if the same call turns skipping off.

## Project automations

Right-click a saved project controller and choose **Automations…**. Update the desktop app
and the controller host together. Use a worker started with the updated Vilicus MCP tools.
The helper checks sources at intervals, even when the window is closed. Each check is an
agent turn and can incur usage charges. There is no inbound webhook listener.

### Start with one source

1. Choose **Work on tickets**, **Review PRs**, **Investigate alerts** or **Custom source**.
   The animated preview runs locally. Clear **Motion** for a static diagram.
2. Under **Watch**, choose a dedicated Claude or Codex watcher or a live project worker
   that already has the tools you need. Specify the account, scope, query and how to identify
   each change. A dedicated watcher is reused between scans and replaced if it ends.
   If a worker you explicitly selected ends, choose another in **Edit rule**.
3. Under **Match**, set an event type and optionally one attribute and value. Both checks
   are exact and case sensitive. Under **Respond**, remove all stages to get feed
   notifications only, or configure up to four stages. Each has a provider, instructions
   and an independent approval checkbox. The presets require approval at every stage.
4. Save the rule and turn on the project controller. The first check is due after one
   interval. **Scan now** brings the check forward and resets the interval when it starts.
   A busy watcher waits until idle.
5. Select a work item to inspect the event, approvals and stage reports. **Follow live**
   returns to the current work. Use **Open watcher** or the active worker to investigate
   a blocked tool call. Use **Dismiss** to drop waiting work or **Retry stage** after
   checking for partial changes. A retry starts a fresh worker.

| Source available to the watcher | Stable external ID | Revision | Example response |
| --- | --- | --- | --- |
| Linear or Jira issues entering Ready | Workspace and ticket key | Change ID | Plan, approve a build, then review the commit |
| GitHub pull requests with new pushes | Owner, repo and PR number | Head SHA | Review the exact commit privately |
| Datadog production alerts | Service and monitor ID | Incident ID | Investigate traces and report evidence |
| Another tool or internal queue | Queue and record key | Record version | Notify the project feed |

Vilicus supplies the assignment. Configure the external tools and credentials in the
corresponding agent environment. A stage runs in a fresh session and receives the event
and the previous successful report. It needs its own access to the relevant tools.
Approval controls when the stage starts. The watcher runs without a stage approval.
Use read-only credentials for discovery and restrict each worker's access. Vilicus
requests normal provider permissions for new automation workers. Reused workers keep
their existing permissions. A read-only prompt alone cannot enforce access limits.
Keep secrets out of instructions, events, checkpoints and reports. The board is stored
in the host's `controllers.toml` and shared with connected clients.

### How work advances

The watcher calls `complete_scan` with the scan ID from its assignment. For example,
a successful call for one ticket might look like this.

```json
{
  "scan": "c1aa768a-e58f-4f70-a8c0-38b0b47c9a70",
  "checkpoint": "change-917",
  "events": [{
    "kind": "ticket.ready",
    "external_id": "acme/API-42",
    "revision": "917",
    "title": "Retry checkout after a failed payment",
    "attributes": {"team": "api"}
  }]
}
```

Submit up to 16 events per scan, oldest first, with single-line fields and at most
2 KiB per event. Submit an empty list for no changes. The checkpoint is a string
of up to 512 bytes, empty for a full scan. Advance only through records included in
this page. Vilicus saves the checkpoint and accepted work together. Use `scan` and
`error` on failure. A failed or timed-out scan (15 minutes) keeps the last checkpoint.

The host deduplicates by source, event type, external ID and revision. It remembers the
last 1,024 accepted keys plus visible work. Submission order determines which revision
is newer. New revisions supersede waiting work. Running stages can finish, and their
remaining stages are skipped. The board holds up to eight sources and 64 items per
project, evicting finished items first. If all slots are busy, free a slot and rescan.

One automation stage runs at a time per project. The worker calls `finish_step` once
with `success` and a `summary` of up to 1,500 bytes. The next stage waits for that
session to end. A failed report or missing report requires intervention. New sessions
use the usual daily controller start allowance. Inspect existing work before retrying,
especially after an interruption. Vilicus cannot undo external changes made by a worker.

**Disable** stops new scans and stage launches for that source. It invalidates an
outstanding scan and leaves running agents alone. Finish or dismiss outstanding work
before editing the rule. Edits preserve the checkpoint and history. Disable and remove
the source to clear them. Configuration and history stay on the controller host.
