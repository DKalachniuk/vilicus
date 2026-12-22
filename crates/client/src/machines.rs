//! Which machines a window (or `vilicus mcp`) connects to: this computer's own first, then the
//! members of its network, then the extra machines; and what changing that list takes. Both
//! keep their client's list with one [`MachineList`], so they always show the same machines.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use vilicus_protocol::DEFAULT_PORT;

use crate::{Client, MachineConfig, NetworkInfo, NetworkKey, RelayVia, Uuid};

/// What a client's machine list is made from, and the rule that keeps it: the window and
/// `vilicus mcp` each hold one.
#[derive(Clone, Debug, Default)]
pub struct MachineList {
    /// This computer's own machine (always machine 0).
    pub local: MachineConfig,
    /// The machines of `machines.toml` besides this computer.
    pub extras: Vec<MachineConfig>,
    /// The network as this computer's background part last told it; kept across a new client,
    /// so the list doesn't flicker.
    pub network: Option<NetworkInfo>,
    /// The machine id last seen at each address that was connected to.
    pub ids: HashMap<String, Uuid>,
}

impl MachineList {
    pub fn new(local: MachineConfig, extras: Vec<MachineConfig>) -> MachineList {
        MachineList {
            local,
            extras,
            ..MachineList::default()
        }
    }

    /// The machines to connect to now (see [`desired_machines`]).
    pub fn desired(&self) -> Vec<MachineConfig> {
        desired_machines(&self.local, self.network.as_ref(), &self.extras, &self.ids)
    }

    /// Learns the network (from machine 0, this computer's own background part) and the
    /// machine ids from `client`'s machines, then makes the client's list the one the network
    /// asks for: renames and moved addresses are applied to the machines as they are
    /// (`Client::update_machine`); when other machines are asked for, the list for a new client.
    pub fn sync(&mut self, client: &Client) -> Option<Vec<MachineConfig>> {
        let mut current = Vec::new();
        for m in 0..client.machine_count() {
            let s = client.lock(m);
            if let Some(id) = s.machine_id {
                self.ids.insert(s.config.address.clone(), id);
            }
            if m == 0
                && let Some(network) = &s.network
                && self.network.as_ref() != Some(network)
            {
                self.network = Some(network.clone());
            }
            current.push(s.config.clone());
        }
        let desired = self.desired();
        match change(&current, &desired) {
            Change::None => None,
            Change::Update => {
                for (m, d) in desired.iter().enumerate() {
                    let mut addresses: Vec<String> = Some(d.address.clone())
                        .filter(|a| !a.is_empty())
                        .into_iter()
                        .collect();
                    addresses.extend(d.addresses.iter().cloned());
                    client.update_machine(m, d.name.clone(), addresses);
                }
                None
            }
            Change::Rebuild => Some(desired),
        }
    }
}

