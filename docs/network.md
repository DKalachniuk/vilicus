# Your machines: the network

Machines that run Vilicus form a **network**: they share a secret key, find each other, keep a
list of their members and connect to each other over encrypted connections (Noise, with the key
as pre-shared secret). Every machine starts as a network of one. Every window lists this
computer first, then the other members. No file needs editing.

## Add a machine

1. Run `vilicus.exe` on the new machine. On the same local network as a member, its sidebar's
   **Find machines** works; otherwise use **Join by address** (below).
2. Press **Find machines**. The background part asks the local network (UDP on the listen
   port; machines answer only when asked, with their name, port and a tag). The machines found
   are grouped by network; each has **Ask to join**.
3. Press **Ask to join**. The new machine shows a six-digit code, and every member that is
   linked to the machine you asked shows the request, with the same code (sidebar and tray
   notification).
4. Compare the two codes. If they match, press **Approve** on a member and **Codes match — join**
   on the new machine, in either order, within 120 seconds. The machine joins only when both
   were pressed. If the codes differ, someone is in the middle: press **Deny** (member) or
   **Cancel** (new machine).
5. The new machine now has the network's key and list, and appears in every window.

Only the machine that joins asks. A machine that already has other members can't ask (use
**Reset network…** first). A request nobody answers is gone after 120 seconds. One machine has
at most one open request, a network at most three, and a member accepts at most 10 join
attempts per 120 seconds. A machine that is still listed (it was reset while others were offline)
may join again when it has no live link to the member. If either machine can't save its network
file, the request ends with that reason and nothing changes.

**Join by address** (in the same place) asks the machine at an address you type
(`100.64.0.5:7777`). Use it for machines that discovery can't reach, such as VPN-only machines:
the local network search doesn't cross a VPN. Joining needs a direct connection to a member; it
is never relayed.

## Machines outside the network

Members **refuse token logins from other computers**: an old `machines.toml` entry with a token
no longer opens a machine that has other members. A token still works from the machine itself
(its own window uses it), and on a machine that has never had other members. `machines.toml` is
now only for machines that are not in the network. Its entries are listed after the members; an
entry whose address is this computer (loopback) is the local machine and is not listed again; no
`This PC` entry is created any more. After you move a machine into the network, its old entry
is not needed; an entry at an address a member is known at is that member and is not listed
again.

## Rename and Reset

- **Rename…** (the **⋯** menu on a member's row; machines outside the network have none)
  changes a machine's name. Every member shows it, **Find machines** finds it under it, and the
  machine keeps it over restarts.
- **Reset network…** (the **⋯** menu on this computer's row, shown when it has other members,
  and in the tray) makes this computer a network of one with a new key and tells its members that
  it left. It asks first. Its sessions keep running; its links and connections made with the old
  key end.
- **A lost or stolen laptop:** press **Reset network…** on every remaining machine (also on
  machines that are off now, once they're back): until a machine resets itself, the old key still
  opens it. Then pick one of them and have each of the others **Ask to join** it. A machine that
  once had members keeps refusing token logins from other computers, even after its own Reset,
  so a token copied from the laptop stays useless.

## Office and home

Home computers may not reach the office, and office computers without the VPN can't reach home.
When the laptop is on the VPN and linked to both sides, home and office computers reach each
other through it: the connection is relayed, and hovering the machine's row shows `via <name>`.
The relay carries only the encrypted session end to end; the laptop's background part can't read
it. A route has at most two links. Joining needs a direct connection.

## Moving your current machines

Each machine starts as a network of one when it gets this build, and none joins another by
itself. On the second and later machines, open the window and use **Find machines** → **Ask to
join**, then drop its old `machines.toml` entries.

The membership file is `%APPDATA%\vilicus\network.toml`. It holds the network key and the
`was_member` mark: keep it like a password and don't copy it between machines. If it can't be
read, the machine stays out of the network and takes token logins only from itself (as a former
member would) and never writes over the file; the tray's tooltip, a notification at start and
the window (under this computer) say so. Fix or restore the file, then quit and open Vilicus.
