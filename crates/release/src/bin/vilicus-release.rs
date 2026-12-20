//! The publisher's tool for release manifests (never shipped): makes keys, signs a build's
//! files and checks a signed manifest. See `docs/signed-updates.md`.
//!
//! ```text
//! vilicus-release keygen --secret-out FILE
//! vilicus-release public-key [--key-file FILE]
//! vilicus-release sign --build ID --out FILE [--key-file FILE] --file OS/ARCH=PATH...
//! vilicus-release verify FILE [--keys FILE] [--file OS/ARCH=PATH...]
//! ```
//!
//! Without `--key-file` the secret key comes from the environment variable
//! `VILICUS_SIGNING_KEY`. `verify` checks against the keys compiled into this tool
//! (`publisher-keys.txt`) unless `--keys` names a key list.

use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
};

use vilicus_build::{Arch, sha256_file};
use vilicus_release::{
    FileEntry, Keys, LINUX, MANIFEST_FORMAT, Manifest, SecretKey, WINDOWS, sign, verify,
};

const USAGE: &str = "usage:
  vilicus-release keygen --secret-out FILE
  vilicus-release public-key [--key-file FILE]
  vilicus-release sign --build ID --out FILE [--key-file FILE] --file OS/ARCH=PATH...
  vilicus-release verify FILE [--keys FILE] [--file OS/ARCH=PATH...]";

const KEY_ENV: &str = "VILICUS_SIGNING_KEY";

enum Command {
    Keygen {
        secret_out: PathBuf,
    },
    PublicKey {
        key_file: Option<PathBuf>,
    },
    Sign {
        build: String,
        out: PathBuf,
        key_file: Option<PathBuf>,
        files: Vec<String>,
    },
    Verify {
        manifest: PathBuf,
        keys: Option<PathBuf>,
        files: Vec<String>,
    },
}

fn main() -> ExitCode {
    match parse(env::args().skip(1).collect()).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vilicus-release: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The command line, as in [`USAGE`].
fn parse(args: Vec<String>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let command = args.next().ok_or(USAGE)?;
    let mut options: Vec<(String, String)> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        if let Some(name) = arg.strip_prefix("--") {
            let value = args
                .next()
                .ok_or_else(|| format!("--{name} needs a value\n{USAGE}"))?;
            options.push((name.to_owned(), value));
        } else {
            plain.push(arg);
        }
    }
    let known: &[&str] = match command.as_str() {
        "keygen" => &["secret-out"],
        "public-key" => &["key-file"],
        "sign" => &["build", "out", "key-file", "file"],
        "verify" => &["keys", "file"],
        _ => return Err(format!("unknown command \"{command}\"\n{USAGE}")),
    };
    if let Some((name, _)) = options.iter().find(|(n, _)| !known.contains(&n.as_str())) {
        return Err(format!("{command} takes no --{name}\n{USAGE}"));
    }
    let one = |name: &str| {
        options
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    };
    let need = |name: &str| one(name).ok_or_else(|| format!("{command} needs --{name}\n{USAGE}"));
    let all = |name: &str| -> Vec<String> {
        options
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .collect()
    };
    let wanted_plain = usize::from(command == "verify");
    if plain.len() != wanted_plain {
        return Err(USAGE.to_owned());
    }
    Ok(match command.as_str() {
        "keygen" => Command::Keygen {
            secret_out: need("secret-out")?.into(),
        },
        "public-key" => Command::PublicKey {
            key_file: one("key-file").map(PathBuf::from),
        },
        "sign" => {
            let files = all("file");
            if files.is_empty() {
                return Err(format!("sign needs at least one --file\n{USAGE}"));
            }
            Command::Sign {
                build: need("build")?,
                out: need("out")?.into(),
                key_file: one("key-file").map(PathBuf::from),
                files,
            }
        }
        _ => Command::Verify {
            manifest: plain.remove(0).into(),
            keys: one("keys").map(PathBuf::from),
            files: all("file"),
        },
    })
}

