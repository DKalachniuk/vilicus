//! Build stamps: every `vilicus.exe` carries the id of the build it came from, and any file
//! can be read for its stamp and processor type without running it.
//!
//! `build.rs` turns the environment variables `VILICUS_BUILD` and `VILICUS_PUBLISHED` into a
//! text literal inside the exe (`VILICUS-STAMP-v1|<id or empty>|<0|1>|END`). A build without
//! `VILICUS_BUILD` (`cargo build`, `cargo run`, tests) has no build id: it is a development
//! build and is never offered or replaced by the updater.

use std::{
    cmp::Ordering,
    fs::File,
    io::{self, Read},
    path::Path,
};

use sha2::{Digest, Sha256};

const NEEDLE: &str = "VILICUS-STAMP-v1|";
const END: &str = "|END";
/// A stamp ends within this many bytes after its needle.
const WINDOW: usize = 80;

// Kept in the binary even though nothing reads it by name: other processes scan the file.
#[used]
static STAMP: &str = concat!("VILICUS-STAMP-v1|", env!("VILICUS_STAMP"), "|END");

/// `YYYYMMDDTHHMMSSZ-<commit>` with an optional `-dirty`; `commit` is 7-40 lowercase hex.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BuildId(String);

impl BuildId {
    pub fn parse(text: &str) -> Option<BuildId> {
        let rest = text.strip_suffix("-dirty").unwrap_or(text);
        let (time, commit) = rest.split_once('-')?;
        let b = time.as_bytes();
        let time_ok = b.len() == 16
            && b[8] == b'T'
            && b[15] == b'Z'
            && b.iter()
                .enumerate()
                .all(|(i, c)| i == 8 || i == 15 || c.is_ascii_digit());
        let commit_ok = (7..=40).contains(&commit.len())
            && commit
                .bytes()
                .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
        (time_ok && commit_ok).then(|| BuildId(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `2026-11-25 12:00 abc1234`, with ` dirty` appended for a build of a dirty tree.
    pub fn short(&self) -> String {
        let s = &self.0;
        let rest = s.strip_suffix("-dirty").unwrap_or(s);
        let mut out = format!(
            "{}-{}-{} {}:{} {}",
            &s[0..4],
            &s[4..6],
            &s[6..8],
            &s[9..11],
            &s[11..13],
            &rest[17..]
        );
        if rest.len() != s.len() {
            out.push_str(" dirty");
        }
        out
    }

    fn time(&self) -> &str {
        &self.0[..16]
    }
}

impl Ord for BuildId {
    /// By build time, then by the whole text (so that order agrees with equality).
    fn cmp(&self, other: &Self) -> Ordering {
        self.time()
            .cmp(other.time())
            .then_with(|| self.0.cmp(&other.0))
    }
}

impl PartialOrd for BuildId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A stamped build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    pub id: BuildId,
    /// Built with `build-release.ps1 -Publish`: the only builds that spread to other machines.
    pub published: bool,
}

/// The processor type of an exe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Arch {
    Arm64,
    X64,
}

impl Arch {
    pub fn as_str(self) -> &'static str {
        match self {
            Arch::Arm64 => "arm64",
            Arch::X64 => "x64",
        }
    }

    pub fn parse(text: &str) -> Option<Arch> {
        match text {
            "arm64" => Some(Arch::Arm64),
            "x64" => Some(Arch::X64),
            _ => None,
        }
    }

    /// From the PE header's machine field.
    pub fn from_pe_machine(machine: u16) -> Option<Arch> {
        match machine {
            0xAA64 => Some(Arch::Arm64),
            0x8664 => Some(Arch::X64),
            _ => None,
        }
    }

    /// The processor type this exe was built for.
    pub fn current() -> Arch {
        if cfg!(target_arch = "aarch64") {
            Arch::Arm64
        } else {
            Arch::X64
        }
    }
}

/// What a file says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    /// `None` when the file is not a PE or has another processor type.
    pub arch: Option<Arch>,
    /// `None` when it has no stamp or an empty build id (a development build).
    pub build: Option<Build>,
}

