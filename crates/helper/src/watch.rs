//! The update watcher: the hidden `update-watch` subcommand, run from the OLD (renamed) exe
//! after an install. It starts the new background part, waits for it to say it is up
//! (`Signal::Up`), watches it through a trial and rolls back to the last good exe when it
//! fails. It never fails loudly: every step is logged as `update: ...` and the process exits 0.
//!
//! The watcher only ever handles the process it started itself ([`Ops`] keeps the `Child`); it
//! never opens a process by a bare id (the id could be reused) and never ends the old background
//! part.

use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use clap::Args;
use vilicus_build::BuildId;
use vilicus_protocol::FailedUpdate;

use crate::{log, update};

/// What `update-watch` takes: `--exe --last-good --build --failed-file`, and the `--listen` and
/// `--shell` the old background part was started with. Its token override comes in the
/// environment (`VILICUS_TOKEN`), never on a command line.
#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct WatchArgs {
    /// The installed exe, which the watcher starts as the new background part
    #[arg(long)]
    pub exe: PathBuf,
    /// The previous exe, renamed aside, that a rollback puts back
    #[arg(long)]
    pub last_good: PathBuf,
    /// The build id of the installed exe, recorded if it fails
    #[arg(long, value_parser = parse_build)]
    pub build: BuildId,
    /// The file the failed build is recorded in
    #[arg(long)]
    pub failed_file: PathBuf,
    /// The background part's own `--listen`, passed on to every start
    #[arg(long)]
    pub listen: Option<String>,
    /// The background part's own `--shell`, passed on to every start
    #[arg(long)]
    pub shell: Option<String>,
}

fn parse_build(text: &str) -> Result<BuildId, String> {
    BuildId::parse(text).ok_or_else(|| format!("not a build id: {text}"))
}

impl WatchArgs {
    /// These values as the arguments that follow `update-watch`.
    pub fn to_args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "--exe".into(),
            self.exe.clone().into(),
            "--last-good".into(),
            self.last_good.clone().into(),
            "--build".into(),
            self.build.as_str().into(),
            "--failed-file".into(),
            self.failed_file.clone().into(),
        ];
        args.extend(self.options());
        args
    }

    /// The command line of the background part, for the new build and for a rollback alike.
    fn background_args(&self) -> Vec<OsString> {
        let mut args = vec!["background".into()];
        args.extend(self.options());
        args
    }

    /// `--listen` and `--shell` as given to the old background part. Every build takes them.
    fn options(&self) -> Vec<OsString> {
        [("--listen=", &self.listen), ("--shell=", &self.shell)]
            .into_iter()
            .filter_map(|(flag, value)| Some(format!("{flag}{}", value.as_ref()?).into()))
            .collect()
    }
}

/// How long each wait lasts.
#[derive(Clone, Copy, Debug)]
pub struct Times {
    /// For the old background part to release `Local\VilicusHelper`.
    pub old_exit: Duration,
    /// For the new one to say it is up.
    pub up: Duration,
    /// The trial after it is up.
    pub trial: Duration,
}

impl Times {
    pub const REAL: Times = Times {
        old_exit: Duration::from_secs(30),
        up: Duration::from_secs(30),
        trial: Duration::from_secs(10 * 60),
    };
}

/// How the watcher works on the machine; tests fake it. It only handles processes it started.
pub trait Ops {
    /// True once the old background part has released `Local\VilicusHelper` (it holds it until
    /// it exits), within `within`.
    fn wait_old_gone(&mut self, within: Duration) -> bool;
    /// Gets ready to see the next child come up (`Local\VilicusUp`): before it starts, as the
    /// event exists only while a handle on it is open.
    fn watch_up(&mut self) -> io::Result<()>;
    /// Starts `exe` with `args` (a background part), which becomes the current child.
    fn start(&mut self, exe: &Path, args: &[OsString]) -> io::Result<()>;
    /// True if the current child said it is up within `within`; false on timeout (or if it
    /// ended first).
    fn wait_up(&mut self, within: Duration) -> bool;
    /// `None`: the current child still runs after `within`. `Some(code)`: it ended; `code` is
    /// `None` if unknown.
    fn wait_exit(&mut self, within: Duration) -> Option<Option<u32>>;
    /// Ends the current child if it still runs.
    fn kill(&mut self);
    /// Whether the user is signing out or the computer shuts down: then Windows ends processes.
    fn session_ending(&mut self) -> bool;
    /// Puts `from` in the place of `to`, which ends up as `aside`, without a moment in which
    /// nothing is called `to`. After an error everything is as it was.
    fn replace(&mut self, from: &Path, to: &Path, aside: &Path) -> io::Result<()>;
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn copy(&mut self, from: &Path, to: &Path) -> io::Result<()>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The trial passed.
    Good,
    /// A clean exit (code 0) during the trial: nothing is put back.
    Quit,
    RolledBack {
        reason: String,
    },
    /// The user signs out or the computer shuts down: that ended the trial, not the new build.
    SessionEnded,
}