/// Whether `address` (`host:port`) is this PC: localhost or a loopback IP address.
pub fn is_loopback(address: &str) -> bool {
    let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// This computer's own machine, always machine 0 of the list, named `name`, with the token of
/// its background part (`helper.toml`'s). It is reached at the background part's `listen`
/// address when that is a specific IP (a VPN address, where loopback may not reach), else over
/// loopback on its port (7777 by default).
pub fn local_machine(listen: Option<&str>, token: String, name: String) -> MachineConfig {
    let listen = listen.and_then(|l| l.parse::<SocketAddr>().ok());
    let address = match listen {
        Some(a) if !a.ip().is_unspecified() => a,
        _ => SocketAddr::from((
            Ipv4Addr::LOCALHOST,
            listen.map_or(DEFAULT_PORT, |a| a.port()),
        )),
    };
    MachineConfig {
        name,
        address: address.to_string(),
        token,
        this_computer: true,
        ..Default::default()
    }
}

/// The machines the window should connect to: this computer's own first (named from its member
/// record once the network is known, otherwise as configured), then every other member of the
/// network (`key` from `network.key`, `address` its newest address, `addresses` the rest, `id`,
/// `name`, and `relay` this computer's own background part), then the `machines.toml` extras
/// that are not members: an extra is one when the machine id last seen at its address (`ids`)
/// is a member, or when its address is one a member is known at (`same_address`; after a
/// restart a member refuses the old entry's token without saying who it is). Without the key
/// (`network.key` missing) no member is listed.
pub fn desired_machines(
    local: &MachineConfig,
    network: Option<&NetworkInfo>,
    extras: &[MachineConfig],
    ids: &HashMap<String, Uuid>,
) -> Vec<MachineConfig> {
    let mut first = local.clone();
    let mut list = Vec::new();
    let mut member_ids = Vec::new();
    let mut member_addresses: Vec<&str> = Vec::new();
    if let Some(net) = network {
        if let Some(me) = net.members.iter().find(|m| m.id == net.machine_id) {
            first.name = me.name.clone();
        }
        member_ids = net.members.iter().map(|m| m.id).collect();
        member_addresses = net
            .members
            .iter()
            .flat_map(|m| m.addresses.iter().map(String::as_str))
            .collect();
        let key = net.key.as_deref().and_then(NetworkKey::from_hex);
        if let Some(key) = key {
            for m in net.members.iter().filter(|m| m.id != net.machine_id) {
                let mut addresses = m.addresses.iter().cloned();
                list.push(MachineConfig {
                    name: m.name.clone(),
                    address: addresses.next().unwrap_or_default(),
                    token: String::new(),
                    key: Some(key.clone()),
                    addresses: addresses.collect(),
                    id: Some(m.id),
                    relay: Some(RelayVia {
                        address: local.address.clone(),
                        token: local.token.clone(),
                    }),
                    this_computer: false,
                });
            }
        }
    }
    list.insert(0, first);
    list.extend(
        extras
            .iter()
            .filter(|e| !is_loopback(&e.address))
            .filter(|e| {
                !ids.get(&e.address)
                    .is_some_and(|id| member_ids.contains(id))
            })
            .filter(|e| !member_addresses.iter().any(|a| same_address(a, &e.address)))
            .cloned(),
    );
    list
}

/// Whether two `host:port` addresses are the same machine's: the same port and host, with IP
/// addresses compared as addresses (an IPv4-mapped IPv6 one is its IPv4), host names without
/// regard to case, and `localhost` taken as `127.0.0.1`.
pub fn same_address(a: &str, b: &str) -> bool {
    normal_address(a) == normal_address(b)
}

/// `address` (`host:port`) in the one spelling `same_address` compares.
fn normal_address(address: &str) -> String {
    let address = address.trim();
    if let Ok(sa) = address.parse::<SocketAddr>() {
        return SocketAddr::new(sa.ip().to_canonical(), sa.port()).to_string();
    }
    let (host, port) = address.rsplit_once(':').unwrap_or((address, ""));
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1".to_owned()
    } else {
        host.to_ascii_lowercase()
    };
    format!("{host}:{port}")
}

/// What changing the machine list takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The same machines.
    None,
    /// The same machines under other names or addresses: `Client::update_machine`.
    Update,
    /// Other machines (or another key): a new `Client`.
    Rebuild,
}

