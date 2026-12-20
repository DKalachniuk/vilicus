//! A LAN address can change after a restart (DHCP). The web UI is pinned to one `IP:PORT`, so
//! when that IPv4 address is on no adapter any more and exactly one address of this computer is
//! in the same subnet, the background part moves the web UI there after a grace period, taking
//! the pairing card, the enrolled phones and the known gateways along.

use anyhow::{Context, Result};
use std::{
    collections::BTreeSet,
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    time::{Duration, Instant},
};

/// How long the same replacement must be seen before the web UI moves to it: a slow DHCP at
/// logon or a short blip doesn't move it.
pub const GRACE: Duration = Duration::from_secs(30);

/// This computer's addresses, with the netmask of each IPv4 one.
pub type Adapters = Vec<(IpAddr, Option<Ipv4Addr>)>;

pub fn adapters() -> Adapters {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|iface| match iface.addr {
            if_addrs::IfAddr::V4(v4) => (IpAddr::V4(v4.ip), Some(v4.netmask)),
            if_addrs::IfAddr::V6(v6) => (IpAddr::V6(v6.ip), None),
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Located {
    /// The saved address is on this computer (or is loopback).
    Here,
    /// It is gone and there is no single replacement.
    Gone,
    /// It is gone and this is the one address of this computer in its subnet.
    Moved(SocketAddr),
}

pub fn locate(saved: SocketAddr, adapters: &[(IpAddr, Option<Ipv4Addr>)]) -> Located {
    if saved.ip().is_loopback() || adapters.iter().any(|(ip, _)| *ip == saved.ip()) {
        return Located::Here;
    }
    let IpAddr::V4(old) = saved.ip() else {
        return Located::Gone;
    };
    let same: BTreeSet<Ipv4Addr> = adapters
        .iter()
        .filter_map(|(ip, mask)| match (ip, mask) {
            (IpAddr::V4(ip), Some(mask))
                if !ip.is_loopback()
                    && !ip.is_link_local()
                    && !ip.is_unspecified()
                    && u32::from(*mask) != 0
                    && u32::from(*ip) & u32::from(*mask) == u32::from(old) & u32::from(*mask) =>
            {
                Some(*ip)
            }
            _ => None,
        })
        .collect();
    match (same.first(), same.len()) {
        (Some(ip), 1) => Located::Moved(SocketAddr::new(IpAddr::V4(*ip), saved.port())),
        _ => Located::Gone,
    }
}

/// Waits out [`GRACE`] for one replacement before naming it.
#[derive(Default)]
pub struct Follow {
    pending: Option<(SocketAddr, Instant)>,
}

impl Follow {
    pub fn observe(&mut self, located: &Located, now: Instant) -> Option<SocketAddr> {
        let Located::Moved(new) = located else {
            self.pending = None;
            return None;
        };
        match self.pending {
            Some((seen, since)) if seen == *new => {
                (now.duration_since(since) >= GRACE).then(|| {
                    self.pending = None;
                    *new
                })
            }
            _ => {
                self.pending = Some((*new, now));
                None
            }
        }
    }
}

/// Copies the old address's pairing state to the new one so the pairing code, the enrolled
/// phones and failover through other gateways keep working. A card the new address already
/// has is kept: phones bookmarked at that address paired with it. The card goes last, so a
/// copy cut short is redone next time.
pub fn carry_over(state: &Path, old: SocketAddr, new: SocketAddr) -> Result<()> {
    let new_card = state.join(crate::card_name(new));
    let old_card = state.join(crate::card_name(old));
    if new_card.exists() || !old_card.exists() {
        return Ok(());
    }
    for (from, to) in crate::roaming::Roaming::files(state, old)
        .into_iter()
        .zip(crate::roaming::Roaming::files(state, new))
        .chain([(old_card, new_card)])
    {
        match fs::read(&from) {
            Ok(bytes) => {
                let mut tmp = tempfile::NamedTempFile::new_in(state)?;
                std::io::Write::write_all(&mut tmp, &bytes)?;
                tmp.as_file().sync_all()?;
                tmp.persist(&to)
                    .with_context(|| format!("Saving {}", to.display()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("Reading {}", from.display())),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(ip: &str, mask: &str) -> (IpAddr, Option<Ipv4Addr>) {
        (ip.parse().unwrap(), Some(mask.parse().unwrap()))
    }

    const MASK: &str = "255.255.255.0";

    #[test]
    fn a_saved_address_still_on_an_adapter_stays() {
        let saved = "192.168.1.20:7780".parse().unwrap();
        let adapters = [v4("192.168.1.20", MASK), v4("192.168.1.21", MASK)];
        assert_eq!(locate(saved, &adapters), Located::Here);
        assert_eq!(
            locate("127.0.0.1:7780".parse().unwrap(), &[]),
            Located::Here
        );
    }

    #[test]
    fn a_gone_address_moves_to_the_one_address_in_its_subnet() {
        let saved = "192.168.1.20:7780".parse().unwrap();
        let adapters = [
            v4("127.0.0.1", "255.0.0.0"),
            v4("192.168.1.35", MASK),
            v4("192.168.1.35", MASK),
            v4("10.8.0.4", MASK),
            v4("169.254.3.3", "255.255.0.0"),
            ("fe80::1".parse().unwrap(), None),
        ];
        assert_eq!(
            locate(saved, &adapters),
            Located::Moved("192.168.1.35:7780".parse().unwrap())
        );
    }

    #[test]
    fn no_move_to_another_network_or_between_two_choices() {
        let saved = "192.168.1.20:7780".parse().unwrap();
        assert_eq!(locate(saved, &[v4("10.8.0.4", MASK)]), Located::Gone);
        assert_eq!(locate(saved, &[]), Located::Gone);
        let two = [v4("192.168.1.35", MASK), v4("192.168.1.36", MASK)];
        assert_eq!(locate(saved, &two), Located::Gone);
        let ipv6 = "[fd00::20]:7780".parse().unwrap();
        assert_eq!(
            locate(ipv6, &[("fd00::21".parse().unwrap(), None)]),
            Located::Gone
        );
    }

    #[test]
    fn the_same_replacement_must_last_the_grace_period() {
        let start = Instant::now();
        let a = Located::Moved("192.168.1.35:7780".parse().unwrap());
        let b = Located::Moved("192.168.1.36:7780".parse().unwrap());
        let mut follow = Follow::default();
        assert_eq!(follow.observe(&a, start), None);
        assert_eq!(follow.observe(&a, start + GRACE / 2), None);
        // A different replacement, or the old address back, starts over.
        assert_eq!(follow.observe(&b, start + GRACE), None);
        assert_eq!(follow.observe(&Located::Here, start + GRACE), None);
        assert_eq!(follow.observe(&a, start + GRACE * 2), None);
        assert_eq!(
            follow.observe(&a, start + GRACE * 3),
            Some("192.168.1.35:7780".parse().unwrap())
        );
    }

    #[test]
    fn pairing_state_is_carried_over_but_never_over_an_existing_card() {
        let state = tempfile::tempdir().unwrap();
        let old: SocketAddr = "192.168.1.20:7780".parse().unwrap();
        let new: SocketAddr = "192.168.1.35:7780".parse().unwrap();
        let other: SocketAddr = "192.168.1.36:7780".parse().unwrap();
        let [devices, peers] = crate::roaming::Roaming::files(state.path(), old);
        fs::write(&devices, "devices").unwrap();
        fs::write(&peers, "peers").unwrap();
        fs::write(state.path().join(crate::card_name(old)), "card").unwrap();

        carry_over(state.path(), old, new).unwrap();
        let [devices, peers] = crate::roaming::Roaming::files(state.path(), new);
        assert_eq!(fs::read_to_string(devices).unwrap(), "devices");
        assert_eq!(fs::read_to_string(peers).unwrap(), "peers");
        let card = state.path().join(crate::card_name(new));
        assert_eq!(fs::read_to_string(&card).unwrap(), "card");

        fs::write(&card, "its own card").unwrap();
        fs::write(state.path().join(crate::card_name(old)), "newer card").unwrap();
        carry_over(state.path(), old, new).unwrap();
        assert_eq!(fs::read_to_string(&card).unwrap(), "its own card");

        // Nothing to carry: nothing is written.
        carry_over(state.path(), other, "192.168.1.37:7780".parse().unwrap()).unwrap();
        assert!(
            !state
                .path()
                .join(crate::card_name("192.168.1.37:7780".parse().unwrap()))
                .exists()
        );
    }
}
