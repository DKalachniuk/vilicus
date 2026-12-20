//! Running `direnv export json` for a project session: the environment its `.envrc` makes, as
//! changes on top of the session's base environment.
//!
//! Nothing here puts an environment value in an error: values may be secrets.

use std::{
    collections::HashSet,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use portable_pty::CommandBuilder;

use crate::{child_env, session::kill_tree};

/// Variables to set (`Some`) or remove (`None`), as direnv prints them.
pub type EnvChanges = Vec<(String, Option<String>)>;

/// How many of direnv's last stderr lines, and characters, an error keeps.
const STDERR_LINES: usize = 5;
const STDERR_CHARS: usize = 600;
/// How long to wait for the pipes once direnv is gone: a grandchild may hold them open.
const PIPE_GRACE: Duration = Duration::from_secs(2);

/// direnv's `export json` output as changes. Empty output gives none; anything but an object of
/// strings and nulls is an error (that never quotes the output).
pub fn parse_export(stdout: &str) -> Result<EnvChanges, String> {
    if stdout.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: serde_json::Value =
        serde_json::from_str(stdout).map_err(|_| "direnv's output isn't valid JSON".to_string())?;
    let serde_json::Value::Object(map) = value else {
        return Err("direnv's output isn't a JSON object".into());
    };
    let mut changes = map
        .into_iter()
        .map(|(name, value)| match value {
            serde_json::Value::String(s) => Ok((name, Some(s))),
            serde_json::Value::Null => Ok((name, None)),
            _ => Err("direnv's output has a value that is neither a string nor null".to_string()),
        })
        .collect::<Result<EnvChanges, String>>()?;
    // direnv compares names exactly, Windows ignores case: Git Bash hands `Path`, `SystemRoot`,
    // `ComSpec`, ... back in capitals, so direnv sets one spelling and removes the other. That is
    // one variable, and it stays set: the removal goes.
    if cfg!(unix) {
        return Ok(changes);
    }
    let set: HashSet<String> = changes
        .iter()
        .filter(|(_, value)| value.is_some())
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect();
    changes.retain(|(name, value)| value.is_some() || !set.contains(&name.to_ascii_lowercase()));
    Ok(changes)
}

/// Applies `changes` to `env` using the platform's environment name matching rules.
pub fn apply(env: &mut Vec<(String, String)>, changes: &EnvChanges) {
    for (name, value) in changes {
        let mut found = false;
        env.retain_mut(|(n, v)| {
            if !(n == name || cfg!(windows) && n.eq_ignore_ascii_case(name)) {
                return true;
            }
            match value {
                Some(value) if !found => {
                    found = true;
                    n.clone_from(name);
                    v.clone_from(value);
                    true
                }
                _ => false,
            }
        });
        if let (false, Some(value)) = (found, value) {
            env.push((name.clone(), value.clone()));
        }
    }
}

/// What a session would get as its environment: this process's and the registry's, minus the
/// helper's private variables ([`child_env::is_private`]).
pub fn base_env() -> Vec<(String, String)> {
    CommandBuilder::new("x")
        .iter_full_env_as_str()
        .filter(|(name, _)| !child_env::is_private(name))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

/// How to run direnv.
#[derive(Clone, Debug)]
pub struct Direnv {
    /// The program: `direnv` (looked up on the session environment's PATH) or a path.
    pub program: PathBuf,
    /// `DIRENV_BASH` for the call, if set.
    pub bash: Option<String>,
    pub timeout: Duration,
}

impl Default for Direnv {
    fn default() -> Self {
        Direnv {
            program: PathBuf::from("direnv"),
            bash: None,
            timeout: Duration::from_secs(30),
        }
    }
}

/// Why direnv gave no environment. The strings are its last stderr lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirenvError {
    NotInstalled,
    NoEnvrc,
    /// Only direnv's own bookkeeping (`DIRENV_*`) came back: e.g. a denied `.envrc`, which
    /// direnv 2.33 and later may report without an error.
    NothingLoaded,
    Failed(String),
    TimedOut(String),
}

impl DirenvError {
    /// The text shown to the user.
    pub fn message(&self, machine: &str, project: &str, folder: &str, timeout: Duration) -> String {
        match self {
            DirenvError::NotInstalled => {
                format!("direnv isn't installed on {machine} (project {project} uses it)")
            }
            DirenvError::NoEnvrc => format!(
                "No .envrc applies in {folder} on {machine}; add one there or turn off Load direnv for this project"
            ),
            DirenvError::NothingLoaded => format!(
                "direnv loaded no variables in {folder} on {machine}; is the .envrc denied? Run `direnv allow` there, or turn off Load direnv for this project"
            ),
            DirenvError::Failed(stderr) => {
                let hint = if stderr.to_ascii_lowercase().contains("bash") {
                    if cfg!(windows) {
                        " (set direnv_bash in helper.toml to Git Bash's bash.exe)"
                    } else {
                        " (set direnv_bash in helper.toml to the Bash executable)"
                    }
                } else {
                    ""
                };
                format!("direnv failed in {folder}: {stderr}{hint}")
            }
            DirenvError::TimedOut(stderr) => {
                let mut text = format!(
                    "direnv took longer than {} s in {folder}",
                    timeout.as_secs()
                );
                if !stderr.is_empty() {
                    text.push_str(": ");
                    text.push_str(stderr);
                }
                text
            }
        }
    }
}

impl Direnv {
    /// `direnv export json` in `folder`, with `env` as the whole environment. No output means no
    /// `.envrc` applies; output with only direnv's own `DIRENV_*` variables (set or removed)
    /// means it loaded nothing, e.g. because the `.envrc` is denied.
    pub fn export(
        &self,
        folder: &Path,
        env: &[(String, String)],
    ) -> Result<EnvChanges, DirenvError> {
        let stdout = self.run(folder, env)?;
        if stdout.trim().is_empty() {
            return Err(DirenvError::NoEnvrc);
        }
        let changes = parse_export(&stdout).map_err(DirenvError::Failed)?;
        if changes.iter().all(|(name, _)| is_bookkeeping(name)) {
            return Err(DirenvError::NothingLoaded);
        }
        Ok(changes)
    }

    /// What undoes the direnv state `env` carries (`DIRENV_DIFF`): the same command where no
    /// `.envrc` applies. No output means nothing to undo.
    pub fn revert(&self, env: &[(String, String)]) -> Result<EnvChanges, DirenvError> {
        #[cfg(windows)]
        let root = format!(
            "{}\\",
            std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())
        );
        #[cfg(unix)]
        let root = "/";
        let stdout = self.run(Path::new(&root), env)?;
        parse_export(&stdout).map_err(DirenvError::Failed)
    }

    fn run(&self, folder: &Path, env: &[(String, String)]) -> Result<String, DirenvError> {
        let mut cmd = Command::new(&self.program);
        cmd.args(["export", "json"])
            .current_dir(folder)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(bash) = &self.bash {
            cmd.env("DIRENV_BASH", bash);
        }
        // direnv keeps its configuration and allow list under HOME, which Windows doesn't set;
        // Git Bash (where `direnv allow` usually runs) falls back to the profile folder too.
        let named = |wanted: &str| {
            env.iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
        };
        if named("HOME").is_none()
            && let Some((_, profile)) = named("USERPROFILE")
        {
            cmd.env("HOME", profile);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => DirenvError::NotInstalled,
            _ => DirenvError::Failed(format!("couldn't start direnv: {}", e.kind())),
        })?;
        let out = child.stdout.take().map(drain);
        let err = child.stderr.take().map(drain);

        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if start.elapsed() < self.timeout => {
                    thread::sleep(Duration::from_millis(50));
                }
                _ => {
                    kill_tree(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };

        // Pipes can stay open after direnv is gone (a grandchild holds them): give up on them.
        let deadline = Instant::now() + PIPE_GRACE;
        let stdout = out.map(|rx| collect(&rx, deadline)).unwrap_or_default();
        let stderr = err.map(|rx| collect(&rx, deadline)).unwrap_or_default();
        let stderr = last_lines(&String::from_utf8_lossy(&stderr));
        match status {
            None => Err(DirenvError::TimedOut(stderr)),
            Some(status) if !status.success() => Err(DirenvError::Failed(stderr)),
            Some(_) => Ok(String::from_utf8_lossy(&stdout).into_owned()),
        }
    }
}