/// [`Ops::replace`], also for an exe that runs: Windows refuses to put another file in its
/// place, but not once it has a second name (a hard link; not every file system has them).
#[cfg(windows)]
fn replace_exe(from: &Path, to: &Path, aside: &Path) -> io::Result<()> {
    std::fs::hard_link(to, aside)?;
    std::fs::rename(from, to).inspect_err(|_| {
        let _ = std::fs::remove_file(aside);
    })
}

fn exit_text(code: Option<u32>) -> String {
    match code {
        Some(c) => format!("exit code {c}"),
        None => "exit code unknown".to_owned(),
    }
}

/// Runs the watch described in the module docs.
pub fn run(args: &WatchArgs, times: &Times, ops: &mut impl Ops) -> Outcome {
    log::line(format!(
        "update: watching build {} ({})",
        args.build.short(),
        args.exe.display()
    ));
    let old_gone = ops.wait_old_gone(times.old_exit);
    if !old_gone {
        // Never ended by us: the start then fails, the rollback leaves the old one running and
        // the machine still has a background part.
        log::line(format!(
            "update: the old background part still runs after {} s",
            times.old_exit.as_secs()
        ));
    }
    // Only this start needs `Up`: the rollback's start is not judged.
    if let Err(e) = ops
        .watch_up()
        .and_then(|()| ops.start(&args.exe, &args.background_args()))
    {
        return rollback(args, ops, format!("couldn't start: {e}"), old_gone);
    }
    log::line("update: started the new background part, waiting for it to come up");
    if !ops.wait_up(times.up) {
        let reason = match ops.wait_exit(Duration::ZERO) {
            Some(code) => format!("stopped before it was up ({})", exit_text(code)),
            None => format!("didn't come up within {} s", times.up.as_secs()),
        };
        return rollback(args, ops, reason, old_gone);
    }
    log::line(format!(
        "update: it is up, the trial of {} s starts",
        times.trial.as_secs()
    ));
    let began = Instant::now();
    match ops.wait_exit(times.trial) {
        None => {
            log::line("update: the trial passed");
            Outcome::Good
        }
        Some(Some(0)) => {
            log::line("update: the new background part quit cleanly during the trial");
            Outcome::Quit
        }
        Some(code) => {
            let secs = began.elapsed().as_secs();
            let reason = format!(
                "stopped after {} min {} s ({})",
                secs / 60,
                secs % 60,
                exit_text(code)
            );
            rollback(args, ops, reason, true)
        }
    }
}

/// `tried`: the old background part had ended, so the new build had its chance.
fn rollback(args: &WatchArgs, ops: &mut impl Ops, reason: String, tried: bool) -> Outcome {
    if ops.session_ending() {
        log::line(format!(
            "update: Windows ends the user's session, nothing is put back: {reason}"
        ));
        return Outcome::SessionEnded;
    }
    log::line(format!("update: rolling back: {reason}"));
    ops.kill();
    // Still there with our child gone: the new build could never have come up.
    let blocked = !tried && !ops.wait_old_gone(Duration::ZERO);
    // Session hosts started during the trial may still use the failed exe: rename, not delete.
    let failed_exe = args
        .exe
        .with_file_name(format!("vilicus-failed-{}.exe", update::file_stamp()));
    let back = put_back(args, ops, &failed_exe);
    // Before the old build starts, so it reads the record.
    let failed = FailedUpdate {
        build: args.build.as_str().to_owned(),
        reason: reason.clone(),
    };
    if blocked {
        log::line("update: not recorded as failed: the old background part never ended");
    } else if let Err(e) = update::record_failed(&args.failed_file, &failed) {
        log::line(format!("update: couldn't record the failed build: {e}"));
    }
    // Never the failed build: from its own path (this watcher's image) when it isn't back.
    let good = if back { &args.exe } else { &args.last_good };
    match ops.start(good, &args.background_args()) {
        Ok(()) => log::line(format!(
            "update: started the last good build again from {}",
            good.display()
        )),
        Err(e) => log::line(format!(
            "update: couldn't start the last good build from {}: {e}",
            good.display()
        )),
    }
    Outcome::RolledBack { reason }
}

