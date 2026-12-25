# Agent sessions, the feed and controllers

On your first desktop launch, Vilicus checks this computer for Claude Code and Codex CLI.
Choose **Start with Claude Code** or **Start with Codex** to save that choice for the root
controller and open its terminal. Complete any sign-in, folder trust or hook review there.
Once the agent is ready, it explains how to work from the sidebar or by asking the root
controller, then asks whether you want to create your first project.

If neither CLI is available, install one and choose **Check again**. **Continue to Vilicus**
skips the welcome. You can set up the root controller later from the sidebar.

## Codex quick start

1. Install Codex CLI and sign in on the Windows machine that will run the session. Vilicus checks the project's PATH first, then the standard per-user install at `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin\codex.exe`. The Windows hook integration was checked with CLI 0.172.0. [Codex CLI setup](https://developers.openai.com/codex/cli/)
2. Open a Vilicus project, choose its **+** (new task), select the machine, then **Codex**. For your first launch, enter a task name and leave **First prompt** empty. Choose **Start**. Use **+ Session** to add another Codex terminal to an existing task.
3. In that terminal, open `/hooks`, review the Vilicus session hooks and trust them. Codex may also ask you to trust the project folder. Vilicus supplies its hooks for this launch and uses your normal Codex configuration. [Codex hook review](https://developers.openai.com/codex/hooks)
4. Submit a prompt. The session shows working, then idle when the turn finishes. When Codex asks for approval, the feed links to its terminal. For later launches you can fill in **First prompt**, add **Arguments** such as `--model <name>`, or let a project controller queue the next prompt.

First-run onboarding enables **Skip permissions** for the Codex root controller. You can turn it off in the root controller settings. New Codex task sessions start with this option on, like Claude's: it passes `--dangerously-bypass-approvals-and-sandbox`, disabling command approvals and filesystem sandboxing. Untick it in the new-task (**+**) form to use Codex's configured approvals and sandbox. Codex still requires review of new or changed hooks.

If **Codex** is missing from the form, update the helper on the selected machine. If launch reports a missing executable, check the project's PATH on that machine. If a session stays at startup or fails to confirm a queued prompt, open its terminal, finish any sign-in or trust prompt, and check `/hooks`. After fixing hook trust, start a fresh session if the startup hook was skipped.

## Claude sessions

Needs `claude` (Claude Code) on the machine's PATH and a helper with the `controllers` feature
(a machine without it shows the old new-task form, command only).

Choose **Claude** in the project's new-task (**+**) form. A Claude task has **Skip permissions**
(ticked: `--dangerously-skip-permissions`), an optional **First prompt** and **Arguments**.
Vilicus starts `claude` with its own hooks file (`--settings`), so Claude Code reports to the
helper when it is ready, when you or Vilicus send a prompt, when it finishes, when it needs you
and when it ends. Your own Claude settings are not touched.

The sidebar shows a **green dot** for done, a **violet dot** for working and an **amber ⚠**
for waiting for you or stuck. A grey dot means starting or state not known. A grey ring means
the shell exited. Hover for the exact state. Claude and Codex sessions use their hooks while
the agent is active. Plain shells show working when a direct child program runs for at least
a second. Commands that run inside PowerShell or outside the shell's Windows job show as done.
Microsoft Store PowerShell can launch native programs outside that job. Plain sessions started by an
older host show grey until restarted. Controller rows use the lifecycle marks
`○` starting, `·` idle, `◐` working, `⚠` waiting or stuck, and `–` ended.

When you answer a question in the Claude terminal, the warning changes back to working
and the **Needs you** entry closes once Claude finishes the current group of tool calls.
This requires a Claude Code version that sends the `PostToolBatch` hook.

Messages you queue for an idle session (and what controllers send) are typed into it one at a
time, once it is idle; the header shows `<n> queued ▾`, with **Drop** per message. A Claude
session that is still at its first screen after 60 seconds is **stuck at start**: usually Claude
Code's folder-trust question, which `--dangerously-skip-permissions` does not skip. Open the
session and answer it.

After you type in a Claude terminal, Vilicus waits 60 seconds before pasting a queued message.
An orderly helper restart keeps the remaining delay. Text left in the composer after the
delay can be submitted together with the queued message. If you type between the paste and
Enter, Vilicus leaves submission to you.

If a queued Claude prompt times out, open the worker terminal and review the draft. You can
edit or replace it before submitting. Vilicus holds subsequent pastes until Claude reports
a submit. An exact match credits the original sender even after a helper restart. A changed
or combined prompt appears with an unknown sender.

## The feed

**Feed** (top of the sidebar, with a count) lists what happened across all machines: **NEEDS
YOU** (a session or controller waiting for you, or stuck), **SUMMARIES** (the daily summaries,
with **Copy**), **TODAY** and **EARLIER** (kept 30 days). Reply to a needs-you in the entry's
field with **Send**. Your reply takes the next available turn in the posting session, ahead
of queued automated messages. Vilicus's
own needs-you (a session stuck at start or waiting on a question) has no reply field: open the
session from the entry's label and answer there; the entry closes once the session moves on.
**Dismiss** closes an entry. Every machine keeps its own entries and shares the open ones, so
every window shows the same feed.

**Waiting for you** is the number of open needs-you entries. It shows in the window title
(`Vilicus — 2 waiting for you`), as a red badge on the taskbar icon and the tray icon, and in the
tray tooltip. A new entry also gives one tray notification (once per machine; click it to open
the feed), and flashes the taskbar button when another window is in front.

## Controllers

A **controller** is an agent session that Vilicus starts to supervise workers. Choose **Claude** or **Codex** in the project or root controller settings on a machine with Codex controller support. Existing settings default to Claude. Each Codex controller has its own **Skip permissions** checkbox, off by default. Changing the provider or permission mode restarts that controller.

A project controller's `start_session` tool defaults to skipping permission prompts for Claude and bypassing approvals and sandboxing for Codex. Pass `skip_permissions: false` to use the provider's configured permissions for that worker.

- **Project controller** (the `Controller` row at the top of a project): watches that project's
  tasks, is told when one finishes, can start tasks and sessions in the project, and tells you
  through the feed. Set it up in the project's form (**Controller** section): **On**, the
  **Machine** it runs on, **Instructions** for it, the **Summary time** and **Summary now**.
- **Root controller** (`Root controller` under **Feed**): sees every project and works through
  the project controllers. **Set up…** chooses its machine.
- **Daily summary:** at the project's summary time (weekdays) the controller is asked for a
  standup summary; it appears under **SUMMARIES** with **Copy**.
- A controller is restarted when it dies and gives up after 3 restarts in 10 minutes (the
  project's row says `gave up`). `Controller` and `Root controller` are reserved task names. A
  project whose controller is on can't be renamed: turn the controller off first. Its
  instructions, schedules and suggestions then go with the new name.

Workers started with an assignment by a controller, scheduler, or parent worker close automatically
after the final reply. Their turns remain available through `read_session`. A worker with queued
work, a running child, a repeat, or a schedule targeting its session stays open. A Claude worker
also stays open while background commands or agents it started are still running: Claude Code
lists them in its Stop hook, and the worker closes after the follow-up turn for the last one.

Use the project’s **Instructions** field for project context, tasks, and timing. For example:

> Every 30 minutes, review teammates’ PRs that request my review. Approve if there are no must-fix issues. Otherwise post review comments explaining what needs to change. Skip revisions I’ve already reviewed.

Another project could use “Every hour, check my open PRs, resolve merge conflicts, and address outstanding review comments. Run the affected tests before pushing fixes.”

An enabled project controller reads its saved instructions and starts work as soon as its agent is ready. Editing those instructions starts a fresh controller with the updated assignment. For recurring work it can start a named worker on its own machine and use `set_task_repeat` to send the same instruction at the requested interval. The default is 30 minutes when you ask for periodic work without specifying a cadence. Each pass waits for an idle worker. Missed intervals produce one pass when work resumes. The controller's next session takes over the repeats, also after a restart. Turning the controller off stops them; turned on again, it takes them up where they were, and can change or end them.

**Pause controllers** (feed header, or the tray's menu) interrupts every controller that is
working and holds what would be typed into them until **Resume controllers**. The feed shows
`Controllers are paused` meanwhile. Pause is shared: it applies on every machine of the network.

### Suggest automations

Right-click a running project controller and choose **Suggest automations**, or ask it “What should we automate next?” The menu queues an analysis and the controller reports its findings in the project feed. Controllers also look for opportunities during their initial project analysis and daily standup. A controller with empty standing instructions can begin from the menu or its next standup.

The controller looks for independent requests with the same intent, such as asking for a PR review three times in a month. It reads up to the latest 100 direct requests across reachable project helpers from the past 30 days, including its own and closed managed sessions. Each request includes a timestamp, session and prompt excerpt. Feed replies and automated assignments are excluded. The controller checks scripts, CI workflows, active worker repeats, and saved schedules, including disabled schedules, before proposing a change.

Tell the project controller to set up, adjust or dismiss a suggestion. The hosting helper saves the pattern, concise supporting evidence, and decision in its controller settings across restarts. The controller checks records on connected hosts when it moves. Suggestions alone do not enable a schedule.

### Schedule a prompt

Right-click a controller row and choose **Scheduler…**, or open its settings and select
**Scheduler**. Click **Add schedule**, set the interval in minutes, choose the destination,
enter a prompt, and **Save**. Turn on the controller for schedules to run. The background
helper keeps time while the desktop window is closed.

A project schedule defaults to **New session (project settings)**. The helper sends the saved
prompt directly to a fresh worker using the project controller's provider.
Existing **This controller** project schedules work this way after the hosting helper updates.
Choose an existing worker to reuse its session, or **New session each run** to specify a task
name and provider. Both new-session destinations show **Skip permissions**, ticked for new
schedules: it skips Claude permission prompts and bypasses Codex approvals and sandboxing.
Schedules saved before this option existed keep their previous behaviour until changed.
Each start counts toward the controller's daily allowance of three per task and ten per project.
The root scheduler sends prompts to the root controller, which can coordinate work across projects.

For example, target the same worker every 30 minutes with “Check PRs requesting my review.
Review revisions you haven’t seen and report your findings.” A separate schedule can send
“Summarize new production errors since your last check and link to the relevant logs.”

The first run is due one interval after saving a new or edited schedule. A busy destination
waits until idle. Missed intervals coalesce into one run when the helper resumes. The scheduler
shows the next due time and the last dispatch result. Clear **Enabled** to pause one schedule,
or use **Remove schedule**, then **Save**. To run at set times instead, choose **Cron** and enter
an expression in the controller machine's local time, such as `0 9 * * 1-5` for 09:00 on
weekdays; see the [controller scheduler](controller-scheduler.md) for the syntax.

Controller settings live on the machine each controller runs on (`%APPDATA%\vilicus\controllers.toml`);
the feed is `%LOCALAPPDATA%\vilicus\feed.json` and Claude's records, spool and start files are in
`%LOCALAPPDATA%\vilicus\claude\`. Codex records live in its `codex-sessions` subdirectory.
Vilicus automatically connects its stdio MCP server when it starts Claude or Codex project
workers and controllers. Enter shared background in **Edit project → Project description**.
Keep recurring assignments in the controller's instructions field.

| Session | What it can do through Vilicus MCP |
| --- | --- |
| Root controller | Read project descriptions with `list_projects` and coordinate across projects with `tell_controller`. |
| Project controller | Read its project with `get_project`, start and prompt workers, schedule repeats, and report to the root. |
| Project worker | Read its project with `get_project`, start local child workers, list or read its direct children, send them follow-up prompts, message its project controller, and manage the root controller's and its own project controller's schedules (`list_schedules`, `create_schedule`, `update_schedule`, `delete_schedule`, `run_schedule`). |

For example, ask a worker to "Read the project description, start a child to review the failing
tests, then read its findings." Each child gets its own worker identity. Child starts use the
existing project start allowance and the provider's normal permission settings. So do the sessions
started by [schedules a worker creates or rewrites](controller-scheduler.md). The hierarchy
governs Vilicus MCP calls. Shell commands still run with the session's configured OS permissions.

A worker assigned to a [project automation](controller-scheduler.md#project-automations)
can submit its watcher result with `complete_scan` or its stage report with `finish_step`.
The controller host checks the worker identity and current assignment.

## Diagnose a stale status or missing controller update

Ask your project controller, “Use `read_diagnostics` to find why this worker's last turn did not
reach its controller. Compare the worker and controller timelines, and include the helper build
and frame ID in your findings.” A worker can inspect itself and its direct children. A project
controller can inspect its project, and the root can inspect any project. For a closed session
on another computer, supply its session ID and machine name.

The tool returns the last 100 diagnostic events in recording order, with Unix millisecond
timestamps. On the worker, look for a spooled or filtered hook, a state change, and the
published status. On the controller, find `worker_report_observed` with the worker's ID in
`related_session`, then look for `report_queued` and `vilicus_message_acknowledged`. The observed status is the session snapshot
this MCP client received from the helper. Compare it with the displayed icon.

For a Claude worker, `list_sessions` and `read_diagnostics` expose the current delivery phase
and message ID. Follow that ID through `paste_requested`, `enter_requested`, and the submit
outcome. A timeout moves the delivery to `awaiting_manual_submit`. An idle lifecycle state
alone does not confirm delivery.

Vilicus keeps a bounded trace under the helper's Claude data directory in
`diagnostics/<session-id>.jsonl`. It records event names, states and identifiers. Prompts,
replies and tool output stay out of these files. Recording begins with the updated helper and
newly launched hooks and controllers. When the evidence points to a Vilicus bug, the project
controller can assign a worker in the Vilicus source checkout to reproduce it, fix it and run
a regression test. A controller in another project sends the evidence to the root, which can
route it to the source project's controller.
