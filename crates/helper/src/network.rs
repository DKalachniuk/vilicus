//! This machine's view of the machine network: who the members are, the network key and
//! where each member was last seen, kept in `network.toml`.
//!
//! A machine that never joined is a network of one: it has a machine id, a network id and a
//! key of its own. The key never reaches `Debug`, a log or the wire except as
//! `NetworkInfo.key` for local windows.
//!
//! The file is TOML: `machine_id`, `network_id`, `key` (hex), `was_member = true` once this
//! machine has had another member (never cleared), one `[[member]]` table per
//! member (`id`, `name`, `arch`, `rev`, `last_seen`, and `[[member.seen]]` with `addr`, `at`)
//! and one `[[left]]` table per member that left (`id`, `rev`, `at`). Times are UTC seconds
//! since the Unix epoch.
//!
//! This machine's name is the computer's name when the file is made; after that it changes
//! only by a rename.

use std::{
    io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vilicus_protocol::{MemberInfo, NetworkInfo};
use vilicus_secure::NetworkKey;

use crate::config::write_atomic;

/// How many addresses are kept per member (the most recently seen).
const MAX_ADDRESSES: usize = 8;
/// How many members that left are remembered (the most recent).
const MAX_LEFT: usize = 64;

/// How the background part takes part in the network.
#[derive(Debug, Clone)]
pub struct NetworkConfig {
    /// The membership file (`network.toml`).
    pub file: PathBuf,
    /// The port this machine listens on, advertised in its own addresses.
    pub port: u16,
    /// How members are found on the local network; `None` turns discovery off.
    pub discovery: Option<DiscoveryConfig>,
    /// First and longest wait between attempts to reach a member (doubling).
    pub link_retry: (Duration, Duration),
    /// How often the own addresses are read again.
    pub address_poll: Duration,
    /// How long a join request stays open.
    pub join_timeout: Duration,
    /// The rolling window in which at most 10 join connections are taken (see `join`).
    pub join_attempt_window: Duration,
    /// Own addresses to use instead of asking the OS: the listen address when it is a specific
    /// IP (see `for_listen`), or what tests force; `None` asks the OS.
    pub addresses: Option<Vec<String>>,
}

impl NetworkConfig {
    /// The values a real background part listening on `listen` uses: with a specific IP (a VPN
    /// address, say) that is its one own address, since TCP is reachable nowhere else; on
    /// every interface (`0.0.0.0`, `::`) the system's addresses are asked for.
    pub fn for_listen(file: PathBuf, listen: SocketAddr) -> NetworkConfig {
        let mut cfg = NetworkConfig::new(file, listen.port());
        if !listen.ip().is_unspecified() {
            cfg.addresses = Some(vec![listen.to_string()]);
        }
        cfg
    }

    /// The values a real background part uses.
    pub fn new(file: PathBuf, port: u16) -> NetworkConfig {
        NetworkConfig {
            file,
            port,
            discovery: Some(DiscoveryConfig {
                port,
                targets: Vec::new(),
                wait: Duration::from_millis(1500),
            }),
            link_retry: (Duration::from_secs(1), Duration::from_secs(30)),
            address_poll: Duration::from_secs(10),
            join_timeout: Duration::from_secs(120),
            join_attempt_window: Duration::from_secs(120),
            addresses: None,
        }
    }
}

/// Where discovery probes go.
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    /// The UDP port members answer on.
    pub port: u16,
    /// Where probes are sent; empty means a broadcast on every interface.
    pub targets: Vec<SocketAddr>,
    /// How long to wait for answers.
    pub wait: Duration,
}

/// An address a member was seen at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    /// `ip:port`.
    pub addr: String,
    /// When (UTC seconds).
    pub at: u64,
}

/// One machine of the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: Uuid,
    pub name: String,
    pub arch: Option<String>,
    /// Newest first, at most 8.
    pub addresses: Vec<Seen>,
    /// Bumped by the member itself when its name, arch or addresses change.
    pub rev: u64,
    /// When this machine last had a connection to the member (UTC seconds; 0 = never).
    pub last_seen: u64,
}

impl Member {
    fn to_info(&self) -> MemberInfo {
        MemberInfo {
            id: self.id,
            name: self.name.clone(),
            arch: self.arch.clone(),
            addresses: self.addresses.iter().map(|s| s.addr.clone()).collect(),
            rev: self.rev,
        }
    }
}

/// A member that left the network (it was reset elsewhere): no record of it up to `rev` is
/// taken again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    pub id: Uuid,
    /// Its record's rev as it left.
    pub rev: u64,
    /// When this machine heard it (UTC seconds): the oldest go first beyond 64.
    pub at: u64,
}

/// The membership: this machine, the network it belongs to and its key.
///
/// `Debug` shows the key as `NetworkKey(..)` only.
#[derive(Debug, Clone)]
pub struct NetworkState {
    pub machine_id: Uuid,
    pub network_id: Uuid,
    pub key: NetworkKey,
    /// Every member, this machine included.
    pub members: Vec<Member>,
    /// The members that left this network, at most 64.
    pub left: Vec<Left>,
    /// This machine has had another member at some time (it joined a network, or let a
    /// machine in). Never cleared, not by a Reset either: such a machine takes its token only
    /// from this computer for good (a lost laptop holding it must not get back in).
    pub was_member: bool,
}

/// A machine's name as a window or another machine gave it, checked like a task name (1–40
/// characters, trimmed, without what [`strip_controls`] drops); why not, if it isn't one.
pub fn check_machine_name(name: &str) -> Result<String, String> {
    crate::projects::check_name("Machine", name)
}

/// `text` (what another machine, a controller or Claude wrote) without its control and bidi
/// control characters (overrides, embeddings, isolates and marks, which could make a name read
/// as another) and Unicode's line and paragraph separators, before it is kept or shown. With
/// `lines`, line breaks and tabs stay (each kind of line break as `\n`).
pub fn strip_controls(text: &str, lines: bool) -> String {
    let text = if lines {
        text.replace("\r\n", "\n")
            .replace(['\r', '\u{2028}', '\u{2029}'], "\n")
    } else {
        text.to_owned()
    };
    let kept = |c: &char| {
        !is_bidi_control(*c)
            && !matches!(c, '\u{2028}' | '\u{2029}')
            && (!c.is_control() || (lines && matches!(c, '\n' | '\t')))
    };
    text.chars().filter(kept).collect()
}