/// Puts the last good exe back under the exe's name and the failed one at `failed_exe`. False if
/// that name holds the failed build still (e.g. one locked without delete sharing), or nothing.
fn put_back(args: &WatchArgs, ops: &mut impl Ops, failed_exe: &Path) -> bool {
    match ops.replace(&args.last_good, &args.exe, failed_exe) {
        Ok(()) => {
            log::line(format!(
                "update: put the last good exe back; the new one is {}",
                failed_exe.display()
            ));
            return true;
        }
        Err(e) => log::line(format!(
            "update: couldn't replace the new exe in one step: {e}"
        )),
    }
    let moved_aside = match ops.rename(&args.exe, failed_exe) {
        Ok(()) => {
            log::line(format!(
                "update: moved the new exe to {}",
                failed_exe.display()
            ));
            true
        }
        Err(e) => {
            log::line(format!("update: couldn't move the new exe aside: {e}"));
            false
        }
    };
    // Whether the last good build is under the exe's name again (otherwise that name holds
    // the failed build, e.g. one locked without delete sharing, or nothing).
    let mut back = match ops.rename(&args.last_good, &args.exe) {
        Ok(()) => {
            log::line("update: put the last good exe back");
            true
        }
        Err(e) => {
            log::line(format!("update: couldn't put the last good exe back: {e}"));
            false
        }
    };
    if !back && moved_aside {
        // Nothing is under the name the logon entry starts: a copy of the last good exe.
        match ops.copy(&args.last_good, &args.exe) {
            Ok(()) => {
                log::line(format!(
                    "update: copied the last good exe to {}",
                    args.exe.display()
                ));
                back = true;
            }
            Err(e) => log::line(format!(
                "update: couldn't copy the last good exe to {}: {e}",
                args.exe.display()
            )),
        }
    }
    back
}

/// The `update-watch` subcommand: the real watch. Always ends normally.
#[cfg(windows)]
pub fn run_real(args: &WatchArgs) {
    // Before the background part (0x280, the default): the watcher must not see it end and take
    // that for a failure. 0x3FF is the highest level a program may take.
    // SAFETY: plain call. A failure leaves the order open; `session_ending` still tells.
    unsafe { windows_sys::Win32::System::Threading::SetProcessShutdownParameters(0x3FF, 0) };
    let mut ops = WindowsOps {
        token: std::env::var("VILICUS_TOKEN").ok(),
        ..Default::default()
    };
    let outcome = run(args, &Times::REAL, &mut ops);
    log::line(format!("update: finished: {outcome:?}"));
}

#[cfg(not(windows))]
pub fn run_real(_args: &WatchArgs) {
    log::line("update: the watcher is only supported on Windows");
}

#[cfg(windows)]
const POLL: Duration = Duration::from_millis(200);

/// How long a background part that finds another one running stays while an update watcher
/// waits: less than the watcher does ([`Times::REAL`]`.up`).
#[cfg(windows)]
pub const STAND_BY: Duration = Duration::from_secs(25);

/// How long it stays after saying that its build is up: a watcher looks every [`POLL`], and one
/// that found it ended before it saw the signal would roll back.
#[cfg(windows)]
const LINGER: Duration = Duration::from_secs(2);

/// What a background part that finds another one running does (see [`stand_by`]).
#[cfg(windows)]
pub enum StandBy {
    /// The other one ended: this one holds the lock now and serves.
    Serve(crate::instance::Guard),
    /// The other one runs the same build and is up: this one ends with exit code 0.
    HandedOver,
    /// An error, as without an update.
    Refuse,
}

/// Held by a background part of `build` from the moment it is up, so that another one can tell
/// that this very build runs already ([`stand_by`]).
#[cfg(windows)]
pub fn mark_up(prefix: &str, build: &BuildId) -> io::Result<Option<crate::instance::Guard>> {
    crate::instance::acquire_named(&up_mark(prefix, build))
}

#[cfg(windows)]
fn up_mark(prefix: &str, build: &BuildId) -> String {
    format!("{prefix}Up-{}", build.as_str())
}

