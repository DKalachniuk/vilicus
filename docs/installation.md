# Installation and desktop setup

## Linux desktop

Build from this checkout with a current Rust toolchain, a C compiler and the system
Wayland or X11 libraries. Run the resulting native executable to open the desktop window.

```sh
cargo build --locked --release -p vilicus
./target/release/vilicus
```

The window starts the background process automatically. To start it at desktop login,
put the executable at its permanent path and run `vilicus install`.
`vilicus uninstall` removes the login entry. For a foreground helper, use `vilicus background`
and stop it with Ctrl+C. When the background process stops, its PTY sessions stay running
and reconnect when it starts again. The helper log is at
`${XDG_STATE_HOME:-$HOME/.local/state}/vilicus/helper.log`, and its settings are at
`${XDG_CONFIG_HOME:-$HOME/.config}/vilicus/helper.toml`.

For a command session, Vilicus uses `$SHELL` or `/bin/sh`. Use `vilicus install --shell /path/to/shell`
to change the command shell. Managed Claude and Codex sessions use their installed CLI
through `/bin/sh`. In a local project's **⋯** menu, **Open in terminal** opens a separate
terminal at that project's folder. Vilicus uses your desktop terminal or a supported emulator
on PATH. Set `VILICUS_TERMINAL` to an executable name or absolute path to override it.

**Find machines** uses LAN broadcasts and, on Linux, also probes known LAN neighbors
directly. It checks your helper's port and the default port (7777). For a machine across a VPN or subnet, or one listening on a different
port, use **Join by address** with that machine's IP and port, then compare the codes in both
windows. Linux builds are updated manually. The tray and automatic binary updater are Windows features.

## Install on Windows

For a local build, follow the [Windows setup instructions](../CONTRIBUTING.md#getting-the-code-building)
and run `cargo build --locked --release -p vilicus`. Start `target\release\vilicus.exe`.

### Packaging signed Windows releases

Publishers with a [signing key](signed-updates.md) can build both architectures with `.\scripts\build-release.ps1 -Publish` (see [CLAUDE.md](../CLAUDE.md) for the
toolchain). It writes `dist\arm64\` and `dist\x64\`, each with `vilicus.exe`, the Vilicus license and the Cascadia and xterm.js notices, and prints
each exe's PE machine (`0xAA64` = ARM64, `0x8664` = x64) and checks that the copied exe carries the build's stamp.
On an x64 PC it builds x64 only. Every build gets a build id (UTC time and commit); `-Publish` marks it as
published and needs a clean tree (commit first). Published builds spread by themselves, see
[Updates](#updates): every open window sends the newest published build to the machines it is connected
to. Copy the folder that matches each PC to every PC where you want to run agents or see them once;
after that the updater does it.

The desktop and web terminals bundle Cascadia Mono NF with Nerd Font icons. No font installation
is needed. The bundled files are from [Cascadia Code v2407.24](https://github.com/microsoft/cascadia-code/releases/tag/v2407.24)
and use the [SIL Open Font License](../assets/fonts/Cascadia-LICENSE.txt).

To use a different font in the desktop terminal, set `VILICUS_TERMINAL_FONT` to the full path of a
monospace `.ttf` file. For example, from PowerShell in the folder containing `vilicus.exe`:

```powershell
$env:VILICUS_TERMINAL_FONT = 'C:\Fonts\YourNerdFontMono-Regular.ttf'
.\vilicus.exe
```

## Set up a machine

`vilicus.exe` is one program that runs as two processes: the window, and a windowless
background part with a tray icon that starts the agents and keeps them running. The background
part must run in your desktop session, not as a service. Sessions keep running when the window
closes, and also after Quit (each in its own host process).

1. **Copy `vilicus.exe`** to the machine, for example to `%LOCALAPPDATA%\Programs\vilicus\`, and run
   it from the place it should stay: the logon entry points at that path. Use a folder you can write
   to: an update is written next to the exe, and `C:\Program Files` refuses it (the window shows
   "update to … refused: can't write next to …"). Only one window
   opens per computer; running it again brings that window forward.
2. **The first run** adds the logon entry (the value `Vilicus` in
   `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, no administrator rights needed) and
   starts the background part. A tray icon appears; closing the window leaves it running.
   The welcome window offers the AI CLIs it finds on this computer. Choose one to start
   your root controller and get help creating your first project.
   Remove the logon entry with the tray's **Start at logon** (or `vilicus uninstall`); it is not
   added again later: Vilicus remembers that the choice was made (the value `LogonChoice` in
   `HKCU\Software\Vilicus`). Sessions keep running after Quit, so to remove Vilicus use
   **End all sessions…** first (the hosts lock the exe until then).