fn run(command: Command) -> Result<(), String> {
    match command {
        Command::Keygen { secret_out } => keygen(&secret_out),
        Command::PublicKey { key_file } => {
            println!("{}", secret_key(key_file.as_deref())?.public());
            Ok(())
        }
        Command::Sign {
            build,
            out,
            key_file,
            files,
        } => {
            let key = secret_key(key_file.as_deref())?;
            let files = files
                .iter()
                .map(|f| file_entry(f, &build))
                .collect::<Result<Vec<_>, _>>()?;
            let manifest = Manifest {
                format: MANIFEST_FORMAT,
                build,
                files,
            };
            let text = sign(&manifest, &key)?;
            fs::write(&out, text).map_err(|e| format!("can't write {}: {e}", out.display()))?;
            println!(
                "signed build {} ({} files) with key {} into {}",
                manifest.build,
                manifest.files.len(),
                key.public().id(),
                out.display()
            );
            Ok(())
        }
        Command::Verify {
            manifest,
            keys,
            files,
        } => {
            let keys = match keys {
                Some(path) => Keys::parse_list(&read(&path)?)?,
                None => Keys::publisher(),
            };
            let verified = verify(&read(&manifest)?, &keys)?;
            for spec in &files {
                let (os, arch, path) = parse_spec(spec)?;
                let (size, sha) = measure(&path)?;
                verified
                    .manifest
                    .covers(&verified.manifest.build, os, arch, size, &sha)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
            }
            println!(
                "build {} signed by key {}: {} files",
                verified.manifest.build,
                verified.key,
                verified.manifest.files.len()
            );
            Ok(())
        }
    }
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))
}

fn keygen(out: &Path) -> Result<(), String> {
    let key = SecretKey::generate()?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Error messages can end up in build logs. Keep private key paths out of them.
    let mut file = options
        .open(out)
        .map_err(|e| format!("can't create --secret-out file: {}", e.kind()))?;
    writeln!(file, "{}", key.to_text())
        .map_err(|e| format!("can't write --secret-out file: {}", e.kind()))?;
    println!("{}", key.public());
    Ok(())
}

fn secret_key(file: Option<&Path>) -> Result<SecretKey, String> {
    match file {
        Some(path) => {
            let text = fs::read_to_string(path)
                .map_err(|e| format!("can't read --key-file: {}", e.kind()))?;
            SecretKey::parse(&text)
        }
        None => {
            let text =
                env::var(KEY_ENV).map_err(|_| format!("give --key-file or set {KEY_ENV}"))?;
            SecretKey::parse(&text)
        }
    }
}

/// `os/arch=path` → (os, arch, path).
fn parse_spec(spec: &str) -> Result<(&'static str, Arch, PathBuf), String> {
    let bad = || format!("\"{spec}\" is not OS/ARCH=PATH");
    let (platform, path) = spec.split_once('=').ok_or_else(bad)?;
    let (os, arch) = platform.split_once('/').ok_or_else(bad)?;
    let os = match os {
        WINDOWS => WINDOWS,
        LINUX => LINUX,
        _ => return Err(format!("unknown operating system \"{os}\"")),
    };
    let arch = Arch::parse(arch).ok_or_else(|| format!("unknown processor type \"{arch}\""))?;
    Ok((os, arch, PathBuf::from(path)))
}

fn measure(path: &Path) -> Result<(u64, String), String> {
    let size = fs::metadata(path)
        .map_err(|e| format!("can't read {}: {e}", path.display()))?
        .len();
    let sha = sha256_file(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    Ok((size, sha))
}

/// The entry for one file, after checking its stamp says build `build`, published, and (for
/// Windows) the processor type its name claims.
fn file_entry(spec: &str, build: &str) -> Result<FileEntry, String> {
    let (os, arch, path) = parse_spec(spec)?;
    let info = vilicus_build::read_file(&path)
        .map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let stamp = info
        .build
        .ok_or_else(|| format!("{} carries no build id", path.display()))?;
    if stamp.id.as_str() != build {
        return Err(format!(
            "{} is build {}, not {build}",
            path.display(),
            stamp.id.as_str()
        ));
    }
    if !stamp.published {
        return Err(format!("{} is not a published build", path.display()));
    }
    if os == WINDOWS && info.arch != Some(arch) {
        return Err(format!(
            "{} is not a Windows {} exe",
            path.display(),
            arch.as_str()
        ));
    }
    let (size, sha256) = measure(&path)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} has no file name", path.display()))?
        .to_owned();
    Ok(FileEntry {
        os: os.to_owned(),
        arch: arch.as_str().to_owned(),
        name,
        size,
        sha256,
    })
}