/// One of direnv's own variables (`DIRENV_DIR`, `DIRENV_DIFF`, ...), in any case.
fn is_bookkeeping(name: &str) -> bool {
    name.as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"DIRENV_"))
}

/// Reads `pipe` on its own thread, in chunks, so a full pipe never blocks direnv.
fn drain(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    rx
}

/// Everything the pipe delivers until it closes or `deadline` passes.
fn collect(rx: &mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Vec<u8> {
    let mut all = Vec::new();
    while let Ok(chunk) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        all.extend(chunk);
    }
    all
}

/// The last lines of `text` (line ends trimmed, blank lines dropped), at most
/// [`STDERR_LINES`] lines and [`STDERR_CHARS`] characters (the end is kept).
fn last_lines(text: &str) -> String {
    let text = without_escapes(text);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    let joined = lines[lines.len().saturating_sub(STDERR_LINES)..].join("\n");
    let skip = joined.chars().count().saturating_sub(STDERR_CHARS);
    joined.chars().skip(skip).collect()
}

/// `text` without terminal escape sequences: direnv colours its messages, and the app shows them
/// as plain text. Drops CSI (`ESC [ … final`), OSC (`ESC ] … BEL` or `ESC \`) and two-byte
/// escapes.
fn without_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// A fake direnv for tests: `fake-direnv.cmd` in `dir` running `body`. ASCII only: cmd echoes in
/// the console's code page, not UTF-8.
#[cfg(all(test, windows))]
pub(crate) fn fake_direnv(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("fake-direnv.cmd");
    std::fs::write(&path, format!("@echo off\r\n{body}")).unwrap();
    path
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[cfg(windows)]
    use std::time::Instant;

    #[cfg(windows)]
    fn direnv(program: PathBuf) -> Direnv {
        Direnv {
            program,
            ..Direnv::default()
        }
    }

    fn pairs(items: &[(&str, Option<&str>)]) -> EnvChanges {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
            .collect()
    }

    #[test]
    fn parse_export_sets_and_removes() {
        assert_eq!(
            parse_export(r#"{"A":"1","B":null}"#).unwrap(),
            pairs(&[("A", Some("1")), ("B", None)])
        );
        assert_eq!(parse_export("").unwrap(), vec![]);
        assert_eq!(parse_export("  \n").unwrap(), vec![]);
        assert!(parse_export("[1]").is_err());
        assert!(parse_export(r#"{"A":1}"#).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_removal_of_a_name_set_in_another_case_is_dropped() {
        // As direnv prints it after Git Bash renamed `Path` and `SystemRoot` (sorted keys).
        let out =
            r#"{"GONE":null,"PATH":"new","Path":null,"SYSTEMROOT":"C:/WINDOWS","SystemRoot":null}"#;
        let changes = parse_export(out).unwrap();
        assert_eq!(
            changes,
            pairs(&[
                ("GONE", None),
                ("PATH", Some("new")),
                ("SYSTEMROOT", Some("C:/WINDOWS"))
            ])
        );
        let mut env = vec![
            ("Path".to_string(), "old".to_string()),
            ("SystemRoot".to_string(), "C:/WINDOWS".to_string()),
            ("GONE".to_string(), "x".to_string()),
        ];
        apply(&mut env, &changes);
        assert_eq!(
            env,
            vec![
                ("PATH".to_string(), "new".to_string()),
                ("SYSTEMROOT".to_string(), "C:/WINDOWS".to_string()),
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn direnv_gets_home_from_the_profile_folder_when_unset() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_direnv(dir.path(), r#"echo {"H":"%HOME%"}"#);
        let mut env: Vec<_> = base_env()
            .into_iter()
            .filter(|(n, _)| {
                !n.eq_ignore_ascii_case("HOME") && !n.eq_ignore_ascii_case("USERPROFILE")
            })
            .collect();
        env.push(("USERPROFILE".into(), "C:/Profile".into()));
        let d = direnv(program);
        assert_eq!(
            d.export(dir.path(), &env).unwrap(),
            pairs(&[("H", Some("C:/Profile"))])
        );
        env.push(("Home".into(), "C:/Home".into()));
        assert_eq!(
            d.export(dir.path(), &env).unwrap(),
            pairs(&[("H", Some("C:/Home"))])
        );
    }

    #[cfg(windows)]
    #[test]
    fn apply_ignores_case() {
        let mut env = vec![("Path".to_string(), "x".to_string())];
        apply(&mut env, &pairs(&[("PATH", Some("y"))]));
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].1, "y");
        apply(&mut env, &pairs(&[("path", None)]));
        assert!(env.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn export_runs_in_the_folder_with_the_given_environment() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_direnv(
            dir.path(),
            r#"echo {"SEEN":"%VILICUS_BASE%","CWD":"%CD:\=/%","BASH":"%DIRENV_BASH%"}"#,
        );
        let folder = dir.path().join("Space Folder");
        std::fs::create_dir(&folder).unwrap();
        let mut env = base_env();
        env.push(("VILICUS_BASE".into(), "base".into()));
        let d = Direnv {
            program,
            bash: Some("C:/bash.exe".into()),
            ..Direnv::default()
        };
        let changes = d.export(&folder, &env).unwrap();
        let get = |k: &str| {
            changes
                .iter()
                .find(|(n, _)| n == k)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(get("SEEN").as_deref(), Some("base"));
        assert_eq!(get("BASH").as_deref(), Some("C:/bash.exe"));
        assert_eq!(
            get("CWD").unwrap(),
            folder.to_string_lossy().replace('\\', "/")
        );
    }

    #[cfg(windows)]
    #[test]
    fn no_output_is_no_envrc() {
        let dir = tempfile::tempdir().unwrap();
        let d = direnv(fake_direnv(dir.path(), "rem nothing\r\n"));
        assert!(matches!(
            d.export(dir.path(), &base_env()),
            Err(DirenvError::NoEnvrc)
        ));
        assert_eq!(d.revert(&base_env()).unwrap(), vec![]);
    }

    #[cfg(windows)]
    #[test]
    fn only_direnv_bookkeeping_is_nothing_loaded() {
        // What direnv 2.33+ may print, exiting 0, for a denied .envrc.
        let dir = tempfile::tempdir().unwrap();
        let d = direnv(fake_direnv(
            dir.path(),
            r#"echo {"DIRENV_DIR":"-x","DIRENV_FILE":"x"}"#,
        ));
        assert_eq!(
            d.export(dir.path(), &base_env()),
            Err(DirenvError::NothingLoaded)
        );
        let d = direnv(fake_direnv(dir.path(), "echo {}"));
        assert_eq!(
            d.export(dir.path(), &base_env()),
            Err(DirenvError::NothingLoaded)
        );
        // Any case, and removals count as bookkeeping too.
        let d = direnv(fake_direnv(
            dir.path(),
            r#"echo {"direnv_diff":"x","Direnv_Watches":null}"#,
        ));
        assert_eq!(
            d.export(dir.path(), &base_env()),
            Err(DirenvError::NothingLoaded)
        );
        // One variable of the project's own, even a removal, is a loaded environment.
        let d = direnv(fake_direnv(
            dir.path(),
            r#"echo {"DIRENV_DIR":"-x","VILICUS_GONE":null}"#,
        ));
        assert_eq!(
            d.export(dir.path(), &base_env()).unwrap(),
            pairs(&[("DIRENV_DIR", Some("-x")), ("VILICUS_GONE", None)])
        );
        // A revert legitimately holds only direnv's removals.
        let d = direnv(fake_direnv(
            dir.path(),
            r#"echo {"DIRENV_DIFF":null,"DIRENV_DIR":null}"#,
        ));
        assert_eq!(
            d.revert(&base_env()).unwrap(),
            pairs(&[("DIRENV_DIFF", None), ("DIRENV_DIR", None)])
        );
    }

    #[test]
    fn stderr_loses_its_colour_codes() {
        assert_eq!(
            last_lines(
                "\x1b[31mdirenv: error exit status 127\x1b[0m\r\nnext \x1b]0;title\x07line\n"
            ),
            "direnv: error exit status 127\nnext line"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_failure_carries_the_last_stderr_lines() {
        let dir = tempfile::tempdir().unwrap();
        let d = direnv(fake_direnv(
            dir.path(),
            "echo line1 1>&2\r\necho direnv: error .envrc is blocked. Run `direnv allow` to approve its content 1>&2\r\nexit /b 1\r\n",
        ));
        match d.export(dir.path(), &base_env()) {
            Err(DirenvError::Failed(s)) => assert!(s.ends_with("approve its content"), "{s:?}"),
            other => panic!("{other:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_program_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let d = direnv(dir.path().join("nope.exe"));
        assert!(matches!(
            d.export(dir.path(), &base_env()),
            Err(DirenvError::NotInstalled)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn a_slow_direnv_times_out_and_does_not_hang() {
        let dir = tempfile::tempdir().unwrap();
        let d = Direnv {
            program: fake_direnv(dir.path(), "ping -n 30 127.0.0.1 >nul\r\n"),
            timeout: Duration::from_secs(1),
            ..Direnv::default()
        };
        let start = Instant::now();
        let r = d.export(dir.path(), &base_env());
        assert!(matches!(r, Err(DirenvError::TimedOut(_))), "{r:?}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[cfg(windows)]
    #[test]
    fn a_grandchild_holding_the_pipe_does_not_hang() {
        // direnv exits at once, but a background ping inherited its stdout and stderr and holds
        // them for about 4 s: the call must give up on the pipes after PIPE_GRACE.
        let dir = tempfile::tempdir().unwrap();
        let d = direnv(fake_direnv(
            dir.path(),
            "start \"\" /b ping -n 5 127.0.0.1\r\nexit /b 0\r\n",
        ));
        let start = Instant::now();
        let r = d.export(dir.path(), &base_env());
        let took = start.elapsed();
        // The ping's output is not JSON; whatever arrived is a sensible failure or empty.
        assert!(
            matches!(r, Err(DirenvError::NoEnvrc | DirenvError::Failed(_))),
            "{r:?}"
        );
        // It waited for the pipes (so the grace path ran) but not for the grandchild.
        assert!(took >= PIPE_GRACE, "{took:?}");
        assert!(took < Duration::from_millis(3800), "{took:?}");
        // Let the ping we started end before the temp folder goes away.
        std::thread::sleep(Duration::from_secs(5).saturating_sub(start.elapsed()));
    }

    #[cfg(windows)]
    #[test]
    fn a_noisy_envrc_does_not_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let d = direnv(fake_direnv(
            dir.path(),
            "for /l %%i in (1,1,3000) do @echo 0123456789012345678901234567890123456789012345678901234567890123456789 1>&2\r\necho {\"A\":\"1\"}\r\n",
        ));
        let start = Instant::now();
        let changes = d.export(dir.path(), &base_env()).unwrap();
        assert_eq!(changes, pairs(&[("A", Some("1"))]));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn messages_match_the_spec() {
        let t = Duration::from_secs(30);
        let m = |e: DirenvError| e.message("PC", "Acme", r"C:\Work\Acme", t);
        assert_eq!(
            m(DirenvError::NotInstalled),
            "direnv isn't installed on PC (project Acme uses it)"
        );
        assert_eq!(
            m(DirenvError::NoEnvrc),
            r"No .envrc applies in C:\Work\Acme on PC; add one there or turn off Load direnv for this project"
        );
        assert_eq!(
            m(DirenvError::NothingLoaded),
            r"direnv loaded no variables in C:\Work\Acme on PC; is the .envrc denied? Run `direnv allow` there, or turn off Load direnv for this project"
        );
        assert_eq!(
            m(DirenvError::Failed("it broke".into())),
            r"direnv failed in C:\Work\Acme: it broke"
        );
        assert_eq!(
            m(DirenvError::Failed("bash: not found".into())),
            if cfg!(windows) {
                r"direnv failed in C:\Work\Acme: bash: not found (set direnv_bash in helper.toml to Git Bash's bash.exe)"
            } else {
                r"direnv failed in C:\Work\Acme: bash: not found (set direnv_bash in helper.toml to the Bash executable)"
            }
        );
        assert_eq!(
            m(DirenvError::TimedOut(String::new())),
            r"direnv took longer than 30 s in C:\Work\Acme"
        );
        assert_eq!(
            m(DirenvError::TimedOut("waiting".into())),
            r"direnv took longer than 30 s in C:\Work\Acme: waiting"
        );
    }
}