3. **Firewall.** The first time the background part listens, Windows asks whether to allow it
   through the firewall. Allow it on the private network (and the network your VPN uses):
   machines find each other with UDP and talk over TCP, both on the listen port (7777 by
   default). Keep that port closed to public networks.
4. **Bind to the VPN address.** By default it listens on `0.0.0.0:7777`, i.e. on every network
   interface. Better to listen on the machine's VPN address only:
   `vilicus install --listen 100.64.0.5:7777`. That keeps the address in
   `%APPDATA%\vilicus\helper.toml` (`listen = "100.64.0.5:7777"`), where the background part
   reads it however it is started: at logon, by the window or by `install`. The other members
   then know this machine at that address only, and discovery answers only there. Every client still
   needs the network key (or a token, from this computer and for machines outside the network). If that address doesn't exist yet when it starts (the VPN connects after
   logon), or the port is taken, it doesn't exit: it tries again every 5 seconds (the log says
   `cannot listen on … yet`, at most every 5 minutes). `--shell <path>` chooses the shell
   sessions run in (default: PowerShell 7, else Windows PowerShell), kept as `shell` in
   `helper.toml`. To change them later, run `install` again or edit `helper.toml`; a background
   part that is already running keeps its old options until you quit it from the tray and open
   Vilicus again. `--listen`/`--shell` given to `vilicus.exe background` itself win over
   `helper.toml`.
