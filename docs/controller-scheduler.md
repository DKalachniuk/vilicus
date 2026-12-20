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
