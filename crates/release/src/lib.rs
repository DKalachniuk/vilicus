//! Signed release manifests: which files make up a published build, signed by the publisher.
//!
//! A manifest lists, for one build id, each released file by operating system and processor
//! type with its size and SHA-256. The publisher signs it with an Ed25519 key; every build
//! carries the publisher's public keys (`publisher-keys.txt`, compiled in) and installs an
//! update only when a manifest signed by one of them names exactly that file. The format does
//! not depend on how the manifest travels: a window sends it next to the file in
//! `update_begin`, and the same text can sit beside a download (`vilicus-release.json`).
//!
//! The file is an envelope (JSON):
//!
//! ```json
//! {"format":"vilicus-release-1","payload":"<base64 of the manifest JSON>",
//!  "signatures":[{"key":"<key id>","sig":"<base64 of the Ed25519 signature>"}]}
//! ```
//!
//! Each signature covers [`DOMAIN`] followed by the payload's bytes, exactly as decoded: the
//! manifest is never re-serialised before it is checked. A key id is the first 16 lowercase hex
//! digits of the SHA-256 of the raw public key. This format is a cross-version contract: other
//! builds read what this one writes (see `docs/signed-updates.md`).

use std::fmt;

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vilicus_build::{Arch, BuildId};

/// The name of the envelope next to an exe, in `dist\<arch>\` and on a release.
pub const FILE_NAME: &str = "vilicus-release.json";
/// The envelope's `format`.
pub const ENVELOPE_FORMAT: &str = "vilicus-release-1";
/// The manifest's `format`.
pub const MANIFEST_FORMAT: u32 = 1;
/// What every signature covers before the payload.
pub const DOMAIN: &[u8] = b"vilicus release manifest v1\n";
/// The longest envelope accepted, in bytes.
pub const MAX_ENVELOPE: usize = 64 * 1024;
/// The prefix of a public or secret key's text form.
const KEY_PREFIX: &str = "ed25519:";

/// The operating systems a manifest names.
pub const WINDOWS: &str = "windows";
pub const LINUX: &str = "linux";

/// A public key that may sign release manifests.
#[derive(Clone, PartialEq, Eq)]
pub struct PublicKey {
    key: VerifyingKey,
    id: String,
}

impl PublicKey {
    fn from_verifying(key: VerifyingKey) -> PublicKey {
        let id = key_id(key.as_bytes());
        PublicKey { key, id }
    }

    /// Parses `ed25519:<base64 of 32 bytes>`.
    pub fn parse(text: &str) -> Result<PublicKey, String> {
        let bytes = decode_key(text.trim())?;
        let key = VerifyingKey::from_bytes(&bytes)
            .map_err(|_| "the public key is not a valid Ed25519 key".to_owned())?;
        Ok(PublicKey::from_verifying(key))
    }

    /// The key id signatures name.
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{KEY_PREFIX}{}", B64.encode(self.key.as_bytes()))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.id)
    }
}

/// A secret signing key. Its `Debug` never shows the bytes.
pub struct SecretKey(SigningKey);

impl SecretKey {
    /// A new random key.
    pub fn generate() -> Result<SecretKey, String> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|e| format!("no random bytes: {e}"))?;
        Ok(SecretKey(SigningKey::from_bytes(&seed)))
    }

    /// Parses `ed25519:<base64 of the 32-byte seed>` (surrounding whitespace ignored).
    pub fn parse(text: &str) -> Result<SecretKey, String> {
        let seed = decode_key(text.trim())?;
        Ok(SecretKey(SigningKey::from_bytes(&seed)))
    }

    /// The text form [`SecretKey::parse`] reads.
    pub fn to_text(&self) -> String {
        format!("{KEY_PREFIX}{}", B64.encode(self.0.to_bytes()))
    }

    pub fn public(&self) -> PublicKey {
        PublicKey::from_verifying(self.0.verifying_key())
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretKey({})", self.public().id)
    }
}