5. **Add it to your network** (every machine after the first): see
   [Your machines](network.md#your-machines-the-network). Nothing needs copying and no token goes into a
   file. A machine that is not on the network can still be added by hand with its token, see
   [Machines outside the network](network.md#machines-outside-the-network).

`vilicus install` and `vilicus uninstall` do the same as the tray's **Start at logon** for
scripted setups (`install` also writes `--listen`/`--shell` into `helper.toml` and starts the
background part now). Don't pipe `install` (`| Out-Host`, `| more`, …): the background part it
starts inherits the pipe, so PowerShell would wait until that part exits.

### The tray menu

- **Open Vilicus**: opens the window, or brings it forward.
- **Copy token**: puts this machine's token on the clipboard.
- **Start at logon**: adds or removes the logon entry.
- **End all sessions…**: ends every session on this computer, running or exited; it asks first when some run
  (grayed out when there are no sessions).
- **Reset network…**: leaves the network, see [Rename and Reset](network.md#rename-and-reset). It asks
  first (grayed out while this computer is alone: no other members).
- **Quit Vilicus**: closes the window and stops the background part. Sessions keep running, each
  in its own `vilicus.exe session-host` process; open Vilicus again and they are back, with their
  screens (up to 5 s after start-up). Closing the window does not stop anything either.

The tooltip shows how many sessions run. When another machine asks to join, a notification
names it and shows its code; the request, with the same code, is also in the window.

### Updating `vilicus.exe`

Quit Vilicus from the tray (sessions keep running), replace `vilicus.exe` at the same path (the
logon entry points at it) and open it again: the new background part takes the running sessions
over. The running session hosts lock the old file, so `scripts\build-release.ps1` renames a
locked `dist\<arch>\vilicus.exe` aside (`vilicus-old-<time>.exe`) and deletes old copies once
they are free. A copy by hand needs **End all sessions…** first, or the same rename. The first
switch to this version still ends the sessions: they live inside the old background part.

### Updating from `vilicus-helper.exe`

1. Quit the old helper: end `vilicus-helper.exe` in Task Manager. This stops the agents it runs.
2. Copy `vilicus.exe` and open it once. It moves the old logon entry to `vilicus.exe background`
   and its `--listen` and `--shell` options into `helper.toml` (options already set there
   stay).
3. Only then delete `vilicus-helper.exe`: until the new window has run once, the old logon
   entry still points at it.

Copying the new `vilicus.exe` over `vilicus-helper.exe` (keeping that file name) also works:
the old logon entry's `run` is accepted, and the background part moves the entry and its
options itself when it starts. While the old helper still runs, the window says so at the top
of the sidebar.

The log is `%LOCALAPPDATA%\vilicus\helper.log`; at 5 MiB it moves to `helper.log.1` (one old
file is kept). The token is never written to it. `vilicus.exe background` in a terminal shows
the same lines there, but only while no background part runs (quit it from the tray first;
otherwise it exits with an error). Ctrl+C stops it and keeps its sessions (use **End all sessions…** to end them);
its tray icon stays until you hover over it. `--token <t>` or the `VILICUS_TOKEN` environment variable override
the token file; an empty token is refused.
Sessions don't inherit `VILICUS_TOKEN`, nor the markers of a Claude Code session the background
part was started from (`CLAUDECODE`, `CLAUDE_PID`, the session id, child-session and messaging
variables). Claude Code settings you set yourself, like `CLAUDE_CODE_USE_BEDROCK`, are passed
through.

## Set up the app

The window connects to this computer's background part (at the configured `listen` IP when it
is a specific one, such as a VPN address, otherwise `127.0.0.1:<port>`), then to the members of
the network (see [Your machines](network.md#your-machines-the-network)), then to the machines in
`%APPDATA%\vilicus\machines.toml` that are not members. A change of membership rebuilds the
list, as **Reload** does.

`machines.toml` holds only machines outside the network, one `[[machine]]` block each, with the
address the background part listens on and the token that `vilicus token | Out-Host` printed
there (it creates the token on the first call; it is also in the tray's **Copy token** and in
`%APPDATA%\vilicus\helper.toml`; anyone who has it can run commands on that machine):

```toml
[[machine]]
name = "Build box"
address = "100.64.0.5:7777"
token = "…"
```

Names must be unique: the app remembers the selected session and each machine's New session
form (command and folder) by machine name. It also remembers the window size and position,
whether the sidebar is folded to the rail, which projects are folded and the last command used
per project.
These are stored by eframe in `%APPDATA%\vilicus\data\app.ron`. After editing `machines.toml`,
click the **Reload** circular arrow at the top of the sidebar to apply it. If the file has an error, the app shows it
with a Reload button. Hover over or click a computer's status dot to see why it is offline
while Vilicus retries. Click **Computers** to collapse the list to its bottom header or
expand it again. Vilicus remembers this choice on each PC.

One paste goes to the helper as one message of at most 4 MiB, i.e. about 3 MiB of text. A
larger paste is refused: the helper closes the connection and the app reconnects without it.
(What a member sends back, such as a large screen snapshot, may be up to 16 MiB.)

Firewall: the background part listens on TCP and UDP port 7777 (change it with `install
--listen`). Windows asks to allow it the first time; allow it on the private network (and the
VPN's profile) and keep the port closed to public networks. Connections between network
members are encrypted by Vilicus with the network key; token logins (from this computer, or for
machines outside the network) are not, so rely on the VPN for those and keep tokens secret.

## Updates

Published builds spread by themselves. Build with `.\scripts\build-release.ps1 -Publish
-SigningKeyFile <publisher key>` on the build machine and leave a window open that is connected
to the other machines: it sends the newest published build for each machine's processor type to
every background part that is older.

- **Signed:** a build is offered and installed only with a release manifest signed by the
  publisher (`vilicus-release.json` next to the exe, written by `-Publish`). A background part
  refuses anything else before the transfer starts. The key setup, the format and the move from
  unsigned builds are in [signed updates](signed-updates.md).

- **Which build:** hover a machine's row in the sidebar to see its build (the build id is the UTC
  time and commit, with `-dirty` for uncommitted changes). The window offers the newest published
  build it can find: its own exe, the exe of the background part on this PC, and
  `dist\<other arch>\vilicus.exe` next to them. Builds without an id (`cargo build`, `cargo run`)
  and builds that were not published are never offered, and a background part without an id
  never accepts one.
- **Who gets it:** only background parts that support updates (one that doesn't keeps working as
  before; update it by hand once), of the same processor type, with an older build, and not a
  build that failed there before. The window updates the background parts it is connected to: this
  computer's, the network's members and the machines in `machines.toml`.
- **What you see:** notes under the machine's row: `sending build … (N %)`, `installing build …`,
  `update to … refused: …` (for example the folder isn't writable) and `update to … failed: …`.
  The file goes in pieces of 256 KiB, each acknowledged, and is checked before it is installed.
  The background part installs at a quiet moment: 30 seconds with no input to any session. The
  old exe stays next to it as `vilicus-old-<time>.exe` until nothing runs from it any more.
- **Restart:** when the background part on this PC runs a newer build than the window, the window
  shows `Vilicus was updated` with a **Restart** button; it closes and starts the new one.
- **Trial and rollback:** the new background part has 10 minutes to prove itself. It must come up
  within 30 seconds and bring the sessions back. If it can't be started, ends or doesn't come up
  within those 30 seconds (whatever its exit code, 0 included), or exits with an error or crashes
  later in the trial, the old one is restored and started again, the new exe is renamed
  `vilicus-failed-<time>.exe`, and the build is noted in `%APPDATA%\vilicus\update-failed.toml`.
  Windows then show `update to … failed: …` and don't send that build to that machine again.
  Delete the file (or the entry) to allow it. Once it is up, a normal Quit (exit code 0) doesn't
  count as a failure: nothing is rolled back or recorded.
- **`vilicus build-info [FILE]`:** prints the build id, `published` or `not published`, and the
  processor type of `FILE` (default: this exe). Pipe it (`| Out-Host`) so PowerShell waits.