/// For a background part of `build` that finds another one running. In the moment between the
/// old one's end and the watcher's start of the new one, the window (or the logon entry) may
/// have started the new build itself. The watcher's own start of it must not fail then: any
/// watcher, also an older build's, would take that for a failed build and roll it back.
///
/// So while a watcher waits, this waits (for at most `within`) until the other one has ended or
/// is up with this same build. Then it says so again (the watcher may have missed it) and stays
/// long enough for the watcher to notice before exit code 0.
#[cfg(windows)]
pub fn stand_by(prefix: &str, build: Option<&BuildId>, within: Duration) -> io::Result<StandBy> {
    use crate::signal::{self, Signal};
    let deadline = Instant::now() + within;
    while signal::is_waited_for_named(prefix, Signal::Up) {
        if let Some(guard) = crate::instance::acquire_named(&format!("{prefix}Helper"))? {
            return Ok(StandBy::Serve(guard));
        }
        if let Some(build) = build
            && crate::instance::exists(&up_mark(prefix, build))?
        {
            signal::raise_named(prefix, Signal::Up)?;
            std::thread::sleep(LINGER);
            return Ok(StandBy::HandedOver);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(POLL.min(left));
    }
    Ok(StandBy::Refuse)
}

/// The production [`Ops`]: keeps the `Child` it started and only ever ends that one.
#[cfg(windows)]
#[derive(Default)]
struct WindowsOps {
    child: Option<std::process::Child>,
    waiter: Option<crate::signal::Waiter>,
    /// The token the old background part was given, for the ones started here.
    token: Option<String>,
}

#[cfg(windows)]
impl Ops for WindowsOps {
    fn wait_old_gone(&mut self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        loop {
            match crate::instance::is_running() {
                Ok(false) => return true,
                Ok(true) => {}
                Err(e) => log::line(format!("update: can't tell whether it still runs: {e}")),
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(POLL.min(left));
        }
    }

    fn watch_up(&mut self) -> io::Result<()> {
        use crate::signal::{Signal, Waiter};
        self.waiter = Some(Waiter::new(&[Signal::Up])?);
        Ok(())
    }

    fn start(&mut self, exe: &Path, args: &[OsString]) -> io::Result<()> {
        let token = self.token.as_deref();
        self.child = Some(crate::autostart::start_background_process(
            exe, args, token,
        )?);
        Ok(())
    }

    fn wait_up(&mut self, within: Duration) -> bool {
        let Some(waiter) = &self.waiter else {
            return false;
        };
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if waiter.wait(Some(POLL.min(left))).is_some() {
                return true;
            }
            if let Some(child) = &mut self.child
                && !matches!(child.try_wait(), Ok(None))
            {
                return false;
            }
            if left.is_zero() {
                return false;
            }
        }
    }

    fn wait_exit(&mut self, within: Duration) -> Option<Option<u32>> {
        let child = self.child.as_mut()?;
        let deadline = Instant::now() + within;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status.code().map(|c| c as u32)),
                Ok(None) => {}
                Err(_) => return Some(None),
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            std::thread::sleep(POLL.min(left));
        }
    }

    fn kill(&mut self) {
        if let Some(child) = &mut self.child
            && matches!(child.try_wait(), Ok(None))
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn session_ending(&mut self) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};
        // SAFETY: this reads a system metric and has no pointer arguments.
        unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
    }

    fn replace(&mut self, from: &Path, to: &Path, aside: &Path) -> io::Result<()> {
        replace_exe(from, to, aside)
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn copy(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::copy(from, to).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: WatchArgs,
    }

    #[cfg(windows)]
    mod standing_by {
        use super::*;
        use crate::{
            instance::acquire_named,
            signal::{Signal, Waiter},
        };

        /// Names of this test only.
        fn prefix(test: &str) -> String {
            format!(r"Local\VilicusTest{}{test}", std::process::id())
        }

        const LONG: Duration = Duration::from_secs(30);

        #[test]
        fn without_a_watcher_a_second_background_part_is_refused_at_once() {
            let p = prefix("Plain");
            let _other = acquire_named(&format!("{p}Helper")).unwrap().unwrap();
            let _up = mark_up(&p, &build()).unwrap();
            let began = Instant::now();
            let found = stand_by(&p, Some(&build()), LONG).unwrap();
            assert!(matches!(found, StandBy::Refuse));
            assert!(began.elapsed() < Duration::from_secs(5));
        }

        #[test]
        fn the_same_build_already_up_is_a_hand_over() {
            let p = prefix("HandOver");
            let _other = acquire_named(&format!("{p}Helper")).unwrap().unwrap();
            // The watcher, which didn't wait yet when the other one came up.
            let watcher = Waiter::new_named(&p, &[Signal::Up]).unwrap();
            let _up = mark_up(&p, &build()).unwrap();
            let (seen, handed_over) = std::thread::scope(|s| {
                let child = s.spawn(|| {
                    let found = stand_by(&p, Some(&build()), LONG).unwrap();
                    matches!(found, StandBy::HandedOver)
                });
                let seen = watcher.wait(Some(LONG));
                // Still there when the watcher looks, so it sees "up", then exit code 0.
                assert!(!child.is_finished());
                (seen, child.join().unwrap())
            });
            assert_eq!(seen, Some(Signal::Up));
            assert!(handed_over);
        }

        #[test]
        fn a_background_part_that_ends_is_replaced() {
            let p = prefix("Ends");
            let other = acquire_named(&format!("{p}Helper")).unwrap().unwrap();
            let _watcher = Waiter::new_named(&p, &[Signal::Up]).unwrap();
            std::thread::scope(|s| {
                let child = s.spawn(|| {
                    let found = stand_by(&p, Some(&build()), LONG).unwrap();
                    matches!(found, StandBy::Serve(_))
                });
                std::thread::sleep(Duration::from_millis(500));
                assert!(!child.is_finished(), "it didn't wait");
                drop(other);
                assert!(child.join().unwrap());
            });
        }

        #[test]
        fn another_build_is_no_hand_over() {
            let p = prefix("OtherBuild");
            let _other = acquire_named(&format!("{p}Helper")).unwrap().unwrap();
            let watcher = Waiter::new_named(&p, &[Signal::Up]).unwrap();
            let old = BuildId::parse("20261124T120000Z-0000000").unwrap();
            let _up = mark_up(&p, &old).unwrap();
            let within = Duration::from_millis(500);
            let found = stand_by(&p, Some(&build()), within).unwrap();
            assert!(matches!(found, StandBy::Refuse));
            assert_eq!(watcher.wait(Some(Duration::ZERO)), None);
        }
    }

    /// Scripted answers and a record of the calls. Each `*_results` answers its calls in
    /// order, then `Ok`.
    struct FakeOps {
        old_gone: bool,
        watch_up_results: Vec<io::Result<()>>,
        start_results: Vec<io::Result<()>>,
        rename_results: Vec<io::Result<()>>,
        copy_results: Vec<io::Result<()>>,
        /// Whether `replace` works; if not (no hard links), the renames do it.
        replaces: bool,
        session_ending: bool,
        up: bool,
        exit: Option<Option<u32>>,
        /// Answer of `wait_exit(ZERO)`, asked after a failed `wait_up`.
        exit_now: Option<Option<u32>>,
        calls: Vec<String>,
        /// The arguments of each start.
        start_args: Vec<Vec<OsString>>,
        failed_file: PathBuf,
        /// The failed list as the latest start found it.
        recorded_at_restart: Option<Vec<FailedUpdate>>,
    }

    fn next_result(results: &mut Vec<io::Result<()>>) -> io::Result<()> {
        if results.is_empty() {
            Ok(())
        } else {
            results.remove(0)
        }
    }

    impl FakeOps {
        fn new(failed_file: &Path) -> FakeOps {
            FakeOps {
                old_gone: true,
                watch_up_results: Vec::new(),
                start_results: Vec::new(),
                rename_results: Vec::new(),
                copy_results: Vec::new(),
                replaces: false,
                session_ending: false,
                up: true,
                exit: None,
                exit_now: None,
                calls: Vec::new(),
                start_args: Vec::new(),
                failed_file: failed_file.to_owned(),
                recorded_at_restart: None,
            }
        }
        fn starts(&self) -> usize {
            self.calls
                .iter()
                .filter(|c| c.starts_with("start "))
                .count()
        }
        /// The path of the latest start.
        fn last_start(&self) -> Option<&str> {
            self.calls
                .iter()
                .rev()
                .find_map(|c| c.strip_prefix("start "))
        }
    }

    impl Ops for FakeOps {
        fn wait_old_gone(&mut self, _: Duration) -> bool {
            self.calls.push("wait_old_gone".into());
            self.old_gone
        }
        fn watch_up(&mut self) -> io::Result<()> {
            self.calls.push("watch_up".into());
            next_result(&mut self.watch_up_results)
        }
        fn start(&mut self, exe: &Path, args: &[OsString]) -> io::Result<()> {
            self.calls.push(format!("start {}", exe.display()));
            self.start_args.push(args.to_vec());
            self.recorded_at_restart = Some(update::read_failed(&self.failed_file));
            next_result(&mut self.start_results)
        }
        fn wait_up(&mut self, _: Duration) -> bool {
            self.calls.push("wait_up".into());
            self.up
        }
        fn wait_exit(&mut self, within: Duration) -> Option<Option<u32>> {
            self.calls.push(format!("wait_exit {}", within.as_millis()));
            if within.is_zero() {
                self.exit_now
            } else {
                self.exit
            }
        }
        fn kill(&mut self) {
            self.calls.push("kill".into());
        }
        fn session_ending(&mut self) -> bool {
            self.session_ending
        }
        fn replace(&mut self, from: &Path, to: &Path, _aside: &Path) -> io::Result<()> {
            if !self.replaces {
                return Err(io::ErrorKind::Unsupported.into());
            }
            self.calls
                .push(format!("replace {} {}", from.display(), to.display()));
            Ok(())
        }
        fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            self.calls
                .push(format!("rename {} {}", from.display(), to.display()));
            next_result(&mut self.rename_results)
        }
        fn copy(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            self.calls
                .push(format!("copy {} {}", from.display(), to.display()));
            next_result(&mut self.copy_results)
        }
    }

    const TIMES: Times = Times {
        old_exit: Duration::from_millis(10),
        up: Duration::from_millis(20),
        trial: Duration::from_millis(30),
    };

    fn build() -> BuildId {
        BuildId::parse("20261125T120000Z-abc1234").unwrap()
    }

    fn args(dir: &Path) -> WatchArgs {
        WatchArgs {
            exe: dir.join("vilicus.exe"),
            last_good: dir.join("vilicus-last-good.exe"),
            build: build(),
            failed_file: dir.join("failed.toml"),
            listen: None,
            shell: None,
        }
    }

    fn renames(ops: &FakeOps) -> Vec<&String> {
        ops.calls
            .iter()
            .filter(|c| c.starts_with("rename "))
            .collect()
    }

    #[test]
    fn up_and_trial_passed_is_good() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        assert_eq!(run(&a, &TIMES, &mut ops), Outcome::Good);
        assert!(renames(&ops).is_empty());
        assert_eq!(ops.starts(), 1);
        assert!(ops.calls.contains(&format!("start {}", a.exe.display())));
        assert!(!ops.calls.contains(&"kill".to_owned()));
    }

    #[test]
    fn waits_for_the_old_part_before_starting() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.old_gone = false;
        ops.start_results = vec![Err(io::Error::other("already running"))];
        let outcome = run(&a, &TIMES, &mut ops);
        assert!(matches!(outcome, Outcome::RolledBack { .. }));
        assert_eq!(ops.calls[0], "wait_old_gone");
        assert_eq!(ops.calls[1], "watch_up");
        assert!(ops.calls[2].starts_with("start "));
        // The old part keeps running: the Ops has no way to end it, only the current child.
        assert_eq!(ops.starts(), 2);
        // The new build had no chance to come up, so it isn't recorded as failed.
        assert!(update::read_failed(&a.failed_file).is_empty());
    }

    #[test]
    fn not_up_in_time_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.up = false;
        let outcome = run(&a, &TIMES, &mut ops);
        assert_eq!(
            outcome,
            Outcome::RolledBack {
                reason: "didn't come up within 0 s".into()
            }
        );
        let r = renames(&ops);
        assert_eq!(r.len(), 2);
        let first = format!("rename {} ", a.exe.display());
        assert!(r[0].starts_with(&first));
        assert!(r[0].contains("vilicus-failed-") && r[0].ends_with(".exe"));
        assert_eq!(
            *r[1],
            format!("rename {} {}", a.last_good.display(), a.exe.display())
        );
        assert!(ops.calls.contains(&"kill".to_owned()));
        assert_eq!(ops.starts(), 2);
        // The record was already there when the old build started again.
        let expected = vec![FailedUpdate {
            build: build().as_str().into(),
            reason: "didn't come up within 0 s".into(),
        }];
        assert_eq!(ops.recorded_at_restart, Some(expected.clone()));
        assert_eq!(update::read_failed(&a.failed_file), expected);
    }

    #[test]
    fn stopped_before_it_was_up_names_the_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.up = false;
        ops.exit_now = Some(Some(7));
        assert_eq!(
            run(&a, &TIMES, &mut ops),
            Outcome::RolledBack {
                reason: "stopped before it was up (exit code 7)".into()
            }
        );
    }

    #[test]
    fn start_error_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.start_results = vec![Err(io::Error::other("boom"))];
        let outcome = run(&a, &TIMES, &mut ops);
        assert_eq!(
            outcome,
            Outcome::RolledBack {
                reason: "couldn't start: boom".into()
            }
        );
        assert_eq!(renames(&ops).len(), 2);
        assert_eq!(ops.starts(), 2);
        assert!(!ops.calls.contains(&"wait_up".to_owned()));
        assert_eq!(update::read_failed(&a.failed_file).len(), 1);
    }

    #[test]
    fn a_crash_during_the_trial_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.exit = Some(Some(3));
        let Outcome::RolledBack { reason } = run(&a, &TIMES, &mut ops) else {
            panic!("expected a rollback");
        };
        assert!(reason.starts_with("stopped after 0 min "), "{reason}");
        assert!(reason.ends_with("(exit code 3)"), "{reason}");
        assert_eq!(renames(&ops).len(), 2);
        assert_eq!(ops.starts(), 2);
    }

    #[test]
    fn a_clean_quit_during_the_trial_puts_nothing_back() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.exit = Some(Some(0));
        assert_eq!(run(&a, &TIMES, &mut ops), Outcome::Quit);
        assert!(renames(&ops).is_empty());
        assert_eq!(ops.starts(), 1);
        assert!(update::read_failed(&a.failed_file).is_empty());
    }

    #[test]
    fn a_sign_out_during_the_trial_puts_nothing_back() {
        // Windows ends the new build during the trial, or before it is up, or hinders its start.
        for (up, exit, exit_now, start) in [
            (true, Some(Some(1)), None, Ok(())),
            (true, Some(None), None, Ok(())),
            (false, None, Some(Some(1)), Ok(())),
            (true, None, None, Err(io::Error::other("shutting down"))),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let a = args(dir.path());
            let mut ops = FakeOps::new(&a.failed_file);
            ops.session_ending = true;
            (ops.up, ops.exit, ops.exit_now) = (up, exit, exit_now);
            ops.start_results = vec![start];
            assert_eq!(run(&a, &TIMES, &mut ops), Outcome::SessionEnded);
            assert!(renames(&ops).is_empty());
            assert_eq!(ops.starts(), 1);
            assert!(update::read_failed(&a.failed_file).is_empty());
        }
    }

    #[test]
    fn a_rollback_replaces_the_exe_in_one_step() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.up = false;
        ops.replaces = true;
        let outcome = run(&a, &TIMES, &mut ops);
        assert!(matches!(outcome, Outcome::RolledBack { .. }));
        let replace = format!("replace {} {}", a.last_good.display(), a.exe.display());
        assert!(ops.calls.contains(&replace), "{:?}", ops.calls);
        assert!(renames(&ops).is_empty() && copies(&ops).is_empty());
        assert_eq!(ops.last_start(), Some(a.exe.display().to_string().as_str()));
        assert_eq!(update::read_failed(&a.failed_file).len(), 1);
    }

    /// Session hosts started during the trial still run from the failed exe.
    #[cfg(windows)]
    #[test]
    fn an_exe_is_replaced_while_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let [exe, good, aside] = ["a.exe", "good.exe", "aside.exe"].map(|n| dir.path().join(n));
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        std::fs::copy(system.join("ping.exe"), &exe).unwrap();
        let failed = std::fs::read(&exe).unwrap();
        std::fs::write(&good, b"good").unwrap();
        let mut child = std::process::Command::new(&exe)
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let missing = replace_exe(&dir.path().join("none.exe"), &exe, &aside);
        let untouched = std::fs::read(&exe).unwrap() == failed && !aside.exists();
        let done = replace_exe(&good, &exe, &aside);
        let ran = matches!(child.try_wait(), Ok(None));
        let _ = child.kill();
        let _ = child.wait();
        assert!(ran && missing.is_err() && untouched);
        done.unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"good");
        assert!(std::fs::read(&aside).unwrap() == failed);
        assert!(!good.exists());
    }

    fn copies(ops: &FakeOps) -> Vec<&String> {
        ops.calls
            .iter()
            .filter(|c| c.starts_with("copy "))
            .collect()
    }

    fn locked() -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    }

    #[test]
    fn a_locked_failed_exe_rolls_back_to_the_last_good_one_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.up = false;
        // The failed exe is locked (no delete sharing): neither rename works.
        ops.rename_results = vec![locked(), locked()];
        let outcome = run(&a, &TIMES, &mut ops);
        assert!(matches!(outcome, Outcome::RolledBack { .. }));
        assert_eq!(renames(&ops).len(), 2);
        // The exe's name still holds the failed build: nothing is copied over it.
        assert!(copies(&ops).is_empty());
        assert_eq!(ops.starts(), 2);
        assert_eq!(
            ops.last_start(),
            Some(a.last_good.display().to_string().as_str())
        );
        assert_eq!(update::read_failed(&a.failed_file).len(), 1);
    }

    #[test]
    fn when_the_last_good_exe_cant_go_back_it_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.up = false;
        // Moved aside, but the last good exe can't take the exe's name.
        ops.rename_results = vec![Ok(()), locked()];
        let outcome = run(&a, &TIMES, &mut ops);
        assert!(matches!(outcome, Outcome::RolledBack { .. }));
        assert_eq!(
            copies(&ops),
            [&format!(
                "copy {} {}",
                a.last_good.display(),
                a.exe.display()
            )]
        );
        // The copy is the last good build, under the name the logon entry starts.
        assert_eq!(ops.starts(), 2);
        assert_eq!(ops.last_start(), Some(a.exe.display().to_string().as_str()));
    }

    #[test]
    fn when_neither_rename_nor_copy_works_the_last_good_exe_starts_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.up = false;
        ops.rename_results = vec![Ok(()), locked()];
        ops.copy_results = vec![Err(io::Error::other("disk full"))];
        run(&a, &TIMES, &mut ops);
        assert_eq!(copies(&ops).len(), 1);
        // Nothing is under the exe's name: the last good build starts from its own path.
        assert_eq!(ops.starts(), 2);
        assert_eq!(
            ops.last_start(),
            Some(a.last_good.display().to_string().as_str())
        );
    }

    #[test]
    fn a_failure_to_watch_for_up_doesnt_stop_the_rollback_start() {
        let dir = tempfile::tempdir().unwrap();
        let a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        // Every attempt to open the `Up` event fails.
        ops.watch_up_results = (0..3).map(|_| Err(io::Error::other("no event"))).collect();
        let outcome = run(&a, &TIMES, &mut ops);
        assert_eq!(
            outcome,
            Outcome::RolledBack {
                reason: "couldn't start: no event".into()
            }
        );
        // The new build never started; the last good one did, back under the exe's name.
        assert_eq!(ops.starts(), 1);
        assert_eq!(ops.last_start(), Some(a.exe.display().to_string().as_str()));
        assert!(!ops.calls.contains(&"wait_up".to_owned()));
        assert_eq!(
            ops.recorded_at_restart.as_ref().map(Vec::len),
            Some(1),
            "recorded before the start"
        );
    }

    #[test]
    fn the_old_parts_options_reach_the_new_build_and_the_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = args(dir.path());
        let mut ops = FakeOps::new(&a.failed_file);
        run(&a, &TIMES, &mut ops);
        assert_eq!(ops.start_args, [vec![OsString::from("background")]]);

        a.listen = Some("100.64.0.5:7777".into());
        a.shell = Some(r"C:\Program Files\PowerShell\7\pwsh.exe".into());
        let mut ops = FakeOps::new(&a.failed_file);
        ops.up = false;
        run(&a, &TIMES, &mut ops);
        let expected = [
            "background",
            "--listen=100.64.0.5:7777",
            r"--shell=C:\Program Files\PowerShell\7\pwsh.exe",
        ]
        .map(OsString::from);
        assert_eq!(ops.start_args, [&expected, &expected]);
    }

    #[test]
    fn args_round_trip_through_the_cli() {
        let a = WatchArgs {
            exe: PathBuf::from(r"C:\Program Files\vilicus\vilicus.exe"),
            last_good: PathBuf::from(r"C:\x y\vilicus-last-good.exe"),
            build: build(),
            failed_file: PathBuf::from(r"C:\data\failed.toml"),
            listen: Some("100.64.0.5:7777".into()),
            shell: Some("-odd shell.exe".into()),
        };
        let mut argv: Vec<OsString> = vec!["vilicus".into()];
        argv.extend(a.to_args());
        let parsed = TestCli::try_parse_from(argv).unwrap();
        assert_eq!(parsed.args, a);
    }
}
