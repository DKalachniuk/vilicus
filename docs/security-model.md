# Trust model

Vilicus gives you remote control of terminals. Typing into a terminal runs commands as you, so
**whoever can connect to a Vilicus background part can do anything you can do on that machine.**
This page lists who that is, what protects the connections, what is stored, and what to do
when a device is lost. Report problems privately, see [SECURITY.md](../SECURITY.md).

## Who can connect, and what they can do

| Who | How it proves itself | Encryption | What it can do |
| --- | --- | --- | --- |
| This computer's window, `vilicus mcp` (controllers) | The machine's token from `helper.toml`, over loopback | None needed (loopback) | Everything: see, start, type into and end sessions; edit projects and controllers; join or reset the network; send updates |
| A member of your network (another of your machines, or its window) | The network key, in a Noise handshake | Noise (ChaCha20-Poly1305) | Everything, on every member |
| A window relayed through a member (office/home) | The network key, end to end; the relaying machine can't read it | Noise, end to end | Everything |
| A machine joining | A six-digit code that both sides compare, approved on a member and on the new machine | Noise | Nothing until approved; then it gets the network key and is a member |
| A paired phone or browser | A device signing key enrolled with the pairing card's code | HTTPS (the gateway's certificate; compare its fingerprint with the card) | See every session of the network, type text and keys (Esc, Ctrl+C) into them |
| Another computer with the token (`machines.toml`) | The token | **None of its own**: rely on your VPN or LAN | Everything. Accepted only by a machine that has never had other network members |
| Anyone on the local network | — | — | Find a machine by asking: the answer has its name, port and a tag, never a key or token |

Notes:

- **Members trust each other completely.** A compromised member can control every other member,
  including installing a build on them (below). Only add machines you control.
- **Listening address:** the background part listens on `0.0.0.0:7777` (every interface) by
  default. Prefer your VPN address (`vilicus install --listen <vpn-ip>:7777`) and allow the
  port only on private networks in the firewall. See [installation](installation.md).
- **Tokens from other computers** are refused once a machine has (or ever had) other members, so
  a copied token stops working when you use the network.
- **The web gateway** is off until you enable it, and listens only on the address you choose.

## Updates (Windows)

A window sends the newest published build to the machines it is connected to. The receiving
machine installs it only if a **release manifest signed by the publisher** names exactly that
file. The publisher's public keys are compiled into every build (see
[signed updates](signed-updates.md)). The receiver then checks the size, hash, processor type,
build id and published mark, installs at a quiet moment, and rolls back if the new build doesn't
come up. A member or a token login on this computer can trigger an update, but it can only
install builds the publisher signed. It can't install its own. Builds older than signed updates
don't check signatures; they accept any published-marked build until they update once.

## Agents run with your permissions

Claude Code and Codex sessions run as you, in the project's folder. By default, Vilicus starts
the root controller, new Codex and Claude tasks, and workers started by controllers with their
provider's permission prompts **skipped** (`--dangerously-skip-permissions`, and for Codex
`--dangerously-bypass-approvals-and-sandbox`, which also turns off its sandbox). Untick **Skip
permissions** in the task form or the controller settings to keep the provider's own approvals.
Controllers can start sessions and type into sessions of their project through `vilicus mcp`.
See [agents](agents.md).

## What is stored

Everything stays on your machines; Vilicus has no server and sends nothing elsewhere. Windows
paths are shown; on Linux the same files live under `~/.config/vilicus` and
`~/.local/state/vilicus`.

| File | Contents | Sensitive |
| --- | --- | --- |
| `%APPDATA%\vilicus\helper.toml` | Token, listen address, shell | **Yes** (token) |
| `%APPDATA%\vilicus\network.toml` | Network key, members and their addresses | **Yes** (key) |
| `%APPDATA%\vilicus\machines.toml` | Machines outside the network, with their tokens | **Yes** |
| `%LOCALAPPDATA%\vilicus\web\` | Pairing card, the gateway's TLS key, enrolled devices | **Yes** |
| `%APPDATA%\vilicus\projects.toml`, `controllers.toml` | Projects, folders, controller instructions and schedules | Your instructions |
| `%LOCALAPPDATA%\vilicus\feed.json` | Needs-you entries, replies, summaries | May quote agent output |
| `%LOCALAPPDATA%\vilicus\claude\` | Session records (command, arguments, labels, conversation ids), hook spool, allowances | Launch settings |
| `%LOCALAPPDATA%\vilicus\helper.log`, `actions\` | Log and action timings; the token is never written | Low |
| `%APPDATA%\vilicus\data\app.ron` | Window layout and view preferences | No |

Terminal contents and scrollback are kept in memory by each session's host process and are not
written to disk by Vilicus. The agents themselves keep their own transcripts (for example
Claude Code under `~/.claude`), which Vilicus reads to show a session's turns.

## A lost or stolen device

**A laptop (or any member):**

1. On every remaining machine, press **Reset network…** (tray, or **⋯** on this computer's
   row). Machines that are off now must do it once they're back: until a machine resets, the old
   key still opens it.
2. Pick one remaining machine and have the others **Ask to join** it.
3. If the laptop served the web UI, revoke its phones' enrolments on the other gateways
   (below) and rotate their pairing cards.
4. Sign out of Claude Code, Codex and any other accounts the laptop was logged in to, from their
   providers' websites.

A machine that once had members keeps refusing token logins from other computers, even after
its own reset, so a token copied from the laptop stays useless. See
[the network](network.md#rename-and-reset).

**A phone or browser:** on the gateway where it paired, run `vilicus web --devices IP:PORT`,
then `vilicus web --revoke IP:PORT PHONE_ID`. The revocation reaches the other gateways over
member connections; run it on any gateway that is offline once it's back. To reset all phones
of a gateway, stop it, delete its pairing card and start it again. See
[phone pairing](web-ui.md).