/// One stamp as written: the id (`None` when empty) and the published flag.
type Stamp = (Option<BuildId>, bool);

/// Parses the text after a needle: `<id or empty>|<0|1>|END` within [`WINDOW`] bytes.
fn parse_stamp(after_needle: &[u8]) -> Option<Stamp> {
    let window = &after_needle[..after_needle.len().min(WINDOW)];
    let end = window
        .windows(END.len())
        .position(|w| w == END.as_bytes())?;
    let body = std::str::from_utf8(&window[..end]).ok()?;
    let (id, flag) = body.rsplit_once('|')?;
    let published = match flag {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let id = if id.is_empty() {
        None
    } else {
        Some(BuildId::parse(id)?)
    };
    Some((id, published))
}

fn to_build((id, published): Stamp) -> Option<Build> {
    id.map(|id| Build { id, published })
}

/// This exe's stamp: `None` for a development build.
pub fn current() -> Option<Build> {
    // black_box: the stamp must stay in the exe as data, not be folded into constants.
    let stamp = std::hint::black_box(STAMP);
    parse_stamp(&stamp.as_bytes()[NEEDLE.len()..]).and_then(to_build)
}

/// Reads the stamp and the processor type from the bytes of an exe.
pub fn read_bytes(bytes: &[u8]) -> Result<FileInfo, String> {
    let needle = NEEDLE.as_bytes();
    let mut found: Option<Stamp> = None;
    let mut from = 0;
    while let Some(i) = bytes[from..]
        .windows(needle.len())
        .position(|w| w == needle)
    {
        let after = from + i + needle.len();
        // The needle also occurs as the scanner's own constant: only a valid stamp counts.
        if let Some(stamp) = parse_stamp(&bytes[after..]) {
            match &found {
                Some(prev) if *prev != stamp => {
                    return Err("the file holds two different build stamps".to_owned());
                }
                _ => found = Some(stamp),
            }
        }
        from = after;
    }
    Ok(FileInfo {
        arch: pe_machine(bytes).and_then(Arch::from_pe_machine),
        build: found.and_then(to_build),
    })
}

/// The machine field of a PE file: `e_lfanew` at 0x3C, then `PE\0\0`, then the machine.
fn pe_machine(bytes: &[u8]) -> Option<u16> {
    let lfanew = u32::from_le_bytes(bytes.get(0x3C..0x40)?.try_into().ok()?) as usize;
    if bytes.get(lfanew..lfanew.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    let at = lfanew + 4;
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

/// Reads a file's stamp and processor type (the whole file is read).
pub fn read_file(path: &Path) -> io::Result<FileInfo> {
    let bytes = std::fs::read(path)?;
    read_bytes(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The SHA-256 of a file as lowercase hex.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Fake executables for the tests of the crates that read stamps.
#[cfg(any(test, feature = "test-util"))]
pub mod testing {
    pub fn fake_exe(machine: u16, stamp: Option<&str>) -> Vec<u8> {
        let mut b = vec![0u8; 0x200];
        b[..2].copy_from_slice(b"MZ");
        b[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        b[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        if let Some(stamp) = stamp {
            b.extend_from_slice(format!("VILICUS-STAMP-v1|{stamp}|END").as_bytes());
            b.extend_from_slice(&[0u8; 32]);
        }
        b
    }
}

#[cfg(test)]
mod tests {
    use super::testing::fake_exe;
    use super::*;

    const ID: &str = "20261125T120000Z-abc1234";

    fn id(text: &str) -> BuildId {
        BuildId::parse(text).expect("valid id")
    }

    #[test]
    fn ids_order_by_time_then_text() {
        assert!(id(ID) < id("20261125T120001Z-0000000"));
        let dirty = id("20261125T120000Z-abc1234-dirty");
        assert_ne!(dirty, id(ID));
        assert!(id(ID) < dirty);
        for bad in ["2026-11-25-abc1234", "", "20261125T120000Z-ABC1234"] {
            assert!(BuildId::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn short_is_readable() {
        assert_eq!(id(ID).short(), "2026-11-25 12:00 abc1234");
        assert_eq!(
            id("20261125T120000Z-abc1234-dirty").short(),
            "2026-11-25 12:00 abc1234 dirty"
        );
    }

    #[test]
    fn reads_stamp_and_arch_from_bytes() {
        let bytes = fake_exe(0xAA64, Some("20261125T120000Z-abc1234|1"));
        assert_eq!(
            read_bytes(&bytes),
            Ok(FileInfo {
                arch: Some(Arch::Arm64),
                build: Some(Build {
                    id: id(ID),
                    published: true
                }),
            })
        );
        let x64 = read_bytes(&fake_exe(0x8664, Some("20261125T120000Z-abc1234|0"))).unwrap();
        assert_eq!(x64.arch, Some(Arch::X64));
        assert!(!x64.build.unwrap().published);
    }

    #[test]
    fn no_stamp_or_empty_id_means_no_build() {
        for stamp in [Some("|0"), None] {
            let info = read_bytes(&fake_exe(0x8664, stamp)).unwrap();
            assert_eq!(info.build, None);
            assert_eq!(info.arch, Some(Arch::X64));
        }
    }

    #[test]
    fn a_bare_needle_is_not_a_stamp() {
        let mut bytes = fake_exe(0xAA64, None);
        bytes.extend_from_slice(b"VILICUS-STAMP-v1|garbage without an end");
        bytes.extend_from_slice(b"VILICUS-STAMP-v1|nope|2|END");
        bytes.extend_from_slice(b"VILICUS-STAMP-v1|notanid|0|END");
        bytes.extend_from_slice(b"VILICUS-STAMP-v1|20261125T120000Z-abc1234|1|END");
        let info = read_bytes(&bytes).unwrap();
        assert_eq!(
            info.build,
            Some(Build {
                id: id(ID),
                published: true
            })
        );
    }

    #[test]
    fn two_different_stamps_are_an_error() {
        let mut bytes = fake_exe(0xAA64, Some("20261125T120000Z-abc1234|1"));
        bytes.extend_from_slice(b"VILICUS-STAMP-v1|20261125T130000Z-abc1234|1|END");
        assert!(read_bytes(&bytes).is_err());
        // The same stamp twice is fine.
        let mut twice = fake_exe(0xAA64, Some("20261125T120000Z-abc1234|1"));
        twice.extend_from_slice(b"VILICUS-STAMP-v1|20261125T120000Z-abc1234|1|END");
        assert!(read_bytes(&twice).unwrap().build.is_some());
    }

    #[test]
    fn not_a_pe_has_no_arch() {
        let mut bytes = b"just some text ".to_vec();
        bytes.extend_from_slice(b"VILICUS-STAMP-v1|20261125T120000Z-abc1234|0|END");
        let info = read_bytes(&bytes).unwrap();
        assert_eq!(info.arch, None);
        assert!(info.build.is_some());
        assert_eq!(read_bytes(&[]).unwrap().arch, None);
    }

    #[test]
    fn arch_names_and_machines() {
        assert_eq!(Arch::parse("arm64"), Some(Arch::Arm64));
        assert_eq!(Arch::parse("x64"), Some(Arch::X64));
        assert_eq!(Arch::parse("x86"), None);
        assert_eq!(Arch::Arm64.as_str(), "arm64");
        assert_eq!(Arch::from_pe_machine(0x014C), None);
        assert_eq!(
            Arch::current() == Arch::Arm64,
            cfg!(target_arch = "aarch64")
        );
    }

    #[test]
    fn sha256_of_a_file() {
        let path = std::env::temp_dir().join(format!("vilicus-build-sha-{}", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        let hash = sha256_file(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            hash.unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn current_matches_the_configured_build_stamp() {
        let expected = option_env!("VILICUS_BUILD")
            .filter(|id| !id.is_empty())
            .map(|id| (id, option_env!("VILICUS_PUBLISHED") == Some("1")));
        let build = current();
        assert_eq!(
            build.as_ref().map(|b| (b.id.as_str(), b.published)),
            expected
        );
    }
}
