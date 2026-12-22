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

/// Moves the old address's pairing state to the new one so the pairing code, the enrolled
/// phones and failover through other gateways keep working. A card of its own that the new
/// address already has is kept: phones bookmarked at that address paired with it. The card is
/// copied last, so a move cut short is redone next time. Nothing stays behind at the old
/// address: should it come back, a card left there would undo a reset made since.
pub fn carry_over(state: &Path, old: SocketAddr, new: SocketAddr) -> Result<()> {
    let new_card = state.join(crate::card_name(new));
    let old_card = state.join(crate::card_name(old));
    let code = |card: &Path| {
        let html = fs::read_to_string(card).ok()?;
        crate::pairing::card_code(&html).map(str::to_owned)
    };
    // The same code on both is an earlier copy, not a card of its own.
    let own_card =
        new_card.exists() && (code(&new_card).is_none() || code(&new_card) != code(&old_card));
    if own_card || !old_card.exists() {
        return Ok(());
    }
    let old_files = crate::roaming::Roaming::files(state, old);
    for (from, to) in old_files
        .iter()
        .cloned()
        .zip(crate::roaming::Roaming::files(state, new))
        .chain([(old_card.clone(), new_card)])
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
    // The card first: without it the rest grants nothing.
    for file in [old_card].into_iter().chain(old_files) {
        match fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("Removing {}", file.display()));
            }
            _ => {}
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

    #[test]
    fn a_phone_reset_at_the_new_address_lasts_when_the_old_one_comes_back() {
        use crate::{card_name, pairing::load_or_create_card, roaming::Roaming};
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let a: SocketAddr = "192.168.1.20:7780".parse().unwrap();
        let b: SocketAddr = "192.168.1.21:7780".parse().unwrap();
        let card = |at: SocketAddr| {
            let origin = crate::origin::Origins {
                direct: crate::origin::direct(at),
                named: None,
            };
            load_or_create_card(&state.join(card_name(at)), &origin, "fingerprint").unwrap()
        };
        let load = |at, code: &str| Roaming::load(state, state, at, code, None).unwrap();
        let phone = |n: u8| {
            base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                [&[4u8][..], &[n; 64]].concat(),
            )
        };
        let paired = |at: SocketAddr, code: &str, key: &str| {
            load(at, code).paired(&format!("https://{at}"), key)
        };

        let original = card(a);
        load(a, &original).enroll(&phone(1)).unwrap();
        carry_over(state, a, b).unwrap();
        assert_eq!(card(b), original);
        load(b, &original).enroll(&phone(2)).unwrap();
        // Back to the first address: a phone paired in between stays paired.
        carry_over(state, b, a).unwrap();
        assert_eq!(card(a), original);
        assert!(paired(a, &original, &phone(1)) && paired(a, &original, &phone(2)));

        carry_over(state, a, b).unwrap();
        // The documented reset of all phones.
        fs::remove_file(state.join(card_name(b))).unwrap();
        let fresh = card(b);
        assert_ne!(fresh, original);
        carry_over(state, b, a).unwrap();
        assert_eq!(card(a), fresh);
        assert!(!paired(a, &fresh, &phone(1)));
    }
}
