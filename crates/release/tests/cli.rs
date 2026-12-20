//! Publishing with the `vilicus-release` tool and test keys: a key is made, a build's files
//! are signed, the manifest verifies, and files that aren't the published build are refused.

use std::{fs, path::Path, process::Command};

use vilicus_build::testing::fake_exe;

const BUILD: &str = "20261209T120000Z-abcdef1";

fn tool(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_vilicus-release"))
        .args(args)
        .env_remove("VILICUS_SIGNING_KEY")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn write(path: &Path, machine: u16, stamp: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut bytes = fake_exe(machine, Some(stamp));
    bytes.extend_from_slice(b"some code");
    fs::write(path, bytes).unwrap();
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn key_file_errors_do_not_disclose_the_path_or_contents() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private-location.key");
    let (ok, error) = tool(&["public-key", "--key-file", s(&path)]);
    assert!(!ok && error.contains("--key-file"));
    assert!(!error.contains("private-location"));
    fs::write(&path, "sensitive-test-value").unwrap();
    for args in [
        ["keygen", "--secret-out", s(&path)],
        ["public-key", "--key-file", s(&path)],
    ] {
        let (ok, error) = tool(&args);
        assert!(!ok);
        assert!(!error.contains("private-location"));
        assert!(!error.contains("sensitive-test-value"));
    }
    assert_eq!(fs::read_to_string(path).unwrap(), "sensitive-test-value");
}

#[test]
fn publishing_signs_a_builds_files_and_verify_checks_them() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("signing.key");
    let (ok, public) = tool(&["keygen", "--secret-out", s(&secret)]);
    assert!(ok, "{public}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&secret).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    assert!(public.trim().starts_with("ed25519:"), "{public}");
    // Never overwrites a key.
    assert!(!tool(&["keygen", "--secret-out", s(&secret)]).0);
    let (ok, again) = tool(&["public-key", "--key-file", s(&secret)]);
    assert!(ok);
    assert_eq!(again.trim(), public.trim());
    let keys = dir.path().join("keys.txt");
    fs::write(&keys, format!("# test key\n{public}")).unwrap();

    let arm = dir.path().join("dist/arm64/vilicus.exe");
    let x64 = dir.path().join("dist/x64/vilicus.exe");
    write(&arm, 0xAA64, &format!("{BUILD}|1"));
    write(&x64, 0x8664, &format!("{BUILD}|1"));
    let manifest = dir.path().join("vilicus-release.json");
    let arm_spec = format!("windows/arm64={}", s(&arm));
    let x64_spec = format!("windows/x64={}", s(&x64));
    let (ok, out) = tool(&[
        "sign",
        "--build",
        BUILD,
        "--out",
        s(&manifest),
        "--key-file",
        s(&secret),
        "--file",
        &arm_spec,
        "--file",
        &x64_spec,
    ]);
    assert!(ok, "{out}");

    let (ok, out) = tool(&[
        "verify",
        s(&manifest),
        "--keys",
        s(&keys),
        "--file",
        &arm_spec,
        "--file",
        &x64_spec,
    ]);
    assert!(ok, "{out}");
    assert!(out.contains(BUILD), "{out}");
    // The library reads it the same way.
    let text = fs::read_to_string(&manifest).unwrap();
    let parsed = vilicus_release::Keys::parse_list(&fs::read_to_string(&keys).unwrap()).unwrap();
    let verified = vilicus_release::verify(&text, &parsed).unwrap();
    assert_eq!(verified.manifest.files.len(), 2);

    // A changed file no longer matches.
    let mut changed = fs::read(&x64).unwrap();
    changed.push(0);
    fs::write(&x64, changed).unwrap();
    let (ok, out) = tool(&[
        "verify",
        s(&manifest),
        "--keys",
        s(&keys),
        "--file",
        &x64_spec,
    ]);
    assert!(!ok, "{out}");
    // Another key is not trusted.
    let other = dir.path().join("other.key");
    let (_, other_public) = tool(&["keygen", "--secret-out", s(&other)]);
    fs::write(&keys, other_public).unwrap();
    assert!(!tool(&["verify", s(&manifest), "--keys", s(&keys)]).0);
}

#[test]
fn sign_refuses_files_that_are_not_the_published_build() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("signing.key");
    assert!(tool(&["keygen", "--secret-out", s(&secret)]).0);
    let cases = [
        (
            "unpublished",
            0xAA64u16,
            format!("{BUILD}|0"),
            "windows/arm64",
            "not a published build",
        ),
        (
            "another build",
            0xAA64,
            "20261209T130000Z-abcdef1|1".to_owned(),
            "windows/arm64",
            "is build",
        ),
        (
            "wrong processor type",
            0x8664,
            format!("{BUILD}|1"),
            "windows/arm64",
            "not a Windows arm64",
        ),
        (
            "unknown platform",
            0xAA64,
            format!("{BUILD}|1"),
            "macos/arm64",
            "unknown operating system",
        ),
    ];
    for (name, machine, stamp, platform, want) in cases {
        let exe = dir.path().join(name).join("vilicus.exe");
        write(&exe, machine, &stamp);
        let out_file = dir.path().join(name).join("vilicus-release.json");
        let spec = format!("{platform}={}", s(&exe));
        let (ok, out) = tool(&[
            "sign",
            "--build",
            BUILD,
            "--out",
            s(&out_file),
            "--key-file",
            s(&secret),
            "--file",
            &spec,
        ]);
        assert!(!ok, "{name}: {out}");
        assert!(out.contains(want), "{name}: {out}");
        assert!(!out_file.exists(), "{name}");
    }
    // Without a key file the key comes from the environment, and is required.
    let exe = dir.path().join("good/vilicus.exe");
    write(&exe, 0xAA64, &format!("{BUILD}|1"));
    let spec = format!("windows/arm64={}", s(&exe));
    let out_file = dir.path().join("good/vilicus-release.json");
    let (ok, out) = tool(&[
        "sign",
        "--build",
        BUILD,
        "--out",
        s(&out_file),
        "--file",
        &spec,
    ]);
    assert!(!ok && out.contains("VILICUS_SIGNING_KEY"), "{out}");
    assert!(!tool(&["nonsense"]).0);
}