/// `text` on one line, for a notification: line breaks and tabs as spaces, the other control
/// and bidi control characters left out.
pub fn one_line(text: &str) -> String {
    let flat = (text.chars()).map(|c| {
        if matches!(c, '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}') {
            ' '
        } else {
            c
        }
    });
    strip_controls(&flat.collect::<String>(), false)
}

/// Unicode's `Bidi_Control` characters.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// What a member record from another machine (a member list, a hello, a join) is shown as:
/// its name as `check_machine_name` takes it, else this, so that one bad name never costs the
/// rest of the record.
const UNNAMED: &str = "(unnamed)";

fn merged_name(name: &str) -> String {
    check_machine_name(name).unwrap_or_else(|_| UNNAMED.to_owned())
}

/// UTC seconds since the Unix epoch.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl NetworkState {
    /// A network of one: this machine, with new ids and a new key.
    fn fresh(name: &str, arch: &str) -> NetworkState {
        let machine_id = Uuid::new_v4();
        NetworkState {
            machine_id,
            network_id: Uuid::new_v4(),
            key: NetworkKey::generate(),
            members: vec![Member {
                id: machine_id,
                name: name.to_string(),
                arch: Some(arch.to_string()),
                addresses: Vec::new(),
                rev: 1,
                last_seen: 0,
            }],
            left: Vec::new(),
            was_member: false,
        }
    }

    /// True while no other machine is a member.
    pub fn is_alone(&self) -> bool {
        self.members.iter().all(|m| m.id == self.machine_id)
    }

    /// This machine's own record.
    pub fn own(&self) -> &Member {
        self.members
            .iter()
            .find(|m| m.id == self.machine_id)
            .expect("the machine itself is always a member")
    }

    fn own_mut(&mut self) -> &mut Member {
        let id = self.machine_id;
        self.members
            .iter_mut()
            .find(|m| m.id == id)
            .expect("the machine itself is always a member")
    }

    /// What windows see. The key is filled only with `with_key` (local windows).
    pub fn info(&self, with_key: bool, online: &[Uuid]) -> NetworkInfo {
        NetworkInfo {
            machine_id: self.machine_id,
            network_id: self.network_id,
            key: with_key.then(|| self.key.to_hex()),
            members: self.members.iter().map(Member::to_info).collect(),
            online: online.to_vec(),
        }
    }

    /// Takes in what another member knows. Per member, a higher `rev` replaces the name and
    /// arch; addresses are unioned, keeping the 8 most recent; an unknown id is added. Names are
    /// checked like a rename, and one that fails is taken as "(unnamed)". This machine's own
    /// record is never changed by others. A member that left (see `leave`) comes back only with
    /// a record newer than the one it left with: its own, after it was let in again somewhere.
    /// Returns true if anything changed.
    pub fn merge(&mut self, incoming: &[MemberInfo]) -> bool {
        self.merge_at(incoming, now())
    }

    /// [`merge`](Self::merge) with the time given (tests).
    pub fn merge_at(&mut self, incoming: &[MemberInfo], at: u64) -> bool {
        let mut changed = false;
        for info in incoming {
            if info.id == self.machine_id {
                continue;
            }
            if let Some(i) = self.left.iter().position(|l| l.id == info.id) {
                if info.rev <= self.left[i].rev {
                    continue;
                }
                self.left.remove(i);
                changed = true;
            }
            match self.members.iter_mut().find(|m| m.id == info.id) {
                Some(m) => {
                    let newer = info.rev > m.rev;
                    if newer {
                        m.name = merged_name(&info.name);
                        m.arch.clone_from(&info.arch);
                        m.rev = info.rev;
                        changed = true;
                    }
                    let before: Vec<String> = m.addresses.iter().map(|s| s.addr.clone()).collect();
                    union_addresses(&mut m.addresses, &info.addresses, at, newer);
                    changed |= m.addresses.iter().map(|s| &s.addr).ne(before.iter());
                }
                None => {
                    let mut m = Member {
                        id: info.id,
                        name: merged_name(&info.name),
                        arch: info.arch.clone(),
                        addresses: Vec::new(),
                        rev: info.rev,
                        last_seen: 0,
                    };
                    union_addresses(&mut m.addresses, &info.addresses, at, true);
                    self.members.push(m);
                    self.was_member = true;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Records this machine's own addresses (`ip:port`). Bumps the own `rev` when they change.
    pub fn set_own_addresses(&mut self, addrs: Vec<String>) -> bool {
        let at = now();
        let addrs: Vec<String> = addrs.into_iter().take(MAX_ADDRESSES).collect();
        let own = self.own_mut();
        let same = |a: &[String], b: &[Seen]| {
            let (mut a, mut b): (Vec<&str>, Vec<&str>) = (
                a.iter().map(String::as_str).collect(),
                b.iter().map(|s| s.addr.as_str()).collect(),
            );
            a.sort_unstable();
            b.sort_unstable();
            a == b
        };
        if same(&addrs, &own.addresses) {
            return false;
        }
        own.addresses = addrs.into_iter().map(|addr| Seen { addr, at }).collect();
        own.rev += 1;
        true
    }

    /// Every member as members tell each other (this machine included).
    pub fn member_infos(&self) -> Vec<MemberInfo> {
        self.members.iter().map(Member::to_info).collect()
    }

    /// Records that a link just reached member `id` at `addr` (`at`: now). The address moves to
    /// the front with that time, and the last ones beyond 8 are dropped: unlike `merge`, which
    /// only appends while there is room, an address that works always gets a place. Never
    /// this machine's own record. Returns true if anything changed.
    pub fn record_worked(&mut self, id: Uuid, addr: &str, at: u64) -> bool {
        if id == self.machine_id {
            return false;
        }
        let Some(m) = self.members.iter_mut().find(|m| m.id == id) else {
            return false;
        };
        let before = m.addresses.clone();
        m.addresses.retain(|s| s.addr != addr);
        m.addresses.insert(
            0,
            Seen {
                addr: addr.to_owned(),
                at,
            },
        );
        m.addresses.truncate(MAX_ADDRESSES);
        m.addresses != before
    }

    /// Notes that this machine has a connection to member `id` at `at`. Returns true if
    /// anything changed.
    pub fn mark_seen(&mut self, id: Uuid, at: u64) -> bool {
        match self.members.iter_mut().find(|m| m.id == id) {
            Some(m) if id != self.machine_id && m.last_seen != at => {
                m.last_seen = at;
                true
            }
            _ => false,
        }
    }

    /// Removes member `id` (never this machine). Returns true if it was listed.
    pub fn remove_member(&mut self, id: Uuid) -> bool {
        let before = self.members.len();
        self.members
            .retain(|m| m.id != id || m.id == self.machine_id);
        self.members.len() != before
    }

    /// Takes on the network this machine just joined: its id, its key and its members. This
    /// machine keeps its id and its own record; nothing else of the old network stays (nor who
    /// left it). Always a change.
    pub fn adopt(&mut self, network_id: Uuid, key: NetworkKey, members: &[MemberInfo]) -> bool {
        let own = self.own().clone();
        self.network_id = network_id;
        self.key = key;
        self.members = vec![own];
        self.left.clear();
        self.merge(members);
        true
    }

    /// [`merge`](Self::merge) of a list that came over a link of network `network_id`: nothing
    /// if this machine is in another network by now (it was reset, or joined one), so that the
    /// old network's lists never reach the new one.
    pub fn merge_in(&mut self, network_id: Uuid, incoming: &[MemberInfo]) -> bool {
        self.network_id == network_id && self.merge(incoming)
    }

    /// [`leave`](Self::leave) of a `leaving` that came over a link of network `network_id`:
    /// nothing if this machine is in another network by now.
    pub fn leave_in(&mut self, network_id: Uuid, id: Uuid, rev: u64) -> bool {
        self.network_id == network_id && self.leave(id, rev)
    }

    /// Takes a `leaving` of member `id`, whose own record was at `rev` as it left (0: unknown,
    /// the known record's is taken). It is removed and remembered as left, so that no record of
    /// it up to that rev brings it back (see `merge`); a record of it newer than `rev` means it
    /// came back since, and the leaving is stale. Never this machine. Returns true if anything
    /// changed: only then is it passed on to the other members.
    pub fn leave(&mut self, id: Uuid, rev: u64) -> bool {
        self.leave_at(id, rev, now())
    }

    /// [`leave`](Self::leave) with the time given (tests).
    pub fn leave_at(&mut self, id: Uuid, rev: u64, at: u64) -> bool {
        if id == self.machine_id {
            return false;
        }
        let known = self.members.iter().find(|m| m.id == id).map(|m| m.rev);
        let rev = if rev == 0 { known.unwrap_or(0) } else { rev };
        if known.is_some_and(|known| known > rev) {
            return false;
        }
        let removed = self.remove_member(id);
        let marked = match self.left.iter_mut().find(|l| l.id == id) {
            Some(l) if l.rev >= rev => false,
            Some(l) => {
                l.rev = rev;
                l.at = at;
                true
            }
            None => {
                self.left.push(Left { id, rev, at });
                if self.left.len() > MAX_LEFT
                    && let Some(oldest) = (0..self.left.len()).min_by_key(|&i| self.left[i].at)
                {
                    self.left.remove(oldest);
                }
                true
            }
        };
        removed || marked
    }

    /// The members in `incoming` that left at a rev its record doesn't pass: (id, that rev),
    /// for telling whoever still lists them.
    pub fn stale_left(&self, incoming: &[MemberInfo]) -> Vec<(Uuid, u64)> {
        incoming
            .iter()
            .filter_map(|info| {
                let left = self.left.iter().find(|l| l.id == info.id)?;
                (info.rev <= left.rev).then_some((info.id, left.rev))
            })
            .collect()
    }

    /// Lets `member` in: a request to join held here was approved and confirmed. It is no
    /// longer one that left, and a record of it listed here (it re-joins) is replaced by what
    /// it says now, at the listed rev if that is higher, so that a copy from before doesn't
    /// undo it. Never this machine's own record. Returns true if anything changed.
    pub fn admit(&mut self, member: &MemberInfo) -> bool {
        if member.id == self.machine_id {
            return false;
        }
        self.left.retain(|l| l.id != member.id);
        let listed = self.members.iter().find(|m| m.id == member.id);
        let rev = listed.map_or(member.rev, |m| m.rev.max(member.rev));
        self.remove_member(member.id);
        self.merge(&[MemberInfo {
            rev,
            ..member.clone()
        }]);
        true
    }

    /// Leaves the network for a network of one: a new network id and key, no other members
    /// and nobody that left. This machine keeps its id and its record, whose rev goes up, so
    /// that the members it left take its records from before as stale. Always a change.
    pub fn reset(&mut self) -> bool {
        let mut own = self.own().clone();
        own.rev += 1;
        self.network_id = Uuid::new_v4();
        self.key = NetworkKey::generate();
        self.members = vec![own];
        self.left.clear();
        true
    }

    /// Renames this machine; bumps the own `rev` on a change.
    pub fn set_own_name(&mut self, name: String) -> bool {
        let own = self.own_mut();
        if own.name == name {
            return false;
        }
        own.name = name;
        own.rev += 1;
        true
    }
}

/// Takes in the addresses of a member's record (newest first). With `authoritative` (the
/// record has a higher `rev`: the member itself says where it is now) they go first, ahead of
/// the old ones; otherwise only those not yet known are appended, and only while there is
/// room, so what is held is never displaced and a repeat or a back-and-forth changes nothing
/// (whatever the clock does). At most 8 are kept.
fn union_addresses(have: &mut Vec<Seen>, new: &[String], at: u64, authoritative: bool) {
    if authoritative {
        let old = std::mem::take(have);
        for addr in new {
            if !have.iter().any(|s| s.addr == *addr) {
                let at = old.iter().find(|s| s.addr == *addr).map_or(at, |s| s.at);
                have.push(Seen {
                    addr: addr.clone(),
                    at,
                });
            }
        }
        for s in old {
            if !have.iter().any(|h| h.addr == s.addr) {
                have.push(s);
            }
        }
    } else {
        for addr in new {
            if !have.iter().any(|s| s.addr == *addr) {
                have.push(Seen {
                    addr: addr.clone(),
                    at,
                });
            }
        }
    }
    have.truncate(MAX_ADDRESSES);
}

#[derive(Serialize, Deserialize)]
struct FileSeen {
    addr: String,
    at: u64,
}

#[derive(Serialize, Deserialize)]
struct FileMember {
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arch: Option<String>,
    rev: u64,
    #[serde(default)]
    last_seen: u64,
    #[serde(default)]
    seen: Vec<FileSeen>,
}

#[derive(Serialize, Deserialize)]
struct FileLeft {
    id: String,
    rev: u64,
    at: u64,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize, Deserialize)]
struct File {
    machine_id: String,
    network_id: String,
    key: String,
    #[serde(default, skip_serializing_if = "is_false")]
    was_member: bool,
    #[serde(default)]
    member: Vec<FileMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    left: Vec<FileLeft>,
}

fn invalid(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

fn parse_id(text: &str, what: &str) -> io::Result<Uuid> {
    Uuid::parse_str(text).map_err(|_| invalid(format!("{what} is not an id")))
}

/// Reads the membership file, or makes a network of one named `name` if there is none (and
/// writes it). A file that can't be read or understood is an error and is never overwritten.
pub fn load_or_create(path: &Path, name: &str, arch: &str) -> io::Result<NetworkState> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let state = NetworkState::fresh(name, arch);
            save(path, &state)?;
            return Ok(state);
        }
        Err(e) => return Err(e),
    };
    // The parser's message may quote the text, which holds the key: say only where.
    let file: File = toml::from_str(&text).map_err(|e| {
        invalid(match e.span() {
            Some(s) => format!("not a valid network file (at byte {})", s.start),
            None => "not a valid network file".to_string(),
        })
    })?;
    let machine_id = parse_id(&file.machine_id, "machine_id")?;
    let network_id = parse_id(&file.network_id, "network_id")?;
    let key = NetworkKey::from_hex(&file.key).ok_or_else(|| invalid("key is not a valid key"))?;
    let mut members = Vec::new();
    for m in file.member {
        members.push(Member {
            id: parse_id(&m.id, "a member id")?,
            name: m.name,
            arch: m.arch,
            addresses: m
                .seen
                .into_iter()
                .map(|s| Seen {
                    addr: s.addr,
                    at: s.at,
                })
                .collect(),
            rev: m.rev,
            last_seen: m.last_seen,
        });
    }
    if !members.iter().any(|m| m.id == machine_id) {
        return Err(invalid("the machine itself is not among the members"));
    }
    let mut left = Vec::new();
    for l in file.left {
        left.push(Left {
            id: parse_id(&l.id, "a member that left")?,
            rev: l.rev,
            at: l.at,
        });
    }
    // A file from before the flag: a member's if it lists another machine.
    let was_member = file.was_member || members.iter().any(|m| m.id != machine_id);
    let mut state = NetworkState {
        machine_id,
        network_id,
        key,
        members,
        left,
        was_member,
    };
    // A different build's processor type: the own record follows. Its name doesn't: the
    // computer's name was only the first one, and a user may have renamed it since.
    let own = state.own_mut();
    if own.arch.as_deref() != Some(arch) {
        own.arch = Some(arch.to_string());
        own.rev += 1;
        // Not fatal (the next change saves it), but say so.
        if let Err(e) = save(path, &state) {
            crate::log::line(format!(
                "can't save the network file {}: {e}",
                path.display()
            ));
        }
    }
    Ok(state)
}