fn decode_key(text: &str) -> Result<[u8; 32], String> {
    let b64 = text
        .strip_prefix(KEY_PREFIX)
        .ok_or_else(|| format!("a key starts with {KEY_PREFIX}"))?;
    let bytes = B64
        .decode(b64)
        .map_err(|_| "the key is not valid base64".to_owned())?;
    bytes
        .try_into()
        .map_err(|_| "a key has 32 bytes".to_owned())
}

/// The first 16 hex digits of the SHA-256 of a raw public key.
fn key_id(raw: &[u8; 32]) -> String {
    let digest = Sha256::digest(raw);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// The keys a build trusts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keys(Vec<PublicKey>);

impl Keys {
    pub fn new(keys: Vec<PublicKey>) -> Keys {
        Keys(keys)
    }

    /// The publisher keys compiled into this build (`publisher-keys.txt`).
    pub fn publisher() -> Keys {
        Keys::parse_list(include_str!("../publisher-keys.txt"))
            .expect("publisher-keys.txt holds only valid keys (checked by a test)")
    }

    /// One key per line; empty lines and lines starting with `#` are skipped.
    pub fn parse_list(text: &str) -> Result<Keys, String> {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(PublicKey::parse)
            .collect::<Result<Vec<_>, _>>()
            .map(Keys)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &PublicKey> {
        self.0.iter()
    }

    fn find(&self, id: &str) -> Option<&PublicKey> {
        self.0.iter().find(|k| k.id == id)
    }
}

/// One released file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// [`WINDOWS`] or [`LINUX`].
    pub os: String,
    /// `arm64` or `x64` ([`Arch::as_str`]).
    pub arch: String,
    /// The file's name inside the release (`vilicus.exe`, `vilicus`).
    pub name: String,
    pub size: u64,
    /// Lowercase hex.
    pub sha256: String,
}

/// What the publisher signs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// The build id every file carries in its stamp.
    pub build: String,
    pub files: Vec<FileEntry>,
}

impl Manifest {
    /// The file for `os` and `arch`, if the manifest names one.
    pub fn entry(&self, os: &str, arch: Arch) -> Option<&FileEntry> {
        self.files
            .iter()
            .find(|f| f.os == os && f.arch == arch.as_str())
    }

    /// Whether this manifest signs exactly this file: build `build`, `size` bytes, `sha256`
    /// (hex, any case), for `os` and `arch`. Says why not.
    pub fn covers(
        &self,
        build: &str,
        os: &str,
        arch: Arch,
        size: u64,
        sha256: &str,
    ) -> Result<(), String> {
        if self.build != build {
            return Err(format!(
                "the signed manifest is for build {}, not {build}",
                self.build
            ));
        }
        let entry = self.entry(os, arch).ok_or_else(|| {
            format!(
                "the signed manifest names no file for {os} {}",
                arch.as_str()
            )
        })?;
        if entry.size != size || !entry.sha256.eq_ignore_ascii_case(sha256) {
            return Err(format!(
                "the file is not the one the signed manifest names for {os} {}",
                arch.as_str()
            ));
        }
        Ok(())
    }

