# Vilicus

**Many agents. Many machines. One view.**

[![CI on main](https://github.com/drussilla/vilicus/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/drussilla/vilicus/actions/workflows/ci.yml)

Vilicus is a native Rust app for managing Claude Code, Codex CLI and shell sessions. Open a terminal on your
Windows or Linux desktop, close the window, and pick up the same session from another computer
or your phone over a LAN or VPN. An agent running inside Vilicus can start other agents,
follow their work and flag decisions that need you.

![Illustration of a desktop terminal, laptop and phone connected across a shared workspace](assets/vilicus-banner.jpg)

| 2 agent integrations | 3 release targets | 9 Rust crates |
| --- | --- | --- |
| Claude Code and Codex CLI | Windows x64, Windows ARM64 and Linux x64 | Includes the desktop app, web gateway, terminal and MCP server |

![The Vilicus window: two projects in the sidebar, a task with two sessions, and a live terminal running cargo test](assets/screenshots/desktop.png)

<p>
  <img src="assets/screenshots/phone-sessions.png" width="220" alt="The paired phone's session list: the same projects and tasks, running on Workstation">
  <img src="assets/screenshots/phone-terminal.png" width="220" alt="The same cargo test terminal opened on the phone, with a command field and Send">
</p>

*One session, two screens: the desktop window (top) and a paired phone (bottom) showing the same live `cargo test` terminal. Close the window and the sessions keep running; pick them up from the phone or another computer.*

## How does Vilicus compare with Orca?

Both tools run Claude Code and Codex and support remote sessions. The difference is how you organize the work.

- **Orca** gives each coding task its own Git worktree. If two agents are trying different fixes for the same bug, you can open both worktrees in Orca’s IDE, review each diff and choose what to commit. [Orca documentation](https://orca.dev/docs)
- **Vilicus** groups live terminals by project and task across your machines. On each machine, sessions for a project share its folder by default. You can leave Claude running on your workstation, close the window, and answer its next question from your laptop or a paired phone. [Projects and terminals](docs/projects-and-terminals.md)

## Get started

1. Follow the [Windows or Linux build instructions](CONTRIBUTING.md#getting-the-code-building), then run `cargo run --locked -p vilicus` from the repository root.
2. Choose **+ Project** to set a working folder, then the project's **+** to start a Claude, Codex or shell session. Select its row to open the live terminal.
3. To see the same sessions elsewhere, [join another computer](docs/network.md#add-a-machine) or [pair your phone](docs/web-ui.md).

**Before starting an agent**, review [agent permissions](docs/agents.md) and the [trust model](docs/security-model.md).
The first root controller starts with **Skip permissions** enabled. New tasks also default to this setting.
It lets agents run commands without approval and disables the Codex sandbox. Use a trusted project and network.

## Documentation

- [Installation, desktop settings and updates](docs/installation.md)
- [Machine network](docs/network.md) and [phone pairing and failover](docs/web-ui.md)
- [Projects and terminal controls](docs/projects-and-terminals.md)
- [Agent sessions, the feed and controllers](docs/agents.md), including the [Codex quick start](docs/agents.md#codex-quick-start)
- [Trust model: who can connect, what is stored, lost devices](docs/security-model.md)
- [Tested platforms](docs/platforms.md)
- [Build, test and benchmark Vilicus](docs/development.md)

## Contributing

Issues and pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). Report security
problems privately, as described in [SECURITY.md](SECURITY.md).

## License

Vilicus is released under the [MIT License](LICENSE). The bundled [Cascadia font](assets/fonts/Cascadia-LICENSE.txt) and [xterm.js](crates/web/static/vendor/LICENSE) carry their own notices.
