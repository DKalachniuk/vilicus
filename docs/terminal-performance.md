# Terminal performance baseline

## Output during heavy builds

A session host can have up to 64 terminal output chunks in transit to its helper.
When the pipe falls behind, the console reader waits for space before locking the
screen. A command that prints continuously can slow down while the helper catches
up. The host still accepts keyboard, resize and snapshot requests.

If a frame stalls for 30 seconds, the host closes the pipe and reconnects. The
session keeps running. Viewers resynchronize from a fresh screen snapshot, subject
to the usual scrollback limit. Existing sessions keep their original host until
they finish, even after the helper updates.

## Diagnostics from a running window

Click the **Performance** bar chart in the sidebar or folded rail on the PC whose
window felt slow. The panel shows the current interval, totals for the last 24 hours,
the five intervals with the longest UI passes, and the interval with the longest delay
between a client notification and the next UI pass. Times are UTC. The panel refreshes
once a minute. **Refresh** includes the current partial interval immediately.

Each running desktop window records one sample per minute and saves its final partial
interval on normal shutdown. Hourly JSON files live in `%LOCALAPPDATA%\vilicus\metrics`
on that PC. A background thread samples and writes them. It expires samples older than
24 hours on startup and once a minute while the window runs. When Vilicus is closed,
cleanup resumes at the next launch.

The samples contain UI pass counts and durations, passes over 50 ms, sampled machine-lock
waits, terminal pane, output-parser and snapshot-replay timings, counts of output chunks, input batches,
bytes and copied selections, desktop working set, available machine RAM and machine CPU
utilization. The UI pass timing covers the desktop drawing code. GPU presentation, physical
key-to-echo latency and remote machine resource usage are outside that measurement. A client
wake can wait while the window is hidden. Input counts are taken when queued to the client,
and output counters from connected machines are collected during UI passes.

Each focused, unminimized UI pass lasting at least 50 ms has an individual record
in the hourly file. **Copy for AI** includes the five slowest such passes across
the reporting period. Each has an end timestamp, PID and build. For a terminal pane,
it gives wall times for input and setup (including selection of the viewport),
visible-row scanning and comparison, row layout and painting, and hover-link handling.
The pane total also includes overlays and cursor drawing. A receiver marked as waiting
had encountered a busy machine lock on output or snapshot delivery and was waiting when
the pane finished. On Windows the record also gives scheduled UI-thread CPU time for
the whole pass. A large wall-time gap with little CPU points to waiting or descheduling.

The changed-row count compares visible text and styles with the last drawing of the pane.
The first drawing, session changes and changes to the drawn region count every visible
row. An unchanged screen and viewport reuse the previous drawing runs and link lookup
while the pointer stays on the same cell. Overlays still update on every draw. Only
counts and timings are saved.

For a memory comparison, record a minute at rest, switch between the same sessions
for several minutes, then leave the window idle for several more samples. Use the same
PID, recorder start time and build throughout. Each interval records session attaches,
input and output activity, and, on Windows, private committed memory and working set.
Compare the values before switching and after the idle period. Older files contribute
to the historical totals and have no process identity or individual frame records.

**Copy for AI** copies the displayed report for Codex or another agent. With a running
managed Claude or Codex session selected on a helper that supports performance reports, **Send to**
names the session and machine. The helper receives structured metrics, builds the analysis
prompt and queues it for the agent. Older helpers can use the copy option. Collection stays
local until you share it. The report
includes the desktop machine name, platform, build and numeric diagnostics. Terminal
contents, typed or selected text, and clipboard contents are excluded. The 24-hour retention
applies to the metrics files. A report you send becomes a message in that agent's session.

## Machine action logs

Each machine records desktop actions, web requests and terminal input dispatch, browser
controls, MCP tool calls and helper requests. Records contain the start time in UTC Unix
milliseconds, elapsed microseconds, source, operation, outcome and process ID. The desktop
also records the frame time of widget interactions. A dispatched request can finish later.
For session starts, discovery and workspace restoration, look for the helper's `.complete`
record. For a session, compare `spawn.complete` with `spawn.direnv` (project environment
setup, when enabled) and `spawn.host` (launching the host and creating the terminal).
The total includes any queue wait. A timeout during environment setup has no host
record. The shell profile and agent can take more time after the terminal exists.
MCP tool duration includes waiting for the helper. Web API outcomes are HTTP status
codes. Browser durations are measured on the phone and timestamped by the gateway.

The root controller can call `read_machine_logs` with a connected machine's name. Omit
`machine` for the controller's own machine. For example, this query returns up to 50 helper
actions that took at least 250 ms, in write order.

```json
{"machine":"Office","source":"helper","min_duration_ms":250,"limit":50}
```