    /// The checks every manifest must pass, signed or not.
    fn validate(&self) -> Result<(), String> {
        if self.format != MANIFEST_FORMAT {
            return Err(format!(
                "the manifest has format {}, this build reads {MANIFEST_FORMAT}",
                self.format
            ));
        }
        if BuildId::parse(&self.build).is_none() {
            return Err(format!("\"{}\" is not a build id", self.build));
        }
        if self.files.is_empty() {
            return Err("the manifest names no file".to_owned());
        }
        for (i, f) in self.files.iter().enumerate() {
            if f.os != WINDOWS && f.os != LINUX {
                return Err(format!("unknown operating system \"{}\"", f.os));
            }
            if Arch::parse(&f.arch).is_none() {
                return Err(format!("unknown processor type \"{}\"", f.arch));
            }
            if f.name.is_empty() || f.name.contains(['/', '\\']) {
                return Err(format!("\"{}\" is not a file name", f.name));
            }
            let hex = f.sha256.len() == 64
                && f.sha256
                    .bytes()
                    .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
            if !hex {
                return Err(format!("{} has no valid SHA-256", f.name));
            }
            if self.files[..i]
                .iter()
                .any(|g| g.os == f.os && g.arch == f.arch)
            {
                return Err(format!("two files for {} {}", f.os, f.arch));
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    format: String,
    payload: String,
    signatures: Vec<SignatureEntry>,
}

#[derive(Serialize, Deserialize)]
struct SignatureEntry {
    key: String,
    sig: String,
}

/// The envelope text for `manifest`, signed with `key`. Fails on a manifest that a reader
/// would reject.
pub fn sign(manifest: &Manifest, key: &SecretKey) -> Result<String, String> {
    manifest.validate()?;
    let payload = serde_json::to_vec(manifest).map_err(|e| e.to_string())?;
    let sig = key.0.sign(&signed_bytes(&payload));
    let envelope = Envelope {
        format: ENVELOPE_FORMAT.to_owned(),
        payload: B64.encode(&payload),
        signatures: vec![SignatureEntry {
            key: key.public().id,
            sig: B64.encode(sig.to_bytes()),
        }],
    };
    let mut text = serde_json::to_string_pretty(&envelope).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}

fn signed_bytes(payload: &[u8]) -> Vec<u8> {
    [DOMAIN, payload].concat()
}

/// A manifest whose signature checked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    pub manifest: Manifest,
    /// The id of the trusted key that signed it.
    pub key: String,
}

/// Checks an envelope against `keys`: at least one signature by a trusted key must be valid,
/// and the manifest must be well formed. Says why not.
pub fn verify(text: &str, keys: &Keys) -> Result<Verified, String> {
    if keys.is_empty() {
        return Err("this build trusts no publisher key".to_owned());
    }
    if text.len() > MAX_ENVELOPE {
        return Err(format!(
            "the release manifest has {} bytes, more than {MAX_ENVELOPE}",
            text.len()
        ));
    }
    let envelope: Envelope = serde_json::from_str(text)
        .map_err(|e| format!("the release manifest can't be read: {e}"))?;
    if envelope.format != ENVELOPE_FORMAT {
        return Err(format!(
            "the release manifest has format \"{}\", this build reads \"{ENVELOPE_FORMAT}\"",
            envelope.format
        ));
    }
    let payload = B64
        .decode(&envelope.payload)
        .map_err(|_| "the release manifest's payload is not valid base64".to_owned())?;
    let signed = signed_bytes(&payload);
    let mut untrusted = Vec::new();
    let mut signer = None;
    for entry in &envelope.signatures {
        let Some(key) = keys.find(&entry.key) else {
            untrusted.push(entry.key.as_str());
            continue;
        };
        let valid = B64
            .decode(&entry.sig)
            .ok()
            .and_then(|b| Signature::from_slice(&b).ok())
            .is_some_and(|sig| key.key.verify(&signed, &sig).is_ok());
        if !valid {
            return Err(format!(
                "the release manifest's signature by key {} is not valid",
                key.id
            ));
        }
        signer.get_or_insert_with(|| key.id.clone());
    }
    let Some(key) = signer else {
        return Err(if untrusted.is_empty() {
            "the release manifest is not signed".to_owned()
        } else {
            format!(
                "the release manifest is signed only by keys this build doesn't trust ({})",
                untrusted.join(", ")
            )
        });
    };
    let manifest: Manifest = serde_json::from_slice(&payload)
        .map_err(|e| format!("the signed manifest can't be read: {e}"))?;
    manifest.validate()?;
    Ok(Verified { manifest, key })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: &str = "20261209T120000Z-abcdef1";
    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn manifest() -> Manifest {
        Manifest {
            format: MANIFEST_FORMAT,
            build: BUILD.to_owned(),
            files: vec![
                FileEntry {
                    os: WINDOWS.to_owned(),
                    arch: "arm64".to_owned(),
                    name: "vilicus.exe".to_owned(),
                    size: 10,
                    sha256: SHA.to_owned(),
                },
                FileEntry {
                    os: WINDOWS.to_owned(),
                    arch: "x64".to_owned(),
                    name: "vilicus.exe".to_owned(),
                    size: 11,
                    sha256: SHA.replace('0', "1"),
                },
            ],
        }
    }

    fn envelope(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn the_compiled_in_publisher_keys_parse() {
        let _ = Keys::publisher();
    }

    #[test]
    fn keys_round_trip_through_text() {
        let secret = SecretKey::generate().unwrap();
        let again = SecretKey::parse(&secret.to_text()).unwrap();
        assert_eq!(again.public(), secret.public());
        let public = PublicKey::parse(&secret.public().to_string()).unwrap();
        assert_eq!(public, secret.public());
        assert_eq!(public.id().len(), 16);
        assert!(!format!("{secret:?}").contains(&secret.to_text()[8..]));
        let list = format!("# comment\n\n{}\n", secret.public());
        assert_eq!(
            Keys::parse_list(&list).unwrap(),
            Keys::new(vec![secret.public()])
        );
        assert!(Keys::parse_list("nonsense").is_err());
        assert!(PublicKey::parse("ed25519:AAAA").is_err());
    }

    #[test]
    fn a_signed_manifest_verifies_with_its_key() {
        let key = SecretKey::generate().unwrap();
        let text = sign(&manifest(), &key).unwrap();
        let verified = verify(&text, &Keys::new(vec![key.public()])).unwrap();
        assert_eq!(verified.manifest, manifest());
        assert_eq!(verified.key, key.public().id());
    }

    #[test]
    fn a_manifest_signed_by_another_key_is_rejected() {
        let key = SecretKey::generate().unwrap();
        let other = SecretKey::generate().unwrap();
        let text = sign(&manifest(), &other).unwrap();
        let err = verify(&text, &Keys::new(vec![key.public()])).unwrap_err();
        assert!(err.contains("doesn't trust"), "{err}");
        let err = verify(&text, &Keys::default()).unwrap_err();
        assert!(err.contains("trusts no publisher key"), "{err}");
    }

    #[test]
    fn a_changed_payload_or_signature_is_rejected() {
        let key = SecretKey::generate().unwrap();
        let keys = Keys::new(vec![key.public()]);
        let text = sign(&manifest(), &key).unwrap();

        let mut changed = manifest();
        changed.files[0].sha256 = SHA.replace('a', "b");
        let mut v = envelope(&text);
        v["payload"] = B64.encode(serde_json::to_vec(&changed).unwrap()).into();
        let err = verify(&v.to_string(), &keys).unwrap_err();
        assert!(err.contains("not valid"), "{err}");

        let mut v = envelope(&text);
        v["signatures"][0]["sig"] = B64.encode([7u8; 64]).into();
        assert!(verify(&v.to_string(), &keys).is_err());

        let mut v = envelope(&text);
        v["signatures"] = serde_json::json!([]);
        let err = verify(&v.to_string(), &keys).unwrap_err();
        assert!(err.contains("not signed"), "{err}");
    }

    #[test]
    fn a_signature_without_the_domain_is_rejected() {
        let key = SecretKey::generate().unwrap();
        let payload = serde_json::to_vec(&manifest()).unwrap();
        let sig = key.0.sign(&payload);
        let text = serde_json::json!({
            "format": ENVELOPE_FORMAT,
            "payload": B64.encode(&payload),
            "signatures": [{"key": key.public().id(), "sig": B64.encode(sig.to_bytes())}],
        })
        .to_string();
        assert!(verify(&text, &Keys::new(vec![key.public()])).is_err());
    }

    #[test]
    fn an_untrusted_signature_next_to_a_trusted_one_is_ignored() {
        let key = SecretKey::generate().unwrap();
        let mut v = envelope(&sign(&manifest(), &key).unwrap());
        let extra = serde_json::json!({"key": "ffffffffffffffff", "sig": "AAAA"});
        v["signatures"].as_array_mut().unwrap().insert(0, extra);
        assert!(verify(&v.to_string(), &Keys::new(vec![key.public()])).is_ok());
    }

    #[test]
    fn bad_envelopes_and_manifests_are_rejected() {
        let key = SecretKey::generate().unwrap();
        let keys = Keys::new(vec![key.public()]);
        assert!(verify("not json", &keys).is_err());
        assert!(verify(&"x".repeat(MAX_ENVELOPE + 1), &keys).is_err());
        let mut v = envelope(&sign(&manifest(), &key).unwrap());
        v["format"] = "vilicus-release-2".into();
        assert!(verify(&v.to_string(), &keys).is_err());

        for change in [
            (|m: &mut Manifest| m.format = 2) as fn(&mut Manifest),
            |m| m.build = "nope".to_owned(),
            |m| m.files.clear(),
            |m| m.files[0].os = "macos".to_owned(),
            |m| m.files[0].arch = "riscv".to_owned(),
            |m| m.files[0].name = "../vilicus.exe".to_owned(),
            |m| m.files[0].sha256 = SHA.to_uppercase(),
            |m| m.files[1].arch = "arm64".to_owned(),
        ] {
            let mut m = manifest();
            change(&mut m);
            assert!(sign(&m, &key).is_err(), "{m:?}");
            // Signed by hand: a reader rejects it too.
            let payload = serde_json::to_vec(&m).unwrap();
            let sig = key.0.sign(&signed_bytes(&payload));
            let text = serde_json::json!({
                "format": ENVELOPE_FORMAT,
                "payload": B64.encode(&payload),
                "signatures": [{"key": key.public().id(), "sig": B64.encode(sig.to_bytes())}],
            })
            .to_string();
            assert!(verify(&text, &keys).is_err(), "{m:?}");
        }
    }

    #[test]
    fn covers_matches_build_platform_size_and_hash() {
        let m = manifest();
        assert!(m.covers(BUILD, WINDOWS, Arch::Arm64, 10, SHA).is_ok());
        assert!(
            m.covers(BUILD, WINDOWS, Arch::Arm64, 10, &SHA.to_uppercase())
                .is_ok()
        );
        assert!(
            m.covers("20261209T120001Z-abcdef1", WINDOWS, Arch::Arm64, 10, SHA)
                .is_err()
        );
        assert!(m.covers(BUILD, WINDOWS, Arch::X64, 10, SHA).is_err());
        assert!(m.covers(BUILD, WINDOWS, Arch::Arm64, 11, SHA).is_err());
        assert!(m.covers(BUILD, LINUX, Arch::Arm64, 10, SHA).is_err());
    }
}

/// Fixed keys and signed manifests for the tests of the crates that check updates. Never the
/// publisher's keys.
#[cfg(any(test, feature = "test-util"))]
pub mod testing {
    use super::*;

    /// The test key number `n` (from a fixed seed).
    pub fn key(n: u8) -> SecretKey {
        SecretKey(SigningKey::from_bytes(&[n; 32]))
    }

    /// The trusted keys of a test: test key `n` only.
    pub fn keys(n: u8) -> Keys {
        Keys::new(vec![key(n).public()])
    }

    /// A manifest of build `build` naming one file per `(os, arch, size, sha256)`, signed with
    /// `key`.
    pub fn signed(key: &SecretKey, build: &str, files: &[(&str, Arch, u64, &str)]) -> String {
        let manifest = Manifest {
            format: MANIFEST_FORMAT,
            build: build.to_owned(),
            files: files
                .iter()
                .map(|(os, arch, size, sha256)| FileEntry {
                    os: (*os).to_owned(),
                    arch: arch.as_str().to_owned(),
                    name: "vilicus.exe".to_owned(),
                    size: *size,
                    sha256: sha256.to_ascii_lowercase(),
                })
                .collect(),
        };
        sign(&manifest, key).expect("a valid test manifest")
    }
}