/// Writes the membership file atomically.
pub fn save(path: &Path, state: &NetworkState) -> io::Result<()> {
    let file = File {
        machine_id: state.machine_id.to_string(),
        network_id: state.network_id.to_string(),
        key: state.key.to_hex(),
        was_member: state.was_member,
        member: state
            .members
            .iter()
            .map(|m| FileMember {
                id: m.id.to_string(),
                name: m.name.clone(),
                arch: m.arch.clone(),
                rev: m.rev,
                last_seen: m.last_seen,
                seen: m
                    .addresses
                    .iter()
                    .map(|s| FileSeen {
                        addr: s.addr.clone(),
                        at: s.at,
                    })
                    .collect(),
            })
            .collect(),
        left: state
            .left
            .iter()
            .map(|l| FileLeft {
                id: l.id.to_string(),
                rev: l.rev,
                at: l.at,
            })
            .collect(),
    };
    let text = toml::to_string(&file).map_err(io::Error::other)?;
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)?;
    }
    write_atomic(path, &text)
}

/// This machine's addresses as `ip:port`, without loopback, link-local and unspecified ones,
/// in the order of `ordered_addresses` (only the first 8 are advertised).
pub fn local_addresses(port: u16) -> Vec<String> {
    let usable = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|iface| iface.ip())
        .filter(|ip| match ip {
            IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
            IpAddr::V6(v6) => {
                !v6.is_loopback() && !v6.is_unspecified() && (v6.segments()[0] & 0xffc0) != 0xfe80
            }
        })
        .collect();
    ordered_addresses(usable, port)
}