Use `since` to filter by start time in UTC Unix milliseconds. The default limit is 100 and
the maximum is 500. Query the originating machine for desktop or MCP actions, the gateway
for web actions, and the session's machine for helper operations. Project controllers can
ask the root controller to investigate machine-wide activity. Older helpers need an update
before they can answer. For a particular session's hook or controller history, use
`read_diagnostics`.

The active file is `actions/actions.jsonl` beside `helper.log`, under
`%LOCALAPPDATA%\vilicus` on Windows or `${XDG_STATE_HOME:-$HOME/.local/state}/vilicus`
on Linux. At 2 MiB, the logger rotates it to `actions.jsonl.1` and replaces the previous
generation. The tool searches both files. Writes use a bounded background queue. A nonzero
`dropped` count reports events that process could not record. Actions use operation names
and outcomes only. Prompts, keystrokes, clipboard contents, URLs with parameters and
credentials are excluded.

## Repeatable benchmarks

Run `.\scripts\bench-terminal.ps1` from the checkout on Windows. The script builds the
locked release targets, runs each workload in a test process, and appends the results after
all workloads pass. Use the same power mode and worker count for comparisons. The CSV keeps
the UTC start time, Git revision, dirty flag, rustc version, machine, target and sample count.
Each timing case gets five warmups. The p95 is the nearest-rank 95th percentile.

## Measurements

| Case | What one sample measures |
| --- | --- |
| `parse_tui_redraw` | Parse a 120 × 36 alternate-screen redraw with ANSI styles, Unicode borders and mouse reporting. |
| `redraw_and_type` | Parse the redraw, run the desktop terminal pane in headless egui, and verify that it emitted the typed byte. |
| `wide_terminal_pane` | Draw a 400-column session filled with box-drawing characters in a 1,000-point-wide window and verify that the pane emits the typed byte. |
| `redraw_and_shift_drag` | Process three redraws and three pane frames for press, move and release. Verify that Shift-drag copied the expected text and sent no mouse bytes to the application. |
| `snapshot_full_history` | Freeze and serialize a live 120 × 36 screen with 5,000 styled history lines. This is the host-side work when a viewer attaches or resynchronizes. |
| `snapshot_peak_working_set` | Read Windows' peak resident memory for the benchmark process after the snapshot samples, before egui starts. This includes the live screen, temporary allocations and runtime. |
| `pty_key_idle` and `pty_key_during_output` | Send a key through the real loopback client and helper into a disposable PowerShell ConPTY session. Stop when the client screen shows the child's acknowledgement of that specific key. In the busy case, the child also rewrites 24 rows of 95 characters each poll. Both cases include the child's 1 ms requested sleep and Windows scheduling. |
| `pty_key_*_enqueue_to_ack`, `*_ack_to_draw`, `*_enqueue_to_draw` | Three timings from the same key. Observe its acknowledgement in the client screen, immediately run a headless desktop frame, and verify the corresponding text in that frame's draw commands. Total latency is measured per key before calculating percentiles. |

The pane cases use egui's bundled fonts and end when the pane produces its output. GPU
presentation and OS clipboard delivery are outside the timing. The ConPTY cases exercise
the client, WebSocket, in-process test host and real child shell. The frame benchmark
drives egui directly. OS event-loop scheduling, physical display refresh, remote network
latency and the Claude or Codex process are outside the fixture. Each CPU worker occupies one runnable
thread during a test. Zero is the default.

## Initial comparison

Windows x64, Ryzen AI Max+ 395 (32 logical processors), rustc 1.100.1, 2026-12-01.
The first two columns are runs on the same working tree, before and after
the renderer and snapshot changes. Values are medians in milliseconds except for peak memory.

| Workload | Before, 0 workers | After, 0 workers | After, 8 workers |
| --- | ---: | ---: | ---: |
| Parse redraw | 0.028 | 0.028 | 0.029 |
| Redraw and type | 0.174 | 0.110 | 0.116 |
| Redraw and Shift-drag | 0.533 | 0.338 | 0.349 |
| Full-history snapshot | 15.069 | 10.805 | 11.614 |
| Snapshot process peak | 45.77 MiB | 39.20 MiB | 39.32 MiB |
| ConPTY key acknowledgement, idle | 15.688 | 15.946 | 15.806 |
| ConPTY key acknowledgement, during output | 31.384 | 31.049 | 31.500 |

The pane used to request text layout for every cell of a repeated box border while holding
the machine lock. It now reuses each border glyph's layout for that frame. The snapshot
formatter now walks the frozen screen it owns, which removes a second copy of the grid
and its history.

Across two runs with eight CPU workers, p95 ranged from 0.142 to 0.201 ms for typing,
0.366 to 0.611 ms for the three-frame selection, and 32.27 to 32.48 ms for a ConPTY key
acknowledgement during output. Repeat a loaded run before treating a change as a regression.
Both runs delivered every tested key and selection. The intermittent freeze in a live agent
session remains unreproduced.