/// How the machines `current` run differ from `desired`.
pub fn change(current: &[MachineConfig], desired: &[MachineConfig]) -> Change {
    // A machine is its id (a member) or its address; the order is the machine numbering.
    let key = |c: &MachineConfig| {
        (
            c.id,
            if c.id.is_some() {
                None
            } else {
                Some(c.address.clone())
            },
        )
    };
    if current.len() != desired.len() || current.iter().map(key).ne(desired.iter().map(key)) {
        return Change::Rebuild;
    }
    // What `update_machine` can't change.
    if current
        .iter()
        .zip(desired)
        .any(|(a, b)| (&a.token, &a.key, &a.relay) != (&b.token, &b.key, &b.relay))
    {
        return Change::Rebuild;
    }
    let moved = current
        .iter()
        .zip(desired)
        .any(|(a, b)| (&a.name, &a.address, &a.addresses) != (&b.name, &b.address, &b.addresses));
    if moved { Change::Update } else { Change::None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemberInfo;

    fn config(name: &str, address: &str) -> MachineConfig {
        MachineConfig {
            name: name.into(),
            address: address.into(),
            token: "tok".into(),
            ..Default::default()
        }
    }

    fn member(n: u128, name: &str, addresses: &[&str]) -> MemberInfo {
        MemberInfo {
            id: Uuid::from_u128(n),
            name: name.into(),
            arch: None,
            addresses: addresses.iter().map(|a| (*a).to_owned()).collect(),
            rev: 1,
        }
    }

    fn network(key: Option<&NetworkKey>, members: Vec<MemberInfo>) -> NetworkInfo {
        NetworkInfo {
            machine_id: Uuid::from_u128(1),
            network_id: Uuid::from_u128(100),
            key: key.map(NetworkKey::to_hex),
            members,
            online: Vec::new(),
        }
    }

    #[test]
    fn the_local_machine_uses_loopback_unless_listen_is_a_specific_ip() {
        let local = local_machine(None, String::new(), "PC".into());
        assert_eq!(local.address, "127.0.0.1:7777");
        assert_eq!(local.token, "");
        assert_eq!(local.name, "PC");
        assert!(local.key.is_none() && local.id.is_none() && local.relay.is_none());
        for (listen, want) in [
            ("0.0.0.0:7000", "127.0.0.1:7000"),
            ("[::]:7001", "127.0.0.1:7001"),
            ("100.64.0.5:7777", "100.64.0.5:7777"),
            ("127.0.0.1:7002", "127.0.0.1:7002"),
            ("[fd00::5]:7003", "[fd00::5]:7003"),
            ("nonsense", "127.0.0.1:7777"),
        ] {
            let local = local_machine(Some(listen), "abc".into(), "PC".into());
            assert_eq!(local.address, want, "{listen}");
            assert_eq!(local.token, "abc");
            assert!(local.this_computer, "{listen}");
        }
    }

    #[test]
    fn only_loopback_addresses_are_this_computer() {
        for (address, local) in [
            ("127.0.0.1:7777", true),
            ("localhost:7777", true),
            ("LocalHost:7000", true),
            ("[::1]:7777", true),
            ("127.0.0.2:7777", true),
            ("10.0.0.1:7777", false),
            ("100.64.0.5:7777", false),
            ("localhost.example.com:7777", false),
            ("[::2]:7777", false),
        ] {
            assert_eq!(is_loopback(address), local, "{address}");
        }
    }

    #[test]
    fn desired_machines_puts_the_local_machine_first_and_dedups_extras() {
        let key = NetworkKey::generate();
        let local = config("PC", "127.0.0.1:7777");
        let net = network(
            Some(&key),
            vec![
                member(1, "Laptop", &["100.64.0.1:7777"]),
                member(2, "Office", &["10.0.0.3:7777", "192.168.1.20:7777"]),
                member(3, "Far", &[]),
            ],
        );
        let extras = [
            config("Office again", "100.64.0.2:7777"),
            config("Other", "10.0.0.9:7777"),
            config("Loop", "127.0.0.1:7000"),
        ];
        let ids = HashMap::from([
            ("100.64.0.2:7777".to_owned(), Uuid::from_u128(2)),
            ("10.0.0.9:7777".to_owned(), Uuid::from_u128(77)),
        ]);
        let list = desired_machines(&local, Some(&net), &extras, &ids);
        assert!(list[1..].iter().all(|c| !c.this_computer));
        let names: Vec<_> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Laptop", "Office", "Far", "Other"]);
        // The local machine keeps its address and token, and has no key or id (it is reached
        // by its token, over loopback).
        assert_eq!(list[0].address, "127.0.0.1:7777");
        assert_eq!(list[0].token, "tok");
        assert!(list[0].key.is_none() && list[0].id.is_none() && list[0].relay.is_none());
        // Members: the key, the newest address first, the id and the relay.
        let office = &list[1];
        assert_eq!(office.key.as_ref(), Some(&key));
        assert_eq!(office.address, "10.0.0.3:7777");
        assert_eq!(office.addresses, ["192.168.1.20:7777"]);
        assert_eq!(office.id, Some(Uuid::from_u128(2)));
        assert_eq!(
            office.relay,
            Some(RelayVia {
                address: "127.0.0.1:7777".into(),
                token: "tok".into()
            })
        );
        assert_eq!(list[2].address, "", "no address: only the relay");
        // An extra keeps no key and no id.
        assert!(list[3].key.is_none() && list[3].id.is_none() && list[3].relay.is_none());
    }

    #[test]
    fn an_extra_at_a_members_address_is_that_member_even_after_a_restart() {
        let key = NetworkKey::generate();
        let local = config("PC", "127.0.0.1:7777");
        let net = network(
            Some(&key),
            vec![
                member(1, "PC", &["192.168.1.10:7777"]),
                member(2, "Office", &["10.0.0.3:7777", "192.168.1.20:7777"]),
            ],
        );
        // After a restart no machine id is known for any address yet: a member refuses the
        // old entry's token without saying who it is.
        let ids = HashMap::new();
        let extras = [
            config("Office (old entry)", "192.168.1.20:7777"),
            config("Office, mapped", "[::ffff:10.0.0.3]:7777"),
            config("PC by its LAN address", "192.168.1.10:7777"),
            config("Other", "10.0.0.9:7777"),
            config("Office, another port", "10.0.0.3:7000"),
        ];
        let names: Vec<String> = desired_machines(&local, Some(&net), &extras, &ids)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, ["PC", "Office", "Other", "Office, another port"]);
        // Without the key no member is listed, and neither is an extra at a member's address.
        let keyless = network(None, net.members.clone());
        let names: Vec<String> = desired_machines(&local, Some(&keyless), &extras, &ids)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, ["PC", "Other", "Office, another port"]);
    }

    #[test]
    fn addresses_compare_as_host_and_port() {
        let same = |a: &str, b: &str| same_address(a, b);
        assert!(same("10.0.0.3:7777", "10.0.0.3:7777"));
        assert!(same("[::ffff:10.0.0.3]:7777", "10.0.0.3:7777"));
        assert!(same("localhost:7777", "127.0.0.1:7777"));
        assert!(same("LocalHost:7777", "[::ffff:127.0.0.1]:7777"));
        assert!(same("Office-PC:7777", "office-pc:7777"));
        assert!(same(" 10.0.0.3:7777 ", "10.0.0.3:7777"));
        assert!(!same("10.0.0.3:7777", "10.0.0.3:7000"));
        assert!(!same("10.0.0.3:7777", "10.0.0.4:7777"));
        assert!(!same("office:7777", "office.example.com:7777"));
    }

    #[test]
    fn desired_machines_without_a_network_or_its_key_lists_only_this_computer_and_extras() {
        let local = config("PC", "127.0.0.1:7777");
        let extras = [config("Box", "10.0.0.9:7777")];
        let ids = HashMap::new();
        let names = |list: Vec<MachineConfig>| -> Vec<String> {
            list.into_iter().map(|c| c.name).collect()
        };
        assert_eq!(
            names(desired_machines(&local, None, &extras, &ids)),
            ["PC", "Box"]
        );
        let net = network(
            None,
            vec![member(1, "Laptop", &[]), member(2, "Other", &[])],
        );
        // Without the key the members can't be reached; the local machine still shows its
        // name.
        assert_eq!(
            names(desired_machines(&local, Some(&net), &extras, &ids)),
            ["Laptop", "Box"]
        );
    }

    #[test]
    fn the_machine_list_follows_this_computers_network() {
        // Dead loopback ports only: nothing is reached, and no state below is overwritten.
        let key = NetworkKey::generate();
        let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(|| {});
        let mut list = MachineList::new(config("PC", "127.0.0.1:1"), Vec::new());
        let client = Client::new(list.desired(), wake.clone());
        assert_eq!(list.sync(&client), None, "nothing learned yet");

        // This computer's background part tells the network: a new client with the members.
        let net = network(
            Some(&key),
            vec![member(1, "PC", &[]), member(2, "Office", &["127.0.0.1:2"])],
        );
        client.lock(0).network = Some(net.clone());
        let rebuilt = list.sync(&client).expect("a new list");
        let names: Vec<&str> = rebuilt.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["PC", "Office"]);
        assert_eq!(list.network.as_ref(), Some(&net));
        let client = Client::new(rebuilt, wake);
        // Its machine 0 hasn't told the network yet: the one learned stays.
        assert_eq!(list.sync(&client), None);

        // A rename is applied to the client as it is, and the machine ids are learned.
        let mut renamed = net.clone();
        renamed.members[1].name = "Office PC".into();
        client.lock(0).network = Some(renamed);
        client.lock(1).machine_id = Some(Uuid::from_u128(2));
        assert_eq!(list.sync(&client), None);
        assert_eq!(client.lock(1).config.name, "Office PC");
        assert_eq!(list.ids.get("127.0.0.1:2"), Some(&Uuid::from_u128(2)));
    }

    #[test]
    fn a_membership_change_rebuilds_and_a_rename_does_not() {
        let key = NetworkKey::generate();
        let local = config("PC", "127.0.0.1:7777");
        let net = network(
            Some(&key),
            vec![
                member(1, "PC", &[]),
                member(2, "Office", &["10.0.0.3:7777"]),
            ],
        );
        let ids = HashMap::new();
        let now = desired_machines(&local, Some(&net), &[], &ids);
        assert_eq!(change(&now, &now), Change::None);

        // A rename, and a new address: no new connections.
        let mut renamed = net.clone();
        renamed.members[0].name = "Desk".into();
        renamed.members[1].name = "Office PC".into();
        renamed.members[1].addresses = vec!["10.0.1.3:7777".into(), "10.0.0.3:7777".into()];
        let next = desired_machines(&local, Some(&renamed), &[], &ids);
        assert_eq!(next[0].name, "Desk");
        assert_eq!(change(&now, &next), Change::Update);

        // A member joined or left, or an extra appeared: a new client.
        let mut more = net.clone();
        more.members.push(member(3, "Third", &[]));
        assert_eq!(
            change(&now, &desired_machines(&local, Some(&more), &[], &ids)),
            Change::Rebuild
        );
        let alone = network(Some(&key), vec![member(1, "PC", &[])]);
        assert_eq!(
            change(&now, &desired_machines(&local, Some(&alone), &[], &ids)),
            Change::Rebuild
        );
        let extras = [config("Box", "10.0.0.9:7777")];
        assert_eq!(
            change(&now, &desired_machines(&local, Some(&net), &extras, &ids)),
            Change::Rebuild
        );
        // Another key (a reset and a new join) is a new connection too.
        let other = network(Some(&NetworkKey::generate()), net.members.clone());
        assert_eq!(
            change(&now, &desired_machines(&local, Some(&other), &[], &ids)),
            Change::Rebuild
        );
    }
}