/// `ips` as `ip:port`, without repeats, in the order they are advertised in (the first 8 are
/// kept): private and CGNAT IPv4 first (RFC 1918, `100.64.0.0/10`: LAN and VPN addresses),
/// then other IPv4, then IPv6 (temporary IPv6 addresses can't be told apart from stable ones
/// here, so they are not put last). Within each, by address: a total order, so the same set
/// always gives the same list whatever order the system lists it in.
fn ordered_addresses(mut ips: Vec<IpAddr>, port: u16) -> Vec<String> {
    let rank = |ip: &IpAddr| match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let cgnat = a == 100 && (64..128).contains(&b);
            if v4.is_private() || cgnat { 0 } else { 1 }
        }
        IpAddr::V6(_) => 2,
    };
    ips.sort_by_key(|ip| (rank(ip), *ip));
    ips.dedup();
    ips.into_iter()
        .map(|ip| SocketAddr::new(ip, port).to_string())
        .collect()
}

/// Confirmation text shared by the desktop window and tray.
pub fn reset_question() -> &'static str {
    "Leave the network and start a new one? The other machines will have to approve this one \
     again."
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: u128, name: &str, rev: u64, addrs: &[&str]) -> MemberInfo {
        MemberInfo {
            id: Uuid::from_u128(id),
            name: name.into(),
            arch: None,
            addresses: addrs.iter().map(|a| a.to_string()).collect(),
            rev,
        }
    }

    #[test]
    fn a_new_file_is_a_network_of_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("network.toml");
        let a = load_or_create(&path, "alpha", "arm64").unwrap();
        assert_eq!(a.members.len(), 1);
        assert_eq!(a.members[0].id, a.machine_id);
        assert_eq!(a.members[0].name, "alpha");
        assert_eq!(a.members[0].arch.as_deref(), Some("arm64"));
        assert!(a.is_alone());
        let b = load_or_create(&path, "alpha", "arm64").unwrap();
        assert_eq!(b.machine_id, a.machine_id);
        assert_eq!(b.network_id, a.network_id);
        assert_eq!(b.key, a.key);
    }

    #[test]
    fn members_and_addresses_survive_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("network.toml");
        let mut a = load_or_create(&path, "alpha", "x64").unwrap();
        assert!(a.merge(&[info(7, "beta", 2, &["10.0.0.7:7777"])]));
        assert!(!a.is_alone());
        save(&path, &a).unwrap();
        let b = load_or_create(&path, "alpha", "x64").unwrap();
        assert_eq!(b.members, a.members);
    }

    #[test]
    fn a_broken_file_is_an_error_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("network.toml");
        std::fs::write(&path, "machine_id = [oops").unwrap();
        assert!(load_or_create(&path, "alpha", "x64").is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "machine_id = [oops"
        );
    }

    #[test]
    fn merge_takes_the_newer_rev_and_unions_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        assert!(s.merge(&[info(5, "old", 1, &["10.0.0.5:1"])]));
        assert!(!s.merge(&[info(5, "old", 1, &["10.0.0.5:1"])]), "repeat");
        // A higher rev changes the name.
        assert!(s.merge(&[info(5, "new", 2, &["10.0.0.5:1"])]));
        let m = |s: &NetworkState| {
            s.members
                .iter()
                .find(|m| m.id.as_u128() == 5)
                .unwrap()
                .clone()
        };
        assert_eq!(m(&s).name, "new");
        // A lower rev changes nothing but adds new addresses.
        assert!(s.merge(&[info(5, "stale", 1, &["10.0.0.5:2"])]));
        assert_eq!(m(&s).name, "new");
        assert_eq!(m(&s).rev, 2);
        assert_eq!(m(&s).addresses.len(), 2);
        // Only the 8 newest stay (the incoming list is newest first).
        let many: Vec<String> = (0..12).map(|i| format!("10.1.0.{i}:1")).collect();
        let many_refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(s.merge(&[info(6, "many", 1, &many_refs)]));
        let kept: Vec<String> = s
            .members
            .iter()
            .find(|x| x.id.as_u128() == 6)
            .unwrap()
            .addresses
            .iter()
            .map(|a| a.addr.clone())
            .collect();
        assert_eq!(kept, many[..8].to_vec());
        assert!(!s.merge(&[info(6, "many", 1, &many_refs)]), "repeat");
        // Others never rewrite this machine's own record.
        let own = s.machine_id.as_u128();
        assert!(!s.merge(&[info(own, "hijack", 99, &["6.6.6.6:1"])]));
        assert_eq!(s.own().name, "me");
    }

    #[test]
    fn machine_names_lose_control_and_bidi_characters() {
        assert_eq!(
            check_machine_name(" a\u{202E}b\u{200F}c\u{2066}d\u{061C}e\u{7} ").as_deref(),
            Ok("abcde")
        );
        assert!(check_machine_name("\u{202E}\u{2069}").is_err());
        assert!(check_machine_name(&"x".repeat(41)).is_err());
    }

    #[test]
    fn merged_names_are_checked_and_a_bad_one_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        let name = |s: &NetworkState, id: u128| {
            s.members
                .iter()
                .find(|m| m.id.as_u128() == id)
                .map(|m| m.name.clone())
                .unwrap()
        };
        // From a member list (members, hello): checked like a rename.
        assert!(s.merge(&[
            info(5, "  Office\u{7}  ", 1, &["10.0.0.5:1"]),
            info(6, "evil\u{202E}txt.exe", 1, &[]),
            info(7, "", 1, &[]),
            info(8, &"x".repeat(41), 1, &[]),
            info(9, "\u{2066}\u{2069}", 1, &[]),
        ]));
        assert_eq!(name(&s, 5), "Office");
        assert_eq!(name(&s, 6), "eviltxt.exe");
        for bad in [7, 8, 9] {
            assert_eq!(name(&s, bad), "(unnamed)", "{bad}");
        }
        // The rest of a record with a bad name is taken all the same.
        assert!(s.merge(&[info(5, "\u{0}", 2, &["10.0.0.6:1"])]));
        assert_eq!(name(&s, 5), "(unnamed)");
        assert_eq!(
            s.members.iter().find(|m| m.id.as_u128() == 5).unwrap().rev,
            2
        );
        assert!(!s.merge(&[info(5, "\u{0}", 2, &["10.0.0.6:1"])]), "repeat");
        // Joining (the members' list) and admitting (the join's record) too.
        let mut joined = load_or_create(&dir.path().join("j.toml"), "j", "x64").unwrap();
        joined.adopt(
            Uuid::new_v4(),
            NetworkKey::generate(),
            &[info(10, "\u{202D}boss", 1, &[])],
        );
        assert_eq!(name(&joined, 10), "boss");
        joined.admit(&info(11, " ", 1, &[]));
        assert_eq!(name(&joined, 11), "(unnamed)");
    }

    #[test]
    fn the_key_never_shows_in_debug_or_info_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        let hex = s.key.to_hex();
        assert!(!format!("{s:?}").contains(&hex));
        assert!(!format!("{:?}", s.members).contains(&hex));
        assert_eq!(s.info(false, &[]).key, None);
        assert_eq!(s.info(true, &[s.machine_id]).key.as_deref(), Some(&*hex));
        assert!(!format!("{:?}", s.info(false, &[])).contains(&hex));
    }

    #[test]
    fn own_addresses_bump_rev_only_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        let rev = s.own().rev;
        assert!(s.set_own_addresses(vec!["10.0.0.1:7777".into()]));
        assert_eq!(s.own().rev, rev + 1);
        assert!(!s.set_own_addresses(vec!["10.0.0.1:7777".into()]));
        assert_eq!(s.own().rev, rev + 1);
        assert!(s.set_own_addresses(vec!["10.0.0.2:7777".into()]));
        assert_eq!(s.own().rev, rev + 2);
    }

    fn addrs(prefix: &str, n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{prefix}.{i}:1")).collect()
    }

    #[test]
    fn many_own_addresses_bump_rev_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        let list = addrs("10.2.0", 12);
        assert!(s.set_own_addresses(list.clone()));
        let rev = s.own().rev;
        assert_eq!(s.own().addresses.len(), 8);
        assert!(!s.set_own_addresses(list.clone()));
        assert_eq!(s.own().rev, rev);
        // Within the cap, order alone is no change (the cap keeps the first 8 as given).
        let mut few = addrs("10.2.1", 4);
        assert!(s.set_own_addresses(few.clone()));
        let rev = s.own().rev;
        few.reverse();
        assert!(!s.set_own_addresses(few));
        assert_eq!(s.own().rev, rev);
    }

    #[test]
    fn merge_is_idempotent_whatever_the_clock_does() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        let list = addrs("10.3.0", 12);
        let refs: Vec<&str> = list.iter().map(String::as_str).collect();
        let msg = [info(5, "five", 1, &refs)];
        assert!(s.merge_at(&msg, 100));
        assert!(!s.merge_at(&msg, 101), "a second later");
        assert!(!s.merge_at(&msg, 5000));
        // A known member with the overflow too.
        let msg = [info(5, "five", 1, &refs), info(6, "six", 1, &refs[..2])];
        assert!(s.merge_at(&msg, 200));
        assert!(!s.merge_at(&msg, 201));
        assert!(!s.merge_at(&msg, 9000));
    }

    #[test]
    fn two_members_trading_lists_converge() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = load_or_create(&dir.path().join("a.toml"), "a", "x64").unwrap();
        let mut b = load_or_create(&dir.path().join("b.toml"), "b", "x64").unwrap();
        // Both know a third machine under different, overlapping address sets (>8 in all).
        let x: Vec<&str> = [
            "10.4.0.1:1",
            "10.4.0.2:1",
            "10.4.0.3:1",
            "10.4.0.4:1",
            "10.4.0.5:1",
            "10.4.0.6:1",
        ]
        .into();
        let y: Vec<&str> = [
            "10.4.0.5:1",
            "10.4.0.6:1",
            "10.4.0.7:1",
            "10.4.0.8:1",
            "10.4.0.9:1",
            "10.4.0.10:1",
        ]
        .into();
        a.merge_at(&[info(9, "third", 1, &x)], 10);
        b.merge_at(&[info(9, "third", 1, &y)], 20);
        a.set_own_addresses(addrs("10.5.0", 10));
        b.set_own_addresses(addrs("10.6.0", 10));
        let mut t = 100;
        let mut quiet = 0;
        for _ in 0..6 {
            t += 7; // clock ticks between rounds
            let to_b = a.info(false, &[]).members;
            let to_a = b.info(false, &[]).members;
            let changed = b.merge_at(&to_b, t) | a.merge_at(&to_a, t);
            quiet = if changed { 0 } else { quiet + 1 };
        }
        assert!(quiet >= 3, "still changing after six rounds");
        let again = [a.info(false, &[]).members, b.info(false, &[]).members];
        assert!(!b.merge_at(&again[0], t + 50));
        assert!(!a.merge_at(&again[1], t + 50));
    }
    fn addresses_of(s: &NetworkState, id: u128) -> Vec<(String, u64)> {
        s.members
            .iter()
            .find(|m| m.id.as_u128() == id)
            .unwrap()
            .addresses
            .iter()
            .map(|a| (a.addr.clone(), a.at))
            .collect()
    }

    #[test]
    fn an_address_that_worked_goes_first_and_may_evict() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        let full = addrs("10.7.0", 8);
        let refs: Vec<&str> = full.iter().map(String::as_str).collect();
        s.merge_at(&[info(5, "five", 1, &refs)], 10);
        // A known address moves to the front with the new time; nothing is lost.
        assert!(s.record_worked(Uuid::from_u128(5), "10.7.0.3:1", 50));
        let got = addresses_of(&s, 5);
        assert_eq!(got[0], ("10.7.0.3:1".to_string(), 50));
        assert_eq!(got.len(), 8);
        // A new one gets a place even in a full list: the last one goes.
        assert!(s.record_worked(Uuid::from_u128(5), "10.8.0.1:1", 60));
        let got = addresses_of(&s, 5);
        assert_eq!(got[0], ("10.8.0.1:1".to_string(), 60));
        assert_eq!(got[1], ("10.7.0.3:1".to_string(), 50));
        assert_eq!(got.len(), 8);
        assert!(!got.iter().any(|(a, _)| a == "10.7.0.7:1"), "{got:?}");
        // The same again changes nothing; unknown members and this machine are left alone.
        assert!(!s.record_worked(Uuid::from_u128(5), "10.8.0.1:1", 60));
        assert!(!s.record_worked(Uuid::from_u128(77), "10.8.0.1:1", 60));
        let own = s.machine_id;
        assert!(!s.record_worked(own, "10.8.0.1:1", 60));
        assert!(s.own().addresses.is_empty());
    }

    #[test]
    fn seen_removed_and_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        s.merge(&[info(5, "five", 1, &[])]);
        assert!(s.mark_seen(Uuid::from_u128(5), 99));
        assert!(!s.mark_seen(Uuid::from_u128(5), 99));
        assert_eq!(s.members[1].last_seen, 99);
        let own = s.machine_id;
        assert!(!s.mark_seen(own, 99));
        assert!(!s.remove_member(own), "this machine is always a member");
        assert!(s.remove_member(Uuid::from_u128(5)));
        assert!(!s.remove_member(Uuid::from_u128(5)));
        assert!(s.is_alone());
        let rev = s.own().rev;
        assert!(s.set_own_name("office".into()));
        assert_eq!((s.own().name.as_str(), s.own().rev), ("office", rev + 1));
        assert!(!s.set_own_name("office".into()));
        assert_eq!(s.member_infos(), s.info(false, &[]).members);
    }

    #[test]
    fn adopting_a_network_keeps_the_machine_and_its_record_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        s.set_own_addresses(vec!["10.0.0.9:7777".into()]);
        s.merge(&[info(5, "old friend", 1, &[])]);
        let (own, me) = (s.own().clone(), s.machine_id);
        let key = NetworkKey::generate();
        let network_id = Uuid::from_u128(77);
        // The new list holds this machine too (as the member let it in) and two others.
        let list = [
            info(1, "alpha", 4, &["10.0.0.1:7777"]),
            info(2, "beta", 2, &[]),
            info(me.as_u128(), "renamed by others", 1, &["6.6.6.6:1"]),
        ];
        assert!(s.adopt(network_id, key.clone(), &list));
        assert_eq!(s.machine_id, me);
        assert_eq!(s.network_id, network_id);
        assert!(s.key == key, "the key wasn't taken");
        assert_eq!(*s.own(), own, "this machine's record changed");
        let mut ids: Vec<u128> = s.members.iter().map(|m| m.id.as_u128()).collect();
        ids.sort_unstable();
        let mut want = vec![1, 2, me.as_u128()];
        want.sort_unstable();
        assert_eq!(ids, want, "the old network's members stayed");
    }

    #[test]
    fn a_rename_of_this_machine_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("n.toml");
        let mut s = load_or_create(&path, "alpha", "arm64").unwrap();
        assert!(s.set_own_name("office".into()));
        let rev = s.own().rev;
        save(&path, &s).unwrap();
        // The computer is still called alpha: the name stays, nothing changes.
        let again = load_or_create(&path, "alpha", "arm64").unwrap();
        assert_eq!(again.own().name, "office");
        assert_eq!(again.own().rev, rev);
        // Another build's processor type is taken (a change: the rev goes up), the name stays.
        let x64 = load_or_create(&path, "alpha", "x64").unwrap();
        assert_eq!(x64.own().name, "office");
        assert_eq!(x64.own().arch.as_deref(), Some("x64"));
        assert_eq!(x64.own().rev, rev + 1);
        assert_eq!(
            load_or_create(&path, "alpha", "x64").unwrap().own().rev,
            rev + 1
        );
    }

    fn rev_of(s: &NetworkState, id: u128) -> Option<u64> {
        s.members
            .iter()
            .find(|m| m.id.as_u128() == id)
            .map(|m| m.rev)
    }

    #[test]
    fn a_member_that_left_is_not_taken_back_from_stale_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("n.toml");
        let mut s = load_or_create(&path, "me", "x64").unwrap();
        s.merge(&[info(5, "five", 3, &["10.0.0.5:1"])]);
        // It leaves at rev 3: gone, and a change (to pass on).
        assert!(s.leave_at(Uuid::from_u128(5), 3, 100));
        assert_eq!(rev_of(&s, 5), None);
        // Again: no change, nothing to pass on.
        assert!(!s.leave_at(Uuid::from_u128(5), 3, 101));
        // Records from before it left don't bring it back, and are pointed out.
        assert!(!s.merge(&[info(5, "five", 3, &["10.0.0.5:1"])]));
        assert!(!s.merge(&[info(5, "five", 2, &["10.0.0.9:1"])]));
        assert_eq!(rev_of(&s, 5), None);
        assert_eq!(
            s.stale_left(&[info(5, "five", 2, &[]), info(6, "six", 1, &[])]),
            [(Uuid::from_u128(5), 3)]
        );
        // It sticks across a save and load.
        save(&path, &s).unwrap();
        let mut s = load_or_create(&path, "me", "x64").unwrap();
        assert_eq!(s.left.len(), 1);
        assert!(!s.merge(&[info(5, "five", 3, &[])]));
        // Its own newer record (it came back through a join elsewhere) is taken.
        assert!(s.merge(&[info(5, "five again", 4, &[])]));
        assert_eq!(rev_of(&s, 5), Some(4));
        assert!(s.left.is_empty());
        assert!(s.stale_left(&[info(5, "five", 2, &[])]).is_empty());
        // A leaving older than what is known now is stale: ignored.
        assert!(!s.leave_at(Uuid::from_u128(5), 3, 102));
        assert_eq!(rev_of(&s, 5), Some(4));
        // A leaving without a rev takes the known one.
        assert!(s.leave_at(Uuid::from_u128(5), 0, 103));
        assert_eq!(s.left[0].rev, 4);
        // A leaving of a member never heard of is kept too (a stale list may name it later).
        assert!(s.leave_at(Uuid::from_u128(7), 2, 104));
        assert!(!s.merge(&[info(7, "seven", 2, &[])]));
        // Never this machine.
        let own = s.machine_id;
        assert!(!s.leave_at(own, 99, 105));
        assert_eq!(s.own().name, "me");
        // At most 64 are kept, the oldest go.
        for i in 0..100u128 {
            s.leave_at(Uuid::from_u128(1000 + i), 1, 200 + i as u64);
        }
        assert_eq!(s.left.len(), 64);
        assert!(s.left.iter().all(|l| l.id.as_u128() >= 1036));
    }

    #[test]
    fn a_reset_starts_a_network_of_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        s.set_own_addresses(vec!["10.0.0.9:7777".into()]);
        s.merge(&[info(5, "five", 1, &[])]);
        s.leave_at(Uuid::from_u128(6), 1, 10);
        let before = s.clone();
        assert!(s.reset());
        assert_eq!(s.machine_id, before.machine_id);
        assert_ne!(s.network_id, before.network_id);
        assert!(s.key != before.key, "the key stayed");
        assert!(s.is_alone());
        assert!(s.left.is_empty());
        let own = s.own();
        assert_eq!(own.name, before.own().name);
        assert_eq!(own.addresses, before.own().addresses);
        assert_eq!(own.rev, before.own().rev + 1);
    }

    #[test]
    fn an_admission_replaces_a_listed_record_and_ends_a_leaving() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        s.merge(&[info(5, "old name", 6, &["10.0.0.5:1"])]);
        // Listed: the record is the asking machine's now, at a rev no stale copy beats.
        assert!(s.admit(&info(5, "new name", 1, &["10.0.0.50:1"])));
        let m = s.members.iter().find(|m| m.id.as_u128() == 5).unwrap();
        assert_eq!(m.name, "new name");
        assert_eq!(m.rev, 6);
        assert_eq!(m.addresses[0].addr, "10.0.0.50:1");
        // A copy from before (as other members still have it) doesn't undo it.
        s.merge(&[info(5, "old name", 6, &["10.0.0.5:1"])]);
        let m = s.members.iter().find(|m| m.id.as_u128() == 5).unwrap();
        assert_eq!(m.name, "new name");
        // One that left here comes back by admission.
        s.leave_at(Uuid::from_u128(7), 4, 10);
        assert!(s.admit(&info(7, "seven", 1, &[])));
        assert_eq!(rev_of(&s, 7), Some(1));
        assert!(s.left.is_empty());
        // Never this machine's own record.
        let own = s.machine_id.as_u128();
        assert!(!s.admit(&info(own, "hijack", 99, &[])));
        assert_eq!(s.own().name, "me");
    }

    #[test]
    fn adopting_a_network_forgets_who_left_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        s.leave_at(Uuid::from_u128(5), 4, 10);
        s.adopt(
            Uuid::from_u128(77),
            NetworkKey::generate(),
            &[info(5, "five", 1, &[])],
        );
        assert!(s.left.is_empty());
        assert_eq!(rev_of(&s, 5), Some(1));
    }

    #[test]
    fn what_comes_from_a_network_before_is_not_taken() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        s.merge(&[info(5, "five", 1, &[])]);
        let old = s.network_id;
        s.reset();
        // A list or a leaving that a link of the old network still carries changes nothing.
        assert!(!s.merge_in(old, &[info(5, "five", 2, &[]), info(6, "six", 1, &[])]));
        assert!(!s.leave_in(old, Uuid::from_u128(7), 3));
        assert!(s.is_alone());
        assert!(s.left.is_empty());
        // From this network it is taken.
        let now = s.network_id;
        assert!(s.merge_in(now, &[info(6, "six", 1, &[])]));
        assert!(s.leave_in(now, Uuid::from_u128(6), 1));
        assert!(s.is_alone());
    }

    #[test]
    fn a_machine_that_had_members_remembers_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("n.toml");
        let mut s = load_or_create(&path, "me", "x64").unwrap();
        assert!(!s.was_member, "a new machine was never a member");
        // Its own addresses or name are no members.
        s.set_own_addresses(vec!["10.0.0.1:1".into()]);
        s.set_own_name("office".into());
        assert!(!s.was_member);
        save(&path, &s).unwrap();
        assert!(!load_or_create(&path, "me", "x64").unwrap().was_member);
        // Another member: it is one, and stays one through a reset and a restart.
        s.merge(&[info(5, "five", 1, &[])]);
        assert!(s.was_member);
        s.reset();
        assert!(s.is_alone());
        assert!(s.was_member, "the reset forgot it");
        save(&path, &s).unwrap();
        assert!(load_or_create(&path, "me", "x64").unwrap().was_member);
        // Joining (adopt) and letting one in (admit) count too.
        let mut joined = load_or_create(&dir.path().join("j.toml"), "j", "x64").unwrap();
        joined.adopt(
            Uuid::new_v4(),
            NetworkKey::generate(),
            &[info(5, "five", 1, &[])],
        );
        assert!(joined.was_member);
        let mut holder = load_or_create(&dir.path().join("h.toml"), "h", "x64").unwrap();
        holder.admit(&info(6, "six", 1, &[]));
        assert!(holder.was_member);
        // A file from before the flag that lists other members was a member's.
        let old = dir.path().join("old.toml");
        let mut before = load_or_create(&old, "o", "x64").unwrap();
        before.merge(&[info(8, "eight", 1, &[])]);
        before.was_member = false;
        save(&old, &before).unwrap();
        assert!(load_or_create(&old, "o", "x64").unwrap().was_member);
    }

    #[test]
    fn a_specific_listen_ip_is_the_only_own_address() {
        let file = PathBuf::from("unused.toml");
        let vpn = NetworkConfig::for_listen(file.clone(), "10.8.0.5:47123".parse().unwrap());
        assert_eq!(vpn.port, 47123);
        assert_eq!(vpn.addresses, Some(vec!["10.8.0.5:47123".to_owned()]));
        let v6 = NetworkConfig::for_listen(file.clone(), "[fd00::5]:47123".parse().unwrap());
        assert_eq!(v6.addresses, Some(vec!["[fd00::5]:47123".to_owned()]));
        // Every interface: the system's addresses.
        for any in ["0.0.0.0:47123", "[::]:47123"] {
            let all = NetworkConfig::for_listen(file.clone(), any.parse().unwrap());
            assert_eq!(all.addresses, None, "{any}");
            assert_eq!(all.port, 47123);
        }
    }

    #[test]
    fn own_addresses_put_private_ipv4_first_in_a_stable_order() {
        let ips: Vec<IpAddr> = [
            "fd00::1",
            "2001:db8::5",
            "8.8.8.8",
            "192.168.1.5",
            "100.64.0.5",
            "172.20.0.1",
            "10.0.0.2",
            "100.128.0.1",
            "172.32.0.1",
        ]
        .iter()
        .map(|a| a.parse().unwrap())
        .collect();
        let want: Vec<String> = [
            // Private (RFC 1918) and CGNAT (100.64/10) IPv4, by address.
            "10.0.0.2:1",
            "100.64.0.5:1",
            "172.20.0.1:1",
            "192.168.1.5:1",
            // Other IPv4.
            "8.8.8.8:1",
            "100.128.0.1:1",
            "172.32.0.1:1",
            // IPv6 last.
            "[2001:db8::5]:1",
            "[fd00::1]:1",
        ]
        .iter()
        .map(|a| (*a).to_owned())
        .collect();
        assert_eq!(ordered_addresses(ips.clone(), 1), want);
        // Whatever order the system lists them in (and with repeats).
        let mut shuffled = ips.clone();
        shuffled.reverse();
        shuffled.push(ips[3]);
        shuffled.rotate_left(4);
        assert_eq!(ordered_addresses(shuffled, 1), want);
        // So the 8 kept are the same ones every time, and the own rev doesn't move.
        let dir = tempfile::tempdir().unwrap();
        let mut s = load_or_create(&dir.path().join("n.toml"), "me", "x64").unwrap();
        assert!(s.set_own_addresses(ordered_addresses(ips.clone(), 1)));
        let rev = s.own().rev;
        let mut again = ips;
        again.swap(0, 8);
        assert!(!s.set_own_addresses(ordered_addresses(again, 1)));
        assert_eq!(s.own().rev, rev);
        assert!(s.own().addresses.iter().all(|a| a.addr != "[fd00::1]:1"));
    }

    #[test]
    fn local_addresses_have_the_port_and_no_loopback() {
        for a in local_addresses(4321) {
            let sa: SocketAddr = a.parse().unwrap();
            assert_eq!(sa.port(), 4321);
            assert!(!sa.ip().is_loopback());
        }
    }
}
