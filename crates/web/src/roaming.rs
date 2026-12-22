use crate::origin;
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::{
    hmac,
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{ErrorKind, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use vilicus_protocol::{NetworkInfo, Uuid, WebGatewayInfo};

fn preferred(peer: &WebGatewayInfo) -> String {
    peer.origin
        .clone()
        .unwrap_or_else(|| origin::direct(peer.listen))
}

fn valid_peer_origin(peer: &WebGatewayInfo) -> bool {
    peer.origin
        .as_ref()
        .is_none_or(|value| origin::parse(value).is_ok_and(|canonical| canonical == *value))
}

#[derive(Default, Deserialize, Serialize)]
struct Devices {
    card_hash: String,
    keys: Vec<String>,
}

fn read<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)
            .with_context(|| format!("Reading {}", path.display()))?),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().context("Missing settings directory")?)?;
    tmp.write_all(&serde_json::to_vec(value)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

/// How long a phone has to answer a challenge.
const CHALLENGE_LIFE: Duration = Duration::from_secs(30);

/// Challenges are signed instead of remembered, so strangers asking for them can't use up a
/// limit that phones share. Only a challenge that a paired phone answered is kept, until it
/// expires, so it works once.
struct Challenges {
    key: hmac::Key,
    epoch: Instant,
    used: HashMap<Vec<u8>, Instant>,
}

impl Challenges {
    /// Milliseconds since `epoch`, then a random id.
    const BODY: usize = 8 + 16;

    fn new() -> Result<Self> {
        let key = hmac::Key::generate(hmac::HMAC_SHA256, &SystemRandom::new())
            .ok()
            .context("Creating the challenge key")?;
        Ok(Self {
            key,
            epoch: Instant::now(),
            used: HashMap::new(),
        })
    }

    fn issue(&self) -> String {
        let at = self.epoch.elapsed().as_millis() as u64;
        let mut nonce = at.to_be_bytes().to_vec();
        nonce.extend_from_slice(Uuid::new_v4().as_bytes());
        let tag = hmac::sign(&self.key, &nonce);
        nonce.extend_from_slice(tag.as_ref());
        B64.encode(nonce)
    }

    /// The bytes of a challenge issued here that is neither expired nor used.
    fn open(&self, nonce: &str) -> Option<Vec<u8>> {
        let nonce = B64.decode(nonce).ok()?;
        let (body, tag) = nonce.split_at_checked(Self::BODY)?;
        hmac::verify(&self.key, body, tag).ok()?;
        let at = Duration::from_millis(u64::from_be_bytes(body[..8].try_into().ok()?));
        let age = self.epoch.elapsed().checked_sub(at)?;
        (age < CHALLENGE_LIFE && !self.used.contains_key(&nonce)).then_some(nonce)
    }

    fn use_up(&mut self, nonce: Vec<u8>) {
        self.used.retain(|_, at| at.elapsed() < CHALLENGE_LIFE);
        self.used.insert(nonce, Instant::now());
    }
}

pub struct Roaming {
    devices: Devices,
    devices_file: PathBuf,
    peers_file: PathBuf,
    config_dir: PathBuf,
    listen: SocketAddr,
    origin: Option<String>,
    own: Option<(WebGatewayInfo, fs::File)>,
    cached: BTreeMap<Uuid, WebGatewayInfo>,
    peers: BTreeMap<Uuid, WebGatewayInfo>,
    online: BTreeSet<Uuid>,
    challenges: Challenges,
}

impl Roaming {
    fn device_id(key: &str) -> String {
        B64.encode(Sha256::digest(key.as_bytes()))[..16].to_owned()
    }

    pub fn list_devices(state: &Path, listen: SocketAddr) -> Result<Vec<String>> {
        let [devices_file, peers_file] = Self::files(state, listen);
        let devices: Devices = read(&devices_file)?;
        let peers: BTreeMap<Uuid, WebGatewayInfo> = read(&peers_file)?;
        let mut ids: Vec<_> = devices
            .keys
            .iter()
            .chain(peers.values().flat_map(|g| &g.devices))
            .map(|k| Self::device_id(k))
            .filter(|id| !state.join(format!("revoked-{id}")).exists())
            .collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    pub fn revoke(state: &Path, listen: SocketAddr, id: &str) -> Result<()> {
        ensure!(
            Self::list_devices(state, listen)?
                .iter()
                .any(|key| key == id),
            "Unknown phone ID"
        );
        fs::write(state.join(format!("revoked-{id}")), b"")?;
        Ok(())
    }

    /// The enrolled phones and the known gateways of the gateway on `listen`.
    pub fn files(state: &Path, listen: SocketAddr) -> [PathBuf; 2] {
        let suffix = listen.to_string().replace(':', "_");
        [
            state.join(format!("devices-{suffix}.json")),
            state.join(format!("web-peers-{suffix}.json")),
        ]
    }

    pub fn load(
        config: &Path,
        state: &Path,
        listen: SocketAddr,
        code: &str,
        origin: Option<String>,
    ) -> Result<Self> {
        let [devices_file, peers_file] = Self::files(state, listen);
        let mut devices: Devices = read(&devices_file)?;
        let card_hash = B64.encode(Sha256::digest(code.as_bytes()));
        if devices.card_hash != card_hash {
            devices = Devices {
                card_hash,
                keys: vec![],
            };
            save(&devices_file, &devices)?;
        }
        Ok(Self {
            cached: read(&peers_file)?,
            devices,
            devices_file,
            peers_file,
            config_dir: config.to_owned(),
            listen,
            origin,
            own: None,
            peers: BTreeMap::new(),
            online: BTreeSet::new(),
            challenges: Challenges::new()?,
        })
    }

    pub fn enroll(&mut self, key: &str) -> Result<()> {
        ensure!(
            B64.decode(key)
                .is_ok_and(|bytes| bytes.len() == 65 && bytes[0] == 4),
            "Invalid phone key"
        );
        ensure!(
            !self
                .devices_file
                .with_file_name(format!("revoked-{}", Self::device_id(key)))
                .exists(),
            "Phone revoked"
        );
        if !self.devices.keys.iter().any(|k| k == key) {
            ensure!(self.devices.keys.len() < 128, "Phone limit reached");
            self.devices.keys.push(key.to_owned());
            if let Err(e) = save(&self.devices_file, &self.devices) {
                self.devices.keys.pop();
                return Err(e);
            }
        }
        Ok(())
    }

    // Only the local helper provides membership. A remote record is accepted only from
    // the authenticated connection to the machine named in that record.
    pub fn sync(
        &mut self,
        network: Option<&NetworkInfo>,
        replies: Vec<(Uuid, Option<WebGatewayInfo>)>,
    ) -> Result<()> {
        let before = self.devices.keys.len();
        self.devices.keys.retain(|key| {
            !self
                .devices_file
                .with_file_name(format!("revoked-{}", Self::device_id(key)))
                .exists()
        });
        if self.devices.keys.len() != before {
            save(&self.devices_file, &self.devices)?;
        }
        let Some(net) = network else {
            self.own = None;
            self.online.clear();
            self.peers.clear();
            return Ok(());
        };
        let own = WebGatewayInfo {
            network_id: net.network_id,
            machine_id: net.machine_id,
            listen: self.listen,
            origin: self.origin.clone(),
            devices: self.devices.keys.clone(),
            pairing_verifier: Some(self.devices.card_hash.clone()),
        };
        if self.own.as_ref().map(|(info, _)| info) != Some(&own) {
            save(&self.config_dir.join("web-advert.json"), &own)?;
            let lease = match self.own.take() {
                Some((_, lease)) => lease,
                None => vilicus_helper::web_gateway::hold(&self.config_dir, self.listen)?,
            };
            self.own = Some((own, lease));
        }
        let mut peers = self.cached.clone();
        peers.retain(|id, info| {
            info.network_id == net.network_id
                && *id != net.machine_id
                && valid_peer_origin(info)
                && net.members.iter().any(|m| m.id == *id)
        });
        self.online.clear();
        for (id, info) in replies {
            // A stopped listener can still be the origin of a paired browser's bookmark.
            let Some(info) = info else {
                if let Some(peer) = peers.get_mut(&id) {
                    peer.pairing_verifier = None;
                }
                continue;
            };
            if info.machine_id == id
                && id != net.machine_id
                && info.network_id == net.network_id
                && net.members.iter().any(|m| m.id == id)
                && (!info.listen.ip().is_loopback() || self.listen.ip().is_loopback())
                && !info.listen.ip().is_unspecified()
                && info.listen.port() != 0
                && info.devices.len() <= 128
                && valid_peer_origin(&info)
            {
                self.online.insert(id);
                peers.insert(id, info);
            } else {
                peers.remove(&id);
            }
        }
        self.peers = peers.clone();
        if self.cached != peers {
            save(&self.peers_file, &peers)?;
            self.cached = peers;
        }
        Ok(())
    }

    pub fn endpoints(&self) -> Vec<String> {
        self.online
            .iter()
            .filter_map(|id| self.peers.get(id))
            .map(preferred)
            .collect()
    }

    /// Only the local helper can confirm membership. While it reconnects, the
    /// browser should not interpret an empty list as a withdrawal of all peers.
    pub fn offline_endpoints(&self) -> Option<Vec<String>> {
        self.own.as_ref()?;
        Some(
            self.peers
                .iter()
                .filter(|(id, peer)| !self.online.contains(id) && peer.pairing_verifier.is_some())
                .map(|(_, peer)| preferred(peer))
                .collect(),
        )
    }

    pub fn accepts_card(&self, code: &str) -> bool {
        if code.len() != 32 || !code.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let verifier = B64.encode(Sha256::digest(code.as_bytes()));
        self.devices.card_hash == verifier
            || self
                .peers
                .values()
                .any(|g| g.pairing_verifier.as_ref() == Some(&verifier))
    }

    fn keys(&self, origin: &str) -> Option<&[String]> {
        if self.origin.as_deref() == Some(origin) || origin == origin::direct(self.listen) {
            return Some(&self.devices.keys);
        }
        self.peers
            .values()
            .find(|g| g.origin.as_deref() == Some(origin) || origin == origin::direct(g.listen))
            .map(|g| g.devices.as_slice())
    }

    pub fn allows(&self, origin: &str) -> bool {
        self.keys(origin).is_some()
    }
    pub fn paired(&self, origin: &str, key: &str) -> bool {
        self.keys(origin)
            .is_some_and(|keys| keys.iter().any(|k| k == key))
            && !self
                .devices_file
                .with_file_name(format!("revoked-{}", Self::device_id(key)))
                .exists()
    }
    pub fn challenge(&self) -> String {
        self.challenges.issue()
    }
    pub fn verify(
        &mut self,
        origin: &str,
        destination: &str,
        path: &str,
        proof: &str,
    ) -> Option<String> {
        let mut parts = proof.split('.');
        let key = parts.next()?;
        let nonce = parts.next()?;
        let signature = B64.decode(parts.next()?).ok()?;
        if parts.next().is_some() || !self.paired(origin, key) {
            return None;
        }
        let issued = self.challenges.open(nonce)?;
        let message = format!("vilicus-web-v1\n{origin}\n{destination}\n{path}\n{nonce}");
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, B64.decode(key).ok()?)
            .verify(message.as_bytes(), &signature)
            .ok()?;
        self.challenges.use_up(issued);
        Some(key.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    use vilicus_protocol::MemberInfo;

    #[test]
    fn proofs_bind_the_origin_destination_and_route_and_are_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let addr = "10.0.0.2:7780".parse().unwrap();
        let origin = "https://10.0.0.2:7780";
        let alias = "https://desk.example";
        let mut gw =
            Roaming::load(dir.path(), dir.path(), addr, "card", Some(alias.into())).unwrap();
        let random = SystemRandom::new();
        let alg = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let der = EcdsaKeyPair::generate_pkcs8(alg, &random).unwrap();
        let device = EcdsaKeyPair::from_pkcs8(alg, der.as_ref(), &random).unwrap();
        let key = B64.encode(device.public_key().as_ref());
        gw.enroll(&key).unwrap();
        let sign = |nonce: String, issuer, destination, path| {
            let msg = format!("vilicus-web-v1\n{issuer}\n{destination}\n{path}\n{nonce}");
            format!(
                "{key}.{nonce}.{}",
                B64.encode(device.sign(&random, msg.as_bytes()).unwrap())
            )
        };
        let proof = sign(gw.challenge(), origin, origin, "/api/fleet");
        assert_eq!(
            gw.verify(origin, origin, "/api/fleet", &proof).as_ref(),
            Some(&key)
        );
        assert!(gw.verify(origin, origin, "/api/fleet", &proof).is_none());
        let proof = sign(gw.challenge(), alias, alias, "/api/session/id");
        assert_eq!(
            gw.verify(alias, alias, "/api/session/id", &proof).as_ref(),
            Some(&key)
        );
        let proof = sign(gw.challenge(), alias, alias, "/api/fleet");
        assert!(gw.verify(alias, origin, "/api/fleet", &proof).is_none());
        for (issuer, dest, path) in [
            ("https://elsewhere", origin, "/api/fleet"),
            (origin, "https://elsewhere", "/api/fleet"),
            (origin, origin, "/api/session/id"),
        ] {
            let proof = sign(gw.challenge(), issuer, dest, path);
            assert!(gw.verify(origin, origin, "/api/fleet", &proof).is_none());
        }
        Roaming::revoke(dir.path(), addr, &Roaming::device_id(&key)).unwrap();
        assert!(!gw.paired(origin, &key));
        assert!(gw.enroll(&key).is_err());
    }

    #[test]
    fn strangers_asking_for_challenges_never_keep_a_phone_out() {
        let dir = tempfile::tempdir().unwrap();
        let addr = "10.0.0.2:7780".parse().unwrap();
        let mut gw = Roaming::load(dir.path(), dir.path(), addr, "card", None).unwrap();
        let random = SystemRandom::new();
        let alg = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let der = EcdsaKeyPair::generate_pkcs8(alg, &random).unwrap();
        let device = EcdsaKeyPair::from_pkcs8(alg, der.as_ref(), &random).unwrap();
        let key = B64.encode(device.public_key().as_ref());
        gw.enroll(&key).unwrap();
        for _ in 0..5000 {
            gw.challenge();
        }
        let origin = "https://10.0.0.2:7780";
        let prove = |nonce: &str| {
            let msg = format!("vilicus-web-v1\n{origin}\n{origin}\n/api/fleet\n{nonce}");
            let signature = device.sign(&random, msg.as_bytes()).unwrap();
            format!("{key}.{nonce}.{}", B64.encode(signature))
        };
        let nonce = gw.challenge();
        assert!(
            gw.verify(origin, origin, "/api/fleet", &prove(&nonce))
                .is_some()
        );
        // Only answered challenges are kept.
        assert_eq!(gw.challenges.used.len(), 1);

        // One this gateway didn't issue, an altered one and an expired one are refused.
        let elsewhere = Challenges::new().unwrap().issue();
        assert!(
            gw.verify(origin, origin, "/api/fleet", &prove(&elsewhere))
                .is_none()
        );
        let mut altered = B64.decode(gw.challenge()).unwrap();
        altered[7] ^= 1;
        let altered = B64.encode(altered);
        assert!(
            gw.verify(origin, origin, "/api/fleet", &prove(&altered))
                .is_none()
        );
        let late = gw.challenge();
        gw.challenges.epoch -= CHALLENGE_LIFE;
        assert!(
            gw.verify(origin, origin, "/api/fleet", &prove(&late))
                .is_none()
        );
    }

    #[test]
    fn peer_grants_survive_restart_offline_and_are_pruned_on_membership_change() {
        let dir = tempfile::tempdir().unwrap();
        let addr = "10.0.0.1:7780".parse().unwrap();
        let local_card = "0123456789abcdef0123456789abcdef";
        let peer_card = "abcdef0123456789abcdef0123456789";
        let load = || Roaming::load(dir.path(), dir.path(), addr, local_card, None).unwrap();
        let mut gw = load();
        let remote = Uuid::new_v4();
        let mut net = NetworkInfo {
            network_id: Uuid::new_v4(),
            machine_id: Uuid::new_v4(),
            key: None,
            online: vec![],
            members: vec![MemberInfo {
                id: remote,
                name: "backup".into(),
                arch: None,
                addresses: vec![],
                rev: 1,
            }],
        };
        let info = WebGatewayInfo {
            machine_id: remote,
            network_id: net.network_id,
            listen: "10.0.0.2:7780".parse().unwrap(),
            origin: None,
            devices: vec!["public".into()],
            pairing_verifier: Some(B64.encode(Sha256::digest(peer_card.as_bytes()))),
        };
        let origin = "https://10.0.0.2:7780";
        gw.sync(Some(&net), vec![(Uuid::new_v4(), Some(info.clone()))])
            .unwrap();
        assert!(!gw.allows(origin));
        assert!(gw.accepts_card(local_card));
        assert!(!gw.accepts_card(peer_card));
        gw.sync(Some(&net), vec![(remote, Some(info.clone()))])
            .unwrap();
        assert!(gw.accepts_card(peer_card));
        assert!(!gw.accepts_card(info.pairing_verifier.as_ref().unwrap()));
        assert_eq!(gw.endpoints(), [origin]);
        assert_eq!(gw.offline_endpoints(), Some(vec![]));
        assert!(gw.paired(origin, "public"));
        let status = vilicus_protocol::WebUiStatus::Disabled;
        assert!(vilicus_helper::web_gateway::current(dir.path(), &status).is_some());
        drop(gw);
        assert!(vilicus_helper::web_gateway::current(dir.path(), &status).is_none());
        let mut restarted = load();
        assert_eq!(restarted.offline_endpoints(), None);
        assert!(!restarted.allows(origin));
        restarted.sync(Some(&net), vec![]).unwrap();
        assert!(restarted.paired(origin, "public"));
        assert!(restarted.accepts_card(peer_card));
        assert_eq!(restarted.offline_endpoints(), Some(vec![origin.into()]));
        assert!(restarted.endpoints().is_empty());
        let alias = "https://backup.example";
        let mut named = info.clone();
        named.origin = Some(alias.into());
        restarted
            .sync(Some(&net), vec![(remote, Some(named.clone()))])
            .unwrap();
        assert_eq!(restarted.endpoints(), [alias]);
        assert!(restarted.paired(alias, "public"));
        assert!(restarted.paired(origin, "public"));
        restarted.sync(Some(&net), vec![]).unwrap();
        assert_eq!(restarted.offline_endpoints(), Some(vec![alias.into()]));
        named.origin = Some("https://backup.example/invalid".into());
        restarted
            .sync(Some(&net), vec![(remote, Some(named))])
            .unwrap();
        assert!(restarted.endpoints().is_empty());
        assert!(!restarted.allows(alias));
        restarted
            .sync(Some(&net), vec![(remote, Some(info.clone()))])
            .unwrap();
        restarted.sync(Some(&net), vec![(remote, None)]).unwrap();
        assert_eq!(restarted.offline_endpoints(), Some(vec![]));
        assert!(!restarted.accepts_card(peer_card));
        assert!(restarted.endpoints().is_empty());
        assert!(restarted.paired(origin, "public"));
        net.members.clear();
        restarted
            .sync(Some(&net), vec![(remote, Some(info))])
            .unwrap();
        assert!(!restarted.allows(origin));
        assert!(!restarted.accepts_card(peer_card));
        assert_eq!(restarted.offline_endpoints(), Some(vec![]));
    }
}
