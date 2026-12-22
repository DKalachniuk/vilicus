//! The controllers' settings on this machine, which machine runs each controller (the claims),
//! and Pause, kept by the background part in `controllers.toml`
//! (`%APPDATA%\vilicus\controllers.toml`).
//!
//! - **The file** holds `[[project]]` tables (`name`, `on`, `instructions`, `summary_time`,
//!   `rev`, and when set `gave_up`, `prompted_on`: the local date its daily summary was last
//!   asked for, and `missed_summary`), a `[root]` table (`on`, `folder`, `instructions`, `rev`,
//!   `gave_up`), a `[pause]` table (`paused`, `rev`) and `[[claim]]` tables (`project`: the
//!   project's key, none for the root; `machine`, `on`, `rev`). It is written whole,
//!   atomically, after every change. A file that can't be read is never replaced: the settings
//!   are empty, a change of them is refused until the file is fixed (it is read again then),
//!   and the pause and the claims are kept in memory meanwhile. No error quotes the file.
//! - **Revisions.** A change takes the time as its rev, or just past the rev before it (of the
//!   setting, and of the claim or pause it replaces): two changes in one millisecond still move
//!   forward, and the user's latest action wins over a claim from a clock a little ahead.
//! - **Shared** (`controller_state` on the links, see `links`): the pause and the claims, a
//!   [`Sharing`], merged by [`merge_state`]. A claim that wins and turns a controller on for
//!   another machine turns this machine's setting for it off (its instructions kept): only one
//!   machine runs each controller. A machine claims a controller by turning it on, or by
//!   changing it while it runs there; turning it off elsewhere claims nothing.
//! - **Kept running** (`supervisor`): the supervisor starts the controllers that are on here,
//!   starts them again when they end, gives up on one that keeps ending (`gave_up`, until its
//!   setting changes), and ends those turned off or moved away. Which session each one runs in
//!   is kept here too (memory only), for the windows.
//! - **The daily summary** (`supervisor`): on working days, once a project controller's summary
//!   time is reached, it is asked for its standup summary (`prompted_on`), or, when it isn't
//!   running, the day's summary is missed (`missed_summary`, until a summary is posted or the
//!   day is over). One turned on after that day's time starts with the next working day's.
//! - **The caps** on the controllers' starts and tells: `allowances`, counted per machine in
//!   `allowances.json`.
//!
//! [`Controllers`]' lock is a leaf: nothing else is taken while it is held. Each change is saved
//! and announced (`watch`) under it, so saves and announcements keep their order.

use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use vilicus_protocol::{
    AgentProvider, ControllerClaim, ControllerInfo, ControllerSettings, PeerMsg, PromptSchedule,
    ScheduleStatus, Uuid,
};

use crate::{
    clock::{Clock, LocalTime, SystemClock},
    config::write_atomic,
    link::lock,
    log,
    projects::{check_folder, key, known_name},
};

mod allowances;
pub(crate) mod factory;
mod scheduler;
mod supervisor;

pub(crate) use allowances::{Allowances, allow};
pub use supervisor::ControllerTiming;
pub(crate) use supervisor::{WELCOME, codex_context, worker_mcp_args};
pub(crate) use supervisor::{controller_task, spawn_supervisor, summary_now};

/// The most characters of the user's instructions for one controller.
const INSTRUCTIONS_MAX: usize = 20_000;
/// The most claims taken from one `controller_state`.
const MAX_CLAIMS: usize = 1000;
/// The highest rev taken from another member: what the file can hold.
const MAX_REV: u64 = i64::MAX as u64;
/// Why a project whose controller is on here isn't renamed.
const RENAME_REFUSED: &str = "Turn its controller off first";
/// A project controller's summary time when the file doesn't say.
const SUMMARY_TIME: &str = "09:00";

/// What `controller_state` carries between members, saved in `controllers.toml` too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Sharing {
    pub paused: bool,
    pub paused_rev: u64,
    /// One per controller, the root's first, then by project key.
    pub claims: Vec<ControllerClaim>,
}

impl Sharing {
    /// As it goes out on a link.
    pub fn message(&self) -> PeerMsg {
        PeerMsg::ControllerState {
            paused: self.paused,
            paused_rev: self.paused_rev,
            claims: self.claims.clone(),
        }
    }

    /// The claim held for the controller of `project` (a key; `None`: the root).
    fn claim(&self, project: Option<&str>) -> Option<&ControllerClaim> {
        let at = self.position(project).ok()?;
        Some(&self.claims[at])
    }

    /// Where the claim for `project` is, or would go.
    fn position(&self, project: Option<&str>) -> Result<usize, usize> {
        (self.claims).binary_search_by(|c| c.project.as_deref().cmp(&project))
    }

    /// `claim` in place of the one held for its controller, if it beats that one (or there is
    /// none): whether it took it.
    fn take(&mut self, claim: &ControllerClaim) -> bool {
        match self.position(claim.project.as_deref()) {
            Ok(at) if beats(claim, &self.claims[at]) => self.claims[at] = claim.clone(),
            Ok(_) => return false,
            Err(at) => self.claims.insert(at, claim.clone()),
        }
        true
    }

    /// As taken from another member: claims of valid projects only (by key), at most
    /// [`MAX_CLAIMS`], and nothing with a rev the file couldn't hold.
    fn sanitized(&self) -> Sharing {
        let (paused, paused_rev) = if self.paused_rev <= MAX_REV {
            (self.paused, self.paused_rev)
        } else {
            (false, 0)
        };
        let claims = (self.claims.iter())
            .filter(|c| c.rev <= MAX_REV)
            .filter_map(|c| {
                let project = match &c.project {
                    Some(p) => Some(key(&known_name("Project", p).ok()?)),
                    None => None,
                };
                Some(ControllerClaim {
                    project,
                    ..c.clone()
                })
            })
            .take(MAX_CLAIMS)
            .collect();
        Sharing {
            paused,
            paused_rev,
            claims,
        }
    }
}

/// Whether claim `a` wins over claim `b` (of one controller): the higher rev, then the higher
/// machine id, then on. A total order, so every member settles on the same claim.
fn beats(a: &ControllerClaim, b: &ControllerClaim) -> bool {
    (a.rev, a.machine, a.on) > (b.rev, b.machine, b.on)
}

/// Takes `theirs` (another member's state) into `local`: the pause if its rev is higher (at the
/// same rev, paused wins), and for each controller the claim that wins (see `beats`). True when
/// `local` changed. Pure: what a winning claim does to this machine's settings is
/// `apply_claims`'.
pub(crate) fn merge_state(local: &mut Sharing, theirs: &Sharing) -> bool {
    let mut changed = false;
    if (theirs.paused_rev, theirs.paused) > (local.paused_rev, local.paused) {
        local.paused = theirs.paused;
        local.paused_rev = theirs.paused_rev;
        changed = true;
    }
    for claim in &theirs.claims {
        changed |= local.take(claim);
    }
    changed
}

/// Why `apply_claims` turned a controller off here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnedOff {
    /// The winning claim turns it on on another machine (it was turned on there later).
    MovedAway,
    /// The winning claim turns it off on this machine: another member recorded the turn-off
    /// while this one was away (`Controllers::turn_off_away`), later than it was turned on.
    FromElsewhere,
}

/// Turns off each of `settings` that is on here while the claim that wins for its controller
/// beats this machine's own and either turns it on on another machine or turns it off on this
/// one (see [`TurnedOff`]). The names of those turned off (`None`: the root) and why. Nothing
/// without this machine's id (`me` nil: no network): its own claims would look like another
/// machine's. A winning off claim of another machine turns nothing off here: a machine that
/// turns off a controller it doesn't run claims it for itself only (see `store`).
fn apply_claims(
    settings: &mut [Setting],
    sharing: &Sharing,
    me: Uuid,
) -> Vec<(Option<String>, TurnedOff)> {
    let mut off = Vec::new();
    if me.is_nil() {
        return off;
    }
    for setting in settings.iter_mut().filter(|s| s.settings.on) {
        let ours = setting.claim(me);
        let Some(winner) = sharing.claim(ours.project.as_deref()) else {
            continue;
        };
        if !beats(winner, &ours) {
            continue;
        }
        let why = match (winner.on, winner.machine == me) {
            (true, false) => TurnedOff::MovedAway,
            (false, true) => TurnedOff::FromElsewhere,
            _ => continue,
        };
        setting.settings.on = false;
        off.push((setting.settings.project.clone(), why));
    }
    off
}

/// One controller's settings here, and when they were set.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Setting {
    factory: factory::Store,
    automation: vilicus_protocol::automation::AutomationMemory,
    welcome_pending: bool,
    schedule_status: BTreeMap<Uuid, ScheduleStatus>,
    settings: ControllerSettings,
    rev: u64,
    /// It kept ending and the supervisor stopped starting it (see [`Controllers::give_up`]),
    /// until the setting changes.
    gave_up: bool,
    /// The local date (`YYYY-MM-DD`) its daily summary was last due and asked for (or missed):
    /// it isn't asked for again that day. A project controller's only.
    prompted_on: Option<String>,
    /// That day's summary couldn't be asked for: its controller wasn't running. Until a summary
    /// is posted, or that day is over.
    missed_summary: bool,
}

enum Setup<'a> {
    Edit { here: Option<String>, host: &'a str },
    FirstRoot,
}

impl Setting {
    /// The key of its controller: the project's, or `None` for the root.
    fn key(&self) -> Option<String> {
        self.settings.project.as_deref().map(key)
    }

    /// The claim this machine (`me`) made with it.
    fn claim(&self, me: Uuid) -> ControllerClaim {
        ControllerClaim {
            project: self.key(),
            machine: me,
            on: self.settings.on,
            rev: self.rev,
        }
    }

    /// As windows see it, with the session it runs in now (`sessions`, by key). Its
    /// `last_summary` is the feed's (`Hub::controllers` fills it).
    fn info(&self, sessions: &HashMap<Option<String>, Uuid>) -> ControllerInfo {
        ControllerInfo {
            factory: self
                .settings
                .project
                .as_ref()
                .map(|_| Box::new(self.factory.board.clone())),
            settings: self.settings.clone(),
            rev: self.rev,
            session: sessions.get(&self.key()).copied(),
            gave_up: self.gave_up,
            missed_summary: self.missed_summary,
            schedule_status: self.schedule_status.clone(),
            last_summary: None,
        }
    }

    /// Whether its daily summary is due on the local date `today` at the local time `hm`
    /// (hour, minute): a project controller that is on, whose summary time has been reached and
    /// which wasn't asked for one today yet.
    fn summary_due(&self, today: &str, hm: (u8, u8)) -> bool {
        let s = &self.settings;
        s.project.is_some()
            && s.on
            && self.prompted_on.as_deref() != Some(today)
            && summary_hm(&s.summary_time).is_some_and(|at| at <= hm)
    }
}

impl Controllers {
    /// Also read settings on a previous controller host when the controller moves.
    pub(crate) fn automation_memory(
        &self,
        project: &str,
    ) -> Result<(Option<Uuid>, vilicus_protocol::automation::AutomationMemory), String> {
        let state = lock(&self.state);
        if let Some(why) = &state.unreadable {
            return Err(format!("Cannot read automation decisions: {why}"));
        }
        let k = key(project);
        let Some(at) = state.find(Some(&k)) else {
            return Ok((None, Default::default()));
        };
        let row = &state.settings[at];
        let session = state
            .sessions
            .get(&Some(k))
            .copied()
            .filter(|_| row.settings.on);
        Ok((session, row.automation.clone()))
    }

    pub(crate) fn record_automation(
        &self,
        project: &str,
        controller: Uuid,
        suggestion: Option<vilicus_protocol::automation::Suggestion>,
        me: Uuid,
        now: u64,
    ) -> Result<(), String> {
        use vilicus_protocol::automation::SavedSuggestion;
        let mut state = lock(&self.state);
        if state.writable(me)? {
            self.bump();
        }
        if state.sharing.paused {
            return Err("Controllers are paused".into());
        }
        let k = key(project);
        let at = state
            .find(Some(&k))
            .ok_or("Project controller unavailable")?;
        if !state.settings[at].settings.on || state.sessions.get(&Some(k)) != Some(&controller) {
            return Err("A running controller for this project is required".into());
        }
        let mut rows = state.settings.clone();
        let memory = &mut rows[at].automation;
        if let Some(mut suggestion) = suggestion {
            suggestion.pattern = suggestion.pattern.trim().to_owned();
            if suggestion.pattern.is_empty()
                || suggestion.pattern.len() > 160
                || suggestion.detail.trim().is_empty()
                || suggestion.detail.len() > 1024
            {
                return Err("Supply a pattern of 1–160 bytes and a detail of 1–1024 bytes".into());
            }
            let existing = memory
                .suggestions
                .iter_mut()
                .find(|r| key(&r.suggestion.pattern) == key(&suggestion.pattern));
            let saved = SavedSuggestion {
                suggestion,
                updated_at: now,
            };
            if let Some(existing) = existing {
                *existing = saved;
            } else {
                memory.suggestions.push(saved);
            }
        }
        memory.reviewed_at = Some(now);
        state.save_as(&rows, &state.sharing)?;
        state.settings = rows;
        Ok(())
    }
}

/// The (hour, minute) of a summary time `HH:MM`, if it is one.
fn summary_hm(time: &str) -> Option<(u8, u8)> {
    let time = check_summary_time(time).ok()?;
    let (h, m) = time.split_once(':')?;
    Some((h.parse().ok()?, m.parse().ok()?))
}

/// The settings in order: the root's first, then the projects' by key.
fn sort(settings: &mut [Setting]) {
    settings.sort_by_cached_key(Setting::key);
}

/// This machine's controllers (see the module's comment).
pub(crate) struct Controllers {
    state: Mutex<State>,
    /// The local time cron schedules are matched against (the hub's clock).
    clock: Arc<dyn Clock>,
    /// Bumped at every change of the settings, the pause or the claims (under the lock).
    changed: watch::Sender<u64>,
}

struct State {
    /// Where everything is saved; `None` keeps it in memory (tests).
    file: Option<PathBuf>,
    /// Why the file can't be read, while it can't: nothing is saved, and the settings can't
    /// be changed.
    unreadable: Option<String>,
    /// Set by `stop`: the next background part owns the file from then on.
    stopped: bool,
    /// One per controller (see `sort`).
    settings: Vec<Setting>,
    sharing: Sharing,
    /// The session each controller runs in here now, by key (the supervisor's): memory only.
    sessions: HashMap<Option<String>, Uuid>,
    /// Set when the controllers went from running to paused, until `take_pause` takes it (or
    /// they resume): their working sessions get interrupted then (see `Hub::interrupt` for how
    /// often a session gets an Esc).
    pause_pending: bool,
    /// How many times they went from running to paused here (memory only): numbers each pause.
    pause_gen: u64,
}

impl State {
    /// Takes note of the pause as it is now, after a change from `was`.
    fn paused_from(&mut self, was: bool) {
        match (was, self.sharing.paused) {
            (false, true) => {
                self.pause_pending = true;
                self.pause_gen += 1;
            }
            (_, false) => self.pause_pending = false,
            (true, true) => {}
        }
    }
}

impl Controllers {
    /// Worker schedules belong to the current session of an enabled project controller.
    pub(crate) fn running_projects(&self) -> HashMap<Uuid, String> {
        let state = lock(&self.state);
        if state.stopped || state.sharing.paused {
            return HashMap::new();
        }
        state
            .settings
            .iter()
            .filter(|s| s.settings.on)
            .filter_map(|s| {
                let project = s.settings.project.as_ref()?;
                Some((*state.sessions.get(&s.key())?, project.clone()))
            })
            .collect()
    }

    /// Reads `file` (`None`: in memory only); a missing file is no settings, no claims, not
    /// paused. The second value is a warning for the log when the file can't be read:
    /// everything starts empty then, and the file stays as it is. (Claims made while this
    /// machine was away reach it over the links, see [`Controllers::merge`].)
    pub fn load(file: Option<PathBuf>) -> (Controllers, Option<String>) {
        let (contents, unreadable) = match file.as_deref().map(read) {
            None => (Contents::default(), None),
            Some(Ok(contents)) => (contents, None),
            Some(Err(why)) => (Contents::default(), Some(why)),
        };
        let warning = unreadable.as_ref().zip(file.as_ref()).map(|(why, path)| {
            format!(
                "the controllers file {} can't be read ({why}); no controller runs here, and \
                 their settings can't be changed until it is fixed or deleted",
                path.display()
            )
        });
        let state = State {
            file,
            unreadable,
            stopped: false,
            settings: contents.settings,
            sharing: contents.sharing,
            sessions: HashMap::new(),
            pause_pending: false,
            pause_gen: 0,
        };
        let controllers = Controllers {
            state: Mutex::new(state),
            clock: Arc::new(SystemClock),
            changed: watch::Sender::new(0),
        };
        (controllers, warning)
    }

    /// Matches cron schedules against `clock` (the hub's) from now on.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Controllers {
        self.clock = clock;
        self
    }

    /// Every controller set up here: the root's first, then the projects' by key.
    pub fn list(&self) -> Vec<ControllerInfo> {
        self.view().0
    }

    /// Whether the network's controllers are paused.
    pub fn paused(&self) -> bool {
        lock(&self.state).sharing.paused
    }

    /// [`Controllers::list`] and [`Controllers::paused`] at one moment.
    pub fn view(&self) -> (Vec<ControllerInfo>, bool) {
        let state = lock(&self.state);
        let info = |s: &Setting| s.info(&state.sessions);
        let list = state.settings.iter().map(info).collect();
        (list, state.sharing.paused)
    }

    /// The pause the controllers went into since this was last asked (and haven't resumed
    /// from), by its number: once per pause, so that one caller interrupts them.
    pub fn take_pause(&self) -> Option<u64> {
        let mut state = lock(&self.state);
        std::mem::take(&mut state.pause_pending).then_some(state.pause_gen)
    }

    /// The number of the pause the controllers are in, if they are paused (for tests: how
    /// often a session is interrupted is the hub's, see `Hub::interrupt`).
    #[cfg(test)]
    pub fn pause_generation(&self) -> Option<u64> {
        let state = lock(&self.state);
        state.sharing.paused.then_some(state.pause_gen)
    }

    /// A session of the controller `project` (a key; `None`: the root) runs again: it is no
    /// longer given up (its setting stays as it is). Saved and announced; whether it was given
    /// up.
    pub fn clear_gave_up(&self, project: Option<&str>) -> bool {
        let mut state = lock(&self.state);
        let Some(at) = state.find(project).filter(|&at| state.settings[at].gave_up) else {
            return false;
        };
        state.settings[at].gave_up = false;
        state.save();
        self.bump();
        true
    }

    /// The supervisor stops starting the controller `project` (a key; `None`: the root): it
    /// kept ending. Only while its setting is still `rev` and on, and it hasn't given up yet;
    /// any change of the setting clears it (see [`Controllers::set`]). Saved (a failure is
    /// logged) and announced; whether it gave up now.
    pub fn give_up(&self, project: Option<&str>, rev: u64) -> bool {
        let mut state = lock(&self.state);
        let Some(at) = state.find(project) else {
            return false;
        };
        let setting = &mut state.settings[at];
        if setting.rev != rev || !setting.settings.on || setting.gave_up {
            return false;
        }
        setting.gave_up = true;
        state.save();
        self.bump();
        true
    }

    /// The controller `project` (a key; `None`: the root) runs in `session` here now (`None`:
    /// in none). Announced when that changed, and then true; never saved.
    pub fn set_session(&self, project: Option<&str>, session: Option<Uuid>) -> bool {
        let mut state = lock(&self.state);
        let key = project.map(str::to_owned);
        let changed = match session {
            Some(id) => state.sessions.insert(key, id) != Some(id),
            None => state.sessions.remove(&key).is_some(),
        };
        if changed {
            self.bump();
        }
        changed
    }

    /// The project controllers (their names here) whose daily summary is due on the local date
    /// `today` (`YYYY-MM-DD`) at the local time `hm` (hour, minute): on here, their summary time
    /// reached, and not asked for one today yet. (Which days are working days is the caller's.)
    pub fn summaries_due(&self, today: &str, hm: (u8, u8)) -> Vec<String> {
        let state = lock(&self.state);
        (state.settings.iter())
            .filter(|s| s.summary_due(today, hm))
            .filter_map(|s| s.settings.project.clone())
            .collect()
    }

    /// The daily summary of the controller of `project` (a key) was asked for on `today`
    /// (`missed`: it couldn't be, its controller wasn't running): not again that day. Saved (a
    /// failure is logged), and announced when `missed_summary` changed.
    pub fn summary_prompted(&self, project: &str, today: &str, missed: bool) {
        let mut state = lock(&self.state);
        let Some(at) = state.find(Some(project)) else {
            return;
        };
        let setting = &mut state.settings[at];
        setting.prompted_on = Some(today.to_owned());
        let changed = std::mem::replace(&mut setting.missed_summary, missed) != missed;
        state.save();
        if changed {
            self.bump();
        }
    }

    /// It is the local date `today` (`YYYY-MM-DD`): a summary missed on another day isn't
    /// today's any more. Saved and announced if one was.
    pub fn forget_missed_before(&self, today: &str) {
        let mut state = lock(&self.state);
        let mut changed = false;
        for s in state.settings.iter_mut() {
            if s.missed_summary && s.prompted_on.as_deref() != Some(today) {
                s.missed_summary = false;
                changed = true;
            }
        }
        if changed {
            state.save();
            self.bump();
        }
    }

    /// A summary of `project` (a key) was posted here: it is no longer missed (saved, if it
    /// was). Announced either way, if the controller is set up here: its `last_summary` moved.
    pub fn summary_posted(&self, project: &str) {
        let mut state = lock(&self.state);
        let Some(at) = state.find(Some(project)) else {
            return;
        };
        if std::mem::take(&mut state.settings[at].missed_summary) {
            state.save();
        }
        self.bump();
    }

    /// Whether `stop` was called: the next background part owns the controllers.
    pub fn stopped(&self) -> bool {
        lock(&self.state).stopped
    }

    /// The pause and the claims, as they go to the other members.
    pub fn sharing(&self) -> Sharing {
        lock(&self.state).sharing.clone()
    }

    /// A counter that changes whenever the settings, the pause or the claims may have.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Stores `s` at `now`, after the checks (see `checked`): `here` is the project's name as
    /// defined on this machine (`None`: it isn't, or `s` is the root's), `host` this machine's
    /// name for the refusal. Its rev is `now` or just past the one before, and it clears
    /// `gave_up`. Turned on, or changed while the winning claim is this machine's (`me`), it
    /// becomes this machine's claim for the controller: a setting turned on here turns it off
    /// where it ran before. Turned off where it doesn't run, it claims nothing. A project that
    /// isn't defined here is refused, but for turning off one set up here (the project may
    /// have gone). A project controller turned on (it was off, or is new) once its summary
    /// time has been reached that day (`local`: the local time of `now`) isn't asked for that
    /// day's summary: it starts summarising the next working day. Saved, then announced; an
    /// error if it can't be saved (nothing changes then).
    pub fn set(
        &self,
        s: ControllerSettings,
        here: Option<String>,
        host: &str,
        me: Uuid,
        now: u64,
        local: Option<LocalTime>,
    ) -> Result<(), String> {
        self.store(s, Setup::Edit { here, host }, me, now, local)
    }

    pub fn start_first_root(
        &self,
        provider: AgentProvider,
        folder: &Path,
        me: Uuid,
        now: u64,
    ) -> Result<(), String> {
        let settings = ControllerSettings {
            provider,
            on: true,
            project: None,
            folder: Some(folder.to_string_lossy().into_owned()),
            codex_skip_permissions: provider == AgentProvider::Codex,
            instructions: String::new(),
            summary_time: String::new(),
            schedules: None,
        };
        self.store(settings, Setup::FirstRoot, me, now, None)
    }

    pub fn welcome_pending(&self, rev: u64) -> bool {
        let state = lock(&self.state);
        state.find(None).is_some_and(|at| {
            let root = &state.settings[at];
            root.welcome_pending && root.rev == rev
        })
    }

    pub fn welcome_delivered(&self) {
        let mut state = lock(&self.state);
        if let Some(at) = state.find(None)
            && state.settings[at].welcome_pending
        {
            state.settings[at].welcome_pending = false;
            state.save();
        }
    }

    fn store(
        &self,
        s: ControllerSettings,
        setup: Setup<'_>,
        me: Uuid,
        now: u64,
        local: Option<LocalTime>,
    ) -> Result<(), String> {
        let mut s = checked(s)?;
        let mut state = lock(&self.state);
        if state.writable(me)? {
            self.bump();
        }
        let welcome_pending = matches!(setup, Setup::FirstRoot);
        if welcome_pending
            && (state.find(None).is_some() || state.sharing.claim(None).is_some_and(|c| c.on))
        {
            return Err(
                "A root controller is already configured. Open it from the sidebar.".into(),
            );
        }
        if let Setup::Edit { here, host } = setup
            && let Some(name) = &s.project
        {
            let held = state.find(Some(&key(name)));
            s.project = match (here, held) {
                (Some(here), _) => Some(here),
                (None, Some(at)) if !s.on => state.settings[at].settings.project.clone(),
                (None, _) => {
                    return Err(format!("Project {} has no folder on {host}", name.trim()));
                }
            };
        }
        let k = s.project.as_deref().map(key);
        let held = state.find(k.as_deref());
        let before = held.map_or(0, |at| state.settings[at].rev);
        let claimed = state.sharing.claim(k.as_deref()).map_or(0, |c| c.rev);
        // The day's summary stays asked for (or missed) through a change of the setting.
        let (mut prompted_on, missed_summary) = held.map_or((None, false), |at| {
            let held = &state.settings[at];
            (held.prompted_on.clone(), held.missed_summary)
        });
        // Turned on once today's summary time has come: a new controller's first act would be a
        // standup about nothing. (One that was on already is asked as usual.)
        let turned_on = s.on && held.is_none_or(|at| !state.settings[at].settings.on);
        if turned_on
            && let Some(local) = local
            && summary_hm(&s.summary_time).is_some_and(|at| at <= (local.hour, local.minute))
        {
            prompted_on = Some(local.day());
        }
        let previous = held.map(|at| &state.settings[at]);
        if s.schedules.is_none() {
            s.schedules = previous.and_then(|old| old.settings.schedules.clone());
        } else if let Some(old) = previous.and_then(|p| p.settings.schedules.as_deref()) {
            // Windows from before `schedule_permissions` drop the choice: keep the stored one.
            // (Current windows never turn a choice back into `None`.)
            for schedule in
                (s.schedules.iter_mut().flatten()).filter(|s| s.skip_permissions.is_none())
            {
                schedule.skip_permissions =
                    (old.iter().find(|o| o.id == schedule.id)).and_then(|o| o.skip_permissions);
            }
        }
        let schedule_status = scheduler::reconcile(&s, previous, now, &*self.clock);
        let setting = Setting {
            factory: previous.map(|p| p.factory.clone()).unwrap_or_default(),
            automation: previous.map(|p| p.automation.clone()).unwrap_or_default(),
            welcome_pending: welcome_pending
                || (s.on && previous.is_some_and(|p| p.welcome_pending)),
            schedule_status,
            settings: s,
            rev: now.max(before.max(claimed).saturating_add(1)),
            gave_up: false,
            prompted_on,
            missed_summary,
        };
        let mut settings = state.settings.clone();
        let mut sharing = state.sharing.clone();
        match held {
            Some(at) => settings[at] = setting.clone(),
            None => {
                settings.push(setting.clone());
                sort(&mut settings);
            }
        }
        // Turned off where it doesn't run, it claims nothing: that claim could beat a newer
        // `on` of another machine that hasn't reached this one yet, and both would run it.
        let ours = (sharing.claim(k.as_deref())).is_some_and(|c| c.machine == me);
        if setting.settings.on || ours {
            sharing.take(&setting.claim(me));
        }
        state.save_as(&settings, &sharing)?;
        (state.settings, state.sharing) = (settings, sharing);
        self.bump();
        Ok(())
    }

    /// Pauses or resumes the network's controllers at `now` (rev `now` or just past the one
    /// before, also when it was so already: the latest action wins). Saved (a failure is
    /// logged), then announced.
    pub fn set_paused(&self, paused: bool, now: u64) {
        let mut state = lock(&self.state);
        let was = state.sharing.paused;
        state.sharing.paused = paused;
        state.sharing.paused_rev = now.max(state.sharing.paused_rev.saturating_add(1));
        state.paused_from(was);
        state.save();
        self.bump();
    }

    /// Takes in another member's state (see `merge_state`), and turns off what runs elsewhere
    /// now (`me`: this machine). True when something changed: then it is saved (a failure is
    /// logged) and announced.
    pub fn merge(&self, theirs: &Sharing, me: Uuid) -> bool {
        let theirs = theirs.sanitized();
        let off = {
            let mut state = lock(&self.state);
            let was = state.sharing.paused;
            if !merge_state(&mut state.sharing, &theirs) {
                return false;
            }
            state.paused_from(was);
            let state = &mut *state;
            let off = apply_claims(&mut state.settings, &state.sharing, me);
            state.save();
            self.bump();
            off
        };
        for (project, why) in off {
            let which = project.map_or_else(|| "root".to_owned(), |p| format!("{p}'s"));
            log::line(match why {
                TurnedOff::MovedAway => format!(
                    "the {which} controller was turned on on another machine; it is off here now"
                ),
                TurnedOff::FromElsewhere => format!(
                    "the {which} controller was turned off from another machine while this one \
                     was away; it is off here now"
                ),
            });
        }
        true
    }

    /// The claims as this machine has them, for the windows (see `ServerMsg::Controllers`).
    pub fn claims(&self) -> Vec<ControllerClaim> {
        lock(&self.state).sharing.claims.clone()
    }

    /// Records that the controller of `project` (`None`: the root) running on the member
    /// `target`, which is away, is to be turned off: a claim of `target` with `on: false` and a
    /// rev past the winning claim's (`now`, or just past it), which the links pass on and which
    /// turns `target`'s setting off when it gets there (`apply_claims`), unless `target` turned
    /// it on again later. No setting changes here. Refused when the winning claim turns it on
    /// on a machine other than `target` (the window's view is out of date), without this
    /// machine's id (`me` nil: no network), or for `target` = `me` (turn it off with `set`).
    /// Nothing to do when the winning claim is that turn-off already. Saved, then announced.
    pub fn turn_off_away(
        &self,
        project: Option<&str>,
        target: Uuid,
        me: Uuid,
        now: u64,
    ) -> Result<(), String> {
        if me.is_nil() {
            return Err("This machine is in no network".into());
        }
        if target.is_nil() || target == me {
            return Err("That controller runs on this machine: turn it off here".into());
        }
        let k = match project {
            Some(p) => Some(key(&known_name("Project", p)?)),
            None => None,
        };
        let mut state = lock(&self.state);
        if state.writable(me)? {
            self.bump();
        }
        let winner = state.sharing.claim(k.as_deref()).cloned();
        if let Some(w) = &winner {
            if w.on && w.machine != target {
                return Err("That controller runs on another machine now".into());
            }
            if !w.on && w.machine == target {
                return Ok(());
            }
        }
        let claim = ControllerClaim {
            project: k,
            machine: target,
            on: false,
            rev: now.max(winner.map_or(0, |w| w.rev).saturating_add(1)),
        };
        let mut sharing = state.sharing.clone();
        sharing.take(&claim);
        state.save_as(&state.settings, &sharing)?;
        state.sharing = sharing;
        self.bump();
        Ok(())
    }

    /// Whether project `previous` (a key) may be called `name` from now on, as far as its
    /// controller goes (see [`Controllers::rename`]).
    pub fn check_rename(&self, previous: &str, name: &str) -> Result<(), String> {
        lock(&self.state).renamed(previous, name).map(drop)
    }

    /// Project `previous` (a key) is called `name` from now on: what is kept about its
    /// controller goes with it (settings, schedules, suggestions). Refused while the controller
    /// is on, unless only the case changes: its claim and session go by the key. Settings kept
    /// under the new name (of a project removed here) take the old one in exchange, so none are
    /// lost; refused if they are on. No claim changes: a setting that is off claims nothing, and
    /// the claims under the old name are still true of it on the other machines. Saved, then
    /// announced; an error if it can't be saved (nothing changes then). The name the settings
    /// had, for undoing it; `None` if nothing changed.
    pub fn rename(&self, previous: &str, name: &str, me: Uuid) -> Result<Option<String>, String> {
        let mut state = lock(&self.state);
        if state.writable(me)? {
            self.bump();
        }
        let Some((settings, before)) = state.renamed(previous, name)? else {
            return Ok(None);
        };
        state.save_as(&settings, &state.sharing)?;
        state.settings = settings;
        let (old, new) = (Some(previous.to_owned()), Some(key(name)));
        if old != new {
            let (a, b) = (state.sessions.remove(&old), state.sessions.remove(&new));
            state.sessions.extend(a.map(|id| (new, id)));
            state.sessions.extend(b.map(|id| (old, id)));
        }
        self.bump();
        Ok(Some(before))
    }

    /// Drops the claims of other machines (this machine, `me`, left its network: they are of
    /// the network before). Saved and announced if any went.
    pub fn forget_others(&self, me: Uuid) {
        let mut state = lock(&self.state);
        let before = state.sharing.claims.len();
        state.sharing.claims.retain(|c| c.machine == me);
        if state.sharing.claims.len() != before {
            state.save();
            self.bump();
        }
    }

    /// From now on nothing is saved, and the settings can't be changed: the next background
    /// part owns the file.
    pub fn stop(&self) {
        lock(&self.state).stopped = true;
    }

    /// Under the lock.
    fn bump(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }
}

impl State {
    /// Where the setting of the controller `project` (a key; `None`: the root) is.
    fn find(&self, project: Option<&str>) -> Option<usize> {
        (self.settings.iter()).position(|s| s.key().as_deref() == project)
    }

    /// The settings once project `previous` (a key) is called `name`, and the name its own had;
    /// `None` when nothing changes, or why it can't be (see [`Controllers::rename`]).
    fn renamed(
        &self,
        previous: &str,
        name: &str,
    ) -> Result<Option<(Vec<Setting>, String)>, String> {
        let Some(at) = self.find(Some(previous)) else {
            return Ok(None);
        };
        let before = (self.settings[at].settings.project.clone()).unwrap_or_default();
        if before == name {
            return Ok(None);
        }
        let new = key(name);
        let mut settings = self.settings.clone();
        if new != previous {
            let other = self.find(Some(&new));
            if [Some(at), other]
                .into_iter()
                .flatten()
                .any(|i| settings[i].settings.on)
            {
                return Err(RENAME_REFUSED.into());
            }
            if let Some(other) = other {
                settings[other].settings.project = Some(before.clone());
            }
        }
        settings[at].settings.project = Some(name.to_owned());
        sort(&mut settings);
        Ok(Some((settings, before)))
    }

    /// Whether the settings may change now, or why not. A file that couldn't be read is read
    /// again: once it can be, it is taken in (true: announce it) with the pause and the claims
    /// learned meanwhile, which may turn off what it has on (`me`: this machine), and saved.
    fn writable(&mut self, me: Uuid) -> Result<bool, String> {
        if self.stopped {
            return Err("Vilicus is stopping here; try again in a moment".into());
        }
        let (Some(_), Some(path)) = (&self.unreadable, &self.file) else {
            return Ok(false);
        };
        let contents = read(path).map_err(|why| {
            format!("controllers.toml can't be read ({why}); fix or delete it first")
        })?;
        log::line(format!(
            "the controllers file {} can be read again",
            path.display()
        ));
        let mut sharing = contents.sharing;
        merge_state(&mut sharing, &self.sharing);
        let was = self.sharing.paused;
        self.settings = contents.settings;
        self.sharing = sharing;
        self.paused_from(was);
        self.unreadable = None;
        apply_claims(&mut self.settings, &self.sharing, me);
        self.save();
        Ok(true)
    }

    /// Saves everything; a failure is logged. Nothing while the file can't be read, or once
    /// stopped.
    fn save(&self) {
        if let Err(e) = self.save_as(&self.settings, &self.sharing) {
            log::line(e);
        }
    }

    /// Saves `settings` and `sharing` (nothing while the file can't be read, or once stopped).
    fn save_as(&self, settings: &[Setting], sharing: &Sharing) -> Result<(), String> {
        let Some(path) = &self.file else {
            return Ok(());
        };
        if self.unreadable.is_some() || self.stopped {
            return Ok(());
        }
        let cant = |e: &dyn std::fmt::Display| format!("can't write controllers.toml: {e}");
        let text = toml::to_string(&FileContents::of(settings, sharing)).map_err(|e| cant(&e))?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| cant(&e))?;
        }
        write_atomic(path, &text).map_err(|e| cant(&e))
    }
}

/// The settings' checks that need nothing but `s`: a project controller's summary time
/// (`HH:MM`, 00:00–23:59, trimmed), the instructions (at most 20,000 characters), and while
/// the root is on, its folder (`check_folder`). `s` as stored: a project controller has no
/// folder, the root no summary time.
fn checked(mut s: ControllerSettings) -> Result<ControllerSettings, String> {
    scheduler::validate(&mut s)?;
    if s.project.is_some() {
        s.summary_time = check_summary_time(&s.summary_time)?;
        s.folder = None;
    } else {
        s.summary_time = String::new();
    }
    if s.instructions.chars().count() > INSTRUCTIONS_MAX {
        return Err("Instructions must be at most 20,000 characters".into());
    }
    if s.project.is_none() {
        s.folder = (s.folder.as_deref().map(str::trim))
            .filter(|f| !f.is_empty())
            .map(str::to_owned);
        if s.on {
            let folder = (s.folder.as_deref()).ok_or("The root controller needs a folder")?;
            check_folder(folder)?;
        }
    }
    Ok(s)
}

/// `time` trimmed, if it is `HH:MM` from 00:00 to 23:59.
fn check_summary_time(time: &str) -> Result<String, String> {
    let time = time.trim();
    let two = |part: &str, below: u8| {
        part.len() == 2
            && part.bytes().all(|b| b.is_ascii_digit())
            && part.parse::<u8>().is_ok_and(|n| n < below)
    };
    match time.split_once(':') {
        Some((h, m)) if two(h, 24) && two(m, 60) => Ok(time.to_owned()),
        _ => Err("Summary time must look like 09:00".into()),
    }
}

// --- The file -----------------------------------------------------------------------------

/// What the file holds, as used.
#[derive(Default)]
struct Contents {
    settings: Vec<Setting>,
    sharing: Sharing,
}

#[derive(Serialize, Deserialize, Default)]
struct FileContents {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<RootEntry>,
    #[serde(default)]
    pause: PauseEntry,
    #[serde(default)]
    project: Vec<ProjectEntry>,
    #[serde(default)]
    claim: Vec<ClaimEntry>,
}

#[derive(Serialize, Deserialize, Default)]
struct PauseEntry {
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    rev: u64,
}

#[derive(Serialize, Deserialize)]
struct RootEntry {
    #[serde(default, skip_serializing_if = "is_false")]
    welcome_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schedules: Option<Vec<PromptSchedule>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    schedule_status: BTreeMap<Uuid, ScheduleStatus>,
    #[serde(default)]
    provider: AgentProvider,
    #[serde(default, skip_serializing_if = "is_false")]
    codex_skip_permissions: bool,
    #[serde(default)]
    on: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    codex_on: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder: Option<String>,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    rev: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    gave_up: bool,
}

#[derive(Serialize, Deserialize)]
struct ProjectEntry {
    #[serde(default, skip_serializing_if = "factory::Store::empty")]
    factory: factory::Store,
    #[serde(default, skip_serializing_if = "empty_memory")]
    automation: vilicus_protocol::automation::AutomationMemory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schedules: Option<Vec<PromptSchedule>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    schedule_status: BTreeMap<Uuid, ScheduleStatus>,
    name: String,
    #[serde(default)]
    provider: AgentProvider,
    #[serde(default, skip_serializing_if = "is_false")]
    codex_skip_permissions: bool,
    #[serde(default)]
    on: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    codex_on: bool,
    #[serde(default)]
    instructions: String,
    #[serde(default = "summary_time")]
    summary_time: String,
    #[serde(default)]
    rev: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    gave_up: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompted_on: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    missed_summary: bool,
}

fn summary_time() -> String {
    SUMMARY_TIME.into()
}

fn empty_memory(memory: &vilicus_protocol::automation::AutomationMemory) -> bool {
    memory.reviewed_at.is_none() && memory.suggestions.is_empty()
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize, Deserialize)]
struct ClaimEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    machine: Uuid,
    on: bool,
    rev: u64,
}

impl FileContents {
    fn of(settings: &[Setting], sharing: &Sharing) -> FileContents {
        let mut file = FileContents {
            pause: PauseEntry {
                paused: sharing.paused,
                rev: sharing.paused_rev,
            },
            ..FileContents::default()
        };
        for Setting {
            factory,
            automation,
            welcome_pending,
            settings: s,
            schedule_status,
            rev,
            gave_up,
            prompted_on,
            missed_summary,
        } in settings.iter().cloned()
        {
            // Older helpers interpret every enabled controller as Claude.
            let on = s.on && s.provider == AgentProvider::Claude;
            let codex_on = s.on && s.provider == AgentProvider::Codex;
            match s.project {
                Some(name) => file.project.push(ProjectEntry {
                    factory,
                    automation,
                    schedules: s.schedules,
                    schedule_status,
                    name,
                    provider: s.provider,
                    codex_skip_permissions: s.codex_skip_permissions,
                    on,
                    codex_on,
                    instructions: s.instructions,
                    summary_time: s.summary_time,
                    rev,
                    gave_up,
                    prompted_on,
                    missed_summary,
                }),
                None => {
                    file.root = Some(RootEntry {
                        welcome_pending,
                        schedules: s.schedules,
                        schedule_status,
                        provider: s.provider,
                        codex_skip_permissions: s.codex_skip_permissions,
                        on,
                        codex_on,
                        folder: s.folder,
                        instructions: s.instructions,
                        rev,
                        gave_up,
                    });
                }
            }
        }
        file.claim = (sharing.claims.iter())
            .map(|c| ClaimEntry {
                project: c.project.clone(),
                machine: c.machine,
                on: c.on,
                rev: c.rev,
            })
            .collect();
        file
    }

    /// As used: the settings in order, one per controller (the newest of a project listed
    /// twice), and the claims as another member's would be taken.
    fn contents(self) -> Contents {
        let mut settings: Vec<Setting> = Vec::new();
        let root = self.root.map(|r| Setting {
            factory: Default::default(),
            automation: Default::default(),
            welcome_pending: r.welcome_pending,
            schedule_status: r.schedule_status,
            settings: ControllerSettings {
                project: None,
                provider: r.provider,
                codex_skip_permissions: r.codex_skip_permissions,
                on: r.on || (r.provider == AgentProvider::Codex && r.codex_on),
                folder: r.folder,
                instructions: r.instructions,
                schedules: r.schedules,
                summary_time: String::new(),
            },
            rev: r.rev,
            gave_up: r.gave_up,
            prompted_on: None,
            missed_summary: false,
        });
        let projects = self.project.into_iter().map(|p| Setting {
            factory: p.factory,
            automation: p.automation,
            welcome_pending: false,
            schedule_status: p.schedule_status,
            settings: ControllerSettings {
                schedules: p.schedules,
                project: Some(p.name),
                provider: p.provider,
                codex_skip_permissions: p.codex_skip_permissions,
                on: p.on || (p.provider == AgentProvider::Codex && p.codex_on),
                folder: None,
                instructions: p.instructions,
                summary_time: p.summary_time,
            },
            rev: p.rev,
            gave_up: p.gave_up,
            prompted_on: p.prompted_on,
            missed_summary: p.missed_summary,
        });
        for setting in root.into_iter().chain(projects) {
            match settings.iter().position(|s| s.key() == setting.key()) {
                Some(at) if settings[at].rev < setting.rev => settings[at] = setting,
                Some(_) => {}
                None => settings.push(setting),
            }
        }
        sort(&mut settings);
        let listed = Sharing {
            paused: self.pause.paused,
            paused_rev: self.pause.rev,
            claims: (self.claim.into_iter())
                .map(|c| ControllerClaim {
                    project: c.project,
                    machine: c.machine,
                    on: c.on,
                    rev: c.rev,
                })
                .collect(),
        };
        let mut sharing = Sharing::default();
        merge_state(&mut sharing, &listed.sanitized());
        Contents { settings, sharing }
    }
}

/// What `path` holds; nothing if it doesn't exist. The error never quotes the file.
fn read(path: &Path) -> Result<Contents, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Contents::default()),
        Err(e) => return Err(e.kind().to_string()),
    };
    let parsed: FileContents = toml::from_str(&text).map_err(|e| {
        // Never `e.message()`: for a wrongly typed value it quotes the value.
        match e.span() {
            Some(span) => {
                let at = span.start.min(text.len());
                let line = text.as_bytes()[..at]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    + 1;
                format!("not valid at line {line}")
            }
            None => "not valid".to_owned(),
        }
    })?;
    let mut contents = parsed.contents();
    for setting in &mut contents.settings {
        scheduler::validate_stored(&mut setting.settings)?;
    }
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use vilicus_protocol::automation::{Suggestion, SuggestionStatus};
    use vilicus_protocol::{ControllerClaim, ControllerSettings, ProjectInfo, Uuid};

    use super::*;
    use crate::hub::{Hub, HubConfig};

    fn acme(on: bool, instructions: &str) -> ControllerSettings {
        ControllerSettings {
            project: Some("Acme".into()),
            provider: AgentProvider::Claude,
            codex_skip_permissions: false,
            on,
            folder: None,
            instructions: instructions.into(),
            schedules: None,
            summary_time: "09:00".into(),
        }
    }

    fn root(on: bool, folder: Option<&Path>) -> ControllerSettings {
        ControllerSettings {
            project: None,
            provider: AgentProvider::Claude,
            codex_skip_permissions: false,
            on,
            folder: folder.map(|f| f.to_string_lossy().into_owned()),
            instructions: "Talk to the project controllers.".into(),
            schedules: None,
            summary_time: String::new(),
        }
    }

    fn claim(project: Option<&str>, machine: Uuid, on: bool, rev: u64) -> ControllerClaim {
        ControllerClaim {
            project: project.map(str::to_owned),
            machine,
            on,
            rev,
        }
    }

    #[test]
    fn first_root_remembers_its_provider_and_welcomes_only_the_first_session() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("controllers.toml");
        let me = Uuid::new_v4();
        let load = || Controllers::load(Some(file.clone())).0;
        let store = load();
        store
            .start_first_root(AgentProvider::Codex, dir.path(), me, 100)
            .unwrap();
        let store = load();
        let root = &store.list()[0];
        assert_eq!(root.settings.provider, AgentProvider::Codex);
        assert!(root.settings.on && root.settings.codex_skip_permissions);
        assert!(store.welcome_pending(root.rev));
        assert!(
            store
                .start_first_root(AgentProvider::Claude, dir.path(), me, 101)
                .is_err()
        );
        store.set_session(None, Some(Uuid::new_v4()));
        assert!(load().welcome_pending(root.rev));
        store.welcome_delivered();
        assert!(!load().welcome_pending(root.rev));
        assert_eq!(load().list()[0].settings, root.settings);
    }

    #[test]
    fn automation_decision_survives_reload_and_settings_edits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("controllers.toml");
        let (store, _) = Controllers::load(Some(file.clone()));
        let me = Uuid::new_v4();
        let controller = Uuid::new_v4();
        let configure = |instructions| {
            store
                .set(
                    acme(true, instructions),
                    Some("Acme".into()),
                    "desk",
                    me,
                    100,
                    None,
                )
                .unwrap()
        };
        configure("");
        store.set_session(Some("acme"), Some(controller));
        let note = |pattern: &str, status| {
            Some(Suggestion {
                pattern: pattern.into(),
                status,
                detail: "Three review requests".into(),
            })
        };
        store
            .record_automation(
                "acme",
                controller,
                note("Review PRs", SuggestionStatus::Proposed),
                me,
                101,
            )
            .unwrap();
        store
            .record_automation(
                "ACME",
                controller,
                note("Review PRs", SuggestionStatus::Dismissed),
                me,
                102,
            )
            .unwrap();
        store
            .record_automation("ACME", controller, None, me, 103)
            .unwrap();
        assert!(
            store
                .record_automation("Acme", Uuid::nil(), None, me, 104)
                .is_err()
        );
        configure("Keep watching releases");
        let (loaded, warning) = Controllers::load(Some(file));
        assert!(warning.is_none(), "{warning:?}");
        let (session, memory) = loaded.automation_memory("acme").unwrap();
        assert_eq!(session, None);
        assert_eq!(memory.reviewed_at, Some(103));
        assert_eq!(memory.suggestions.len(), 1);
        assert_eq!(
            memory.suggestions[0].suggestion.status,
            SuggestionStatus::Dismissed
        );
        assert!(
            loaded
                .automation_memory("other")
                .unwrap()
                .1
                .suggestions
                .is_empty()
        );
    }

    #[test]
    fn scheduler_deadlines_survive_reload_and_legacy_settings_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("controllers.toml");
        let (store, _) = Controllers::load(Some(path.clone()));
        let schedule = PromptSchedule {
            cron: None,
            id: Uuid::new_v4(),
            enabled: true,
            minutes: 1,
            target: vilicus_protocol::ScheduleTarget::Controller,
            prompt: "Read the feed".into(),
            skip_permissions: None,
        };
        let mut settings = root(true, Some(dir.path()));
        settings.schedules = Some(vec![schedule.clone()]);
        let me = Uuid::new_v4();
        store.set(settings, None, "desk", me, 100, None).unwrap();
        let run = vilicus_protocol::ScheduleAction::Run { id: schedule.id };
        store.schedule_action(None, run.clone(), me, 200).unwrap();
        store.schedule_action(None, run, me, 201).unwrap();
        let legacy = root(true, Some(dir.path()));
        store
            .set(legacy.clone(), None, "desk", me, 1000, None)
            .unwrap();
        let (loaded, warning) = Controllers::load(Some(path));
        assert!(warning.is_none(), "{warning:?}");
        let info = &loaded.list()[0];
        assert_eq!(
            info.settings.schedules.as_deref(),
            Some(std::slice::from_ref(&schedule))
        );
        assert_eq!(info.schedule_status[&schedule.id].next_at, 60_100);
        assert!(info.schedule_status[&schedule.id].run_requested);
        let mut removed = legacy;
        removed.schedules = Some(vec![]);
        loaded.set(removed, None, "desk", me, 1100, None).unwrap();
        assert!(loaded.list()[0].schedule_status.is_empty());
    }

    #[test]
    fn names_stored_before_they_were_cleaned_keep_their_controller() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("controllers.toml");
        let (me, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let id = Uuid::from_u128(3);
        fs::write(
            &path,
            format!(
                "[[project]]\nname = \"Ac\\nme\"\non = true\nrev = 5\n\n[[project.schedules]]\n\
                 id = \"{id}\"\nenabled = true\nminutes = 5\nprompt = \"Go\"\n\n\
                 [project.schedules.target]\nkind = \"new_session\"\ntask = \"Contro\\u200eller\"\n\
                 provider = \"claude\"\n\n\
                 [[claim]]\nproject = \"ac\\nme\"\nmachine = \"{me}\"\non = true\nrev = 5\n"
            ),
        )
        .unwrap();
        let (store, warning) = Controllers::load(Some(path));
        assert_eq!(warning, None);
        assert!(store.list()[0].settings.on);
        assert_eq!(store.claims(), [claim(Some("ac\nme"), me, true, 5)]);
        // A move to another machine still reaches it, and so does a turn-off.
        assert!(store.turn_off_away(Some("Ac\nme"), other, me, 6).is_err());
        let moved = Sharing {
            claims: vec![claim(Some("ac\nme"), other, true, 9)],
            ..Sharing::default()
        };
        assert!(store.merge(&moved, me));
        assert!(!store.list()[0].settings.on);
        store.turn_off_away(Some("Ac\nme"), other, me, 10).unwrap();
        assert_eq!(store.claims(), [claim(Some("ac\nme"), other, false, 10)]);
    }

    /// A hub whose projects "Acme" and `others` are in `dir`, on the `controllers.toml` there.
    fn hub_with_projects(dir: &Path, others: &[&str]) -> Arc<Hub> {
        let hub = Hub::new(HubConfig {
            projects_file: Some(dir.join("projects.toml")),
            controllers_file: Some(dir.join("controllers.toml")),
            ..HubConfig::default()
        });
        for name in ["Acme"].iter().chain(others) {
            hub.set_project(project(name, dir), None).unwrap();
        }
        hub
    }

    fn project(name: &str, folder: &Path) -> ProjectInfo {
        ProjectInfo {
            description: String::new(),
            name: name.into(),
            color: "#7C6CF2".into(),
            folder: folder.to_string_lossy().into_owned(),
            direnv: false,
        }
    }

    /// `controllers.toml` in `dir` with Acme's controller off, all that is kept about it filled
    /// in, and `more`; what it holds.
    fn acme_off(dir: &Path, more: &[ControllerSettings]) -> Contents {
        let file = dir.join("controllers.toml");
        let (store, _) = Controllers::load(Some(file.clone()));
        let (me, controller) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut settings = acme(true, "Watch the PRs");
        settings.schedules = Some(vec![PromptSchedule {
            cron: Some("0 9 * * 1-5".into()),
            id: Uuid::from_u128(3),
            enabled: true,
            minutes: 1440,
            target: vilicus_protocol::ScheduleTarget::Controller,
            prompt: "Read the feed".into(),
            skip_permissions: Some(false),
        }]);
        let set = |s: &ControllerSettings, now| {
            store.set(s.clone(), s.project.clone(), "desk", me, now, None)
        };
        set(&settings, 100).unwrap();
        store.set_session(Some("acme"), Some(controller));
        let suggestion = Suggestion {
            pattern: "Review PRs".into(),
            status: SuggestionStatus::Dismissed,
            detail: "Three review requests".into(),
        };
        store
            .record_automation("Acme", controller, Some(suggestion), me, 101)
            .unwrap();
        store.summary_prompted("Acme", "2026-11-30", true);
        settings.on = false;
        set(&settings, 200).unwrap();
        for s in more {
            set(s, 300).unwrap();
        }
        read(&file).unwrap()
    }

    fn renamed(row: &Setting, name: &str) -> Setting {
        let mut row = row.clone();
        row.settings.project = Some(name.into());
        row
    }

    #[test]
    fn a_renamed_projects_controller_settings_go_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let before = acme_off(dir.path(), &[]);
        let hub = hub_with_projects(dir.path(), &[]);
        let now = || read(&dir.path().join("controllers.toml")).unwrap();
        // Also by case only, which is the same project.
        for (name, previous) in [("Globex", "Acme"), ("GLOBEX", "Globex")] {
            hub.set_project(project(name, dir.path()), Some(previous.into()))
                .unwrap();
            assert_eq!(now().settings, [renamed(&before.settings[0], name)]);
            assert_eq!(hub.controllers()[0].settings.project, Some(name.into()));
        }
        // It ran nowhere under the new name: nothing to claim, and the old claim stays true.
        assert_eq!(now().sharing, before.sharing);
    }

    #[test]
    fn settings_kept_under_a_projects_new_name_are_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let mut left = acme(false, "Of a project removed since");
        left.project = Some("Globex".into());
        let before = acme_off(dir.path(), &[left]);
        let hub = hub_with_projects(dir.path(), &[]);
        hub.set_project(project("Globex", dir.path()), Some("Acme".into()))
            .unwrap();
        let after = read(&dir.path().join("controllers.toml")).unwrap();
        assert_eq!(
            after.settings,
            [
                renamed(&before.settings[1], "Acme"),
                renamed(&before.settings[0], "Globex"),
            ]
        );
        assert_eq!(after.sharing, before.sharing);
    }

    #[test]
    fn a_project_takes_no_name_whose_controller_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut left = acme(true, "Of a project removed since");
        left.project = Some("Globex".into());
        let before = acme_off(dir.path(), &[left]);
        let hub = hub_with_projects(dir.path(), &[]);
        let refused = hub.set_project(project("Globex", dir.path()), Some("Acme".into()));
        assert_eq!(refused, Err(RENAME_REFUSED.into()));
        assert_eq!(hub.projects()[0].name, "Acme");
        let after = read(&dir.path().join("controllers.toml")).unwrap();
        assert_eq!(after.settings, before.settings);
    }

    #[cfg(windows)]
    #[test]
    fn a_rename_that_cannot_be_saved_changes_neither_file() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let dir = tempfile::tempdir().unwrap();
        let before = acme_off(dir.path(), &[]);
        let hub = hub_with_projects(dir.path(), &[]);
        for blocked in ["controllers.toml", "projects.toml"] {
            // Keeps it readable, but denies the rename that would replace it.
            let blocker = fs::File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(dir.path().join(blocked))
                .unwrap();
            let refused = hub.set_project(project("Globex", dir.path()), Some("Acme".into()));
            let why = refused.unwrap_err();
            assert!(why.contains(blocked), "{why}");
            drop(blocker);
            let after = read(&dir.path().join("controllers.toml")).unwrap();
            assert_eq!(after.settings, before.settings, "{blocked}");
            assert_eq!(hub.controllers()[0].settings.project, Some("Acme".into()));
            let projects = fs::read_to_string(dir.path().join("projects.toml")).unwrap();
            assert!(projects.contains("\"Acme\""), "{projects}");
            assert_eq!(hub.projects()[0].name, "Acme");
        }
        hub.set_project(project("Globex", dir.path()), Some("Acme".into()))
            .unwrap();
    }

    #[test]
    fn an_older_windows_save_keeps_each_schedules_permission_choice() {
        let (store, _) = Controllers::load(None);
        let me = Uuid::new_v4();
        let schedule = PromptSchedule {
            cron: None,
            id: Uuid::new_v4(),
            enabled: true,
            minutes: 5,
            target: vilicus_protocol::ScheduleTarget::NewSession {
                task: "Logs".into(),
                provider: AgentProvider::Codex,
            },
            prompt: "Read the logs".into(),
            skip_permissions: Some(false),
        };
        let mut settings = acme(true, "");
        settings.schedules = Some(vec![schedule.clone()]);
        store
            .set(settings.clone(), Some("Acme".into()), "desk", me, 100, None)
            .unwrap();
        // A window from before the choice existed sends the list back without it.
        settings.instructions = "Edited elsewhere".into();
        settings.schedules = Some(vec![PromptSchedule {
            skip_permissions: None,
            ..schedule.clone()
        }]);
        store
            .set(settings, Some("Acme".into()), "desk", me, 1000, None)
            .unwrap();
        let info = &store.list()[0];
        assert_eq!(
            info.settings.schedules.as_deref(),
            Some(std::slice::from_ref(&schedule))
        );
        assert_eq!(info.schedule_status[&schedule.id].next_at, 300_100);
    }

    #[test]
    fn settings_round_trip_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("controllers.toml");
        let (me, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let (c, warning) = Controllers::load(Some(file.clone()));
        assert!(warning.is_none());
        assert!(c.list().is_empty() && !c.paused());

        let instructions = "Staging: \"yes\", alone.\nProduction: ask first.\r\n\t'Quotes', \
                            \\backslashes\\ and \"\"\" too.\n";
        let codex = ControllerSettings {
            provider: AgentProvider::Codex,
            codex_skip_permissions: true,
            ..acme(true, instructions)
        };
        c.set(codex.clone(), Some("Acme".into()), "h", me, 100, None)
            .unwrap();
        c.set(root(true, Some(dir.path())), None, "h", me, 200, None)
            .unwrap();
        c.set_paused(true, 300);
        let theirs = Sharing {
            paused: true,
            paused_rev: 300,
            claims: vec![claim(Some("beta"), other, true, 250)],
        };
        assert!(c.merge(&theirs, me));
        let listed = c.list();
        assert_eq!(listed.len(), 2, "{listed:?}");
        assert_eq!(listed[0].settings, root(true, Some(dir.path())));
        assert_eq!(listed[1].settings, codex);
        assert_eq!((listed[0].rev, listed[1].rev), (200, 100));

        let (again, warning) = Controllers::load(Some(file.clone()));
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(again.list(), listed);
        assert!(again.paused());
        assert_eq!(again.sharing(), c.sharing());
        assert_eq!(again.sharing().claims.len(), 3);
        let text = fs::read_to_string(&file).unwrap();
        for table in ["[root]", "[pause]", "[[project]]", "[[claim]]"] {
            assert!(text.contains(table), "{table} missing:\n{text}");
        }
    }

    #[test]
    fn codex_root_and_project_are_disabled_to_older_helpers() {
        // The first Codex settings files used the legacy on flag for both providers.
        let earlier = r#"
            [root]
            provider = "codex"
            on = true
            [[project]]
            name = "Acme"
            provider = "codex"
            on = true
            [[project]]
            name = "Claude project"
            on = true
        "#;
        let contents = toml::from_str::<FileContents>(earlier).unwrap().contents();
        assert!(contents.settings.iter().all(|s| s.settings.on));
        let text =
            toml::to_string(&FileContents::of(&contents.settings, &contents.sharing)).unwrap();
        let disk: toml::Table = toml::from_str(&text).unwrap();
        let projects = disk["project"].as_array().unwrap();
        for entry in [&disk["root"], &projects[0]] {
            assert_eq!(entry["on"].as_bool(), Some(false));
            assert_eq!(entry["codex_on"].as_bool(), Some(true));
        }
        assert_eq!(projects[1]["on"].as_bool(), Some(true));
        assert!(projects[1].get("codex_on").is_none());
        let reloaded = toml::from_str::<FileContents>(&text).unwrap().contents();
        assert_eq!(reloaded.settings, contents.settings);
    }

    #[test]
    fn an_unreadable_file_is_kept_and_refuses_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("controllers.toml");
        fs::write(&file, "on = \"SECRET\" [[[").unwrap();
        let me = Uuid::from_u128(1);
        let (c, warning) = Controllers::load(Some(file.clone()));
        let warning = warning.expect("a warning");
        assert!(warning.contains("controllers.toml"), "{warning}");
        assert!(!warning.contains("SECRET"), "{warning}");
        let refused = (c.set(acme(true, "x"), Some("Acme".into()), "h", me, 1, None)).unwrap_err();
        assert!(
            refused.starts_with("controllers.toml can't be read"),
            "{refused}"
        );
        assert!(!refused.contains("SECRET"), "{refused}");
        // The pause and the claims still work (in memory), and nothing is written.
        c.set_paused(true, 2);
        assert!(c.paused());
        let other = Uuid::from_u128(2);
        let theirs = Sharing {
            paused: false,
            paused_rev: 0,
            claims: vec![claim(Some("acme"), other, true, 50)],
        };
        assert!(c.merge(&theirs, me));
        assert_eq!(fs::read_to_string(&file).unwrap(), "on = \"SECRET\" [[[");

        // Fixed meanwhile (here: with Acme on, set before that claim): taken in at the next
        // change, with what was learned meanwhile, and saved.
        let fixed = dir.path().join("fixed.toml");
        let (before, _) = Controllers::load(Some(fixed.clone()));
        before
            .set(acme(true, "x"), Some("Acme".into()), "h", me, 10, None)
            .unwrap();
        fs::copy(&fixed, &file).unwrap();
        let mut changes = c.watch();
        changes.borrow_and_update();
        let beta = ControllerSettings {
            project: Some("Beta".into()),
            ..acme(true, "y")
        };
        c.set(beta, Some("Beta".into()), "h", me, 60, None).unwrap();
        assert!(changes.has_changed().unwrap());
        let (again, _) = Controllers::load(Some(file));
        for c in [&c, &again] {
            let listed = c.list();
            assert_eq!(listed.len(), 2, "{listed:?}");
            assert!(!listed[0].settings.on, "Acme runs elsewhere since");
            assert!(listed[1].settings.on);
            assert!(c.paused(), "the pause made meanwhile is kept");
        }
    }

    #[test]
    fn bad_settings_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: "sh".into(),
            controllers_file: Some(dir.path().join("controllers.toml")),
            ..HubConfig::default()
        });
        let project = ProjectInfo {
            description: String::new(),
            name: "Acme".into(),
            color: "#7C6CF2".into(),
            folder: dir.path().to_string_lossy().into_owned(),
            direnv: false,
        };
        hub.set_project(project, None).unwrap();
        let refused = |s: ControllerSettings| hub.set_controller(s).unwrap_err();
        let at = |time: &str| ControllerSettings {
            summary_time: time.into(),
            ..acme(true, "x")
        };
        for bad in [
            "9:00", "24:00", "12:60", "ab:cd", "", "09:00:00", "0900", "-1:00",
        ] {
            assert_eq!(
                refused(at(bad)),
                "Summary time must look like 09:00",
                "{bad:?}"
            );
        }
        let long = "é".repeat(20_001);
        assert_eq!(
            refused(acme(true, &long)),
            "Instructions must be at most 20,000 characters"
        );
        assert_eq!(
            refused(ControllerSettings {
                project: Some(" Nope ".into()),
                ..acme(true, "x")
            }),
            "Project Nope has no folder on h"
        );
        assert_eq!(
            refused(root(true, Some(Path::new("src")))),
            "Folder must be a full path: src"
        );
        let gone = dir.path().join("gone");
        let e = refused(root(true, Some(&gone)));
        assert!(e.starts_with("Folder not found:"), "{e}");
        assert_eq!(
            refused(root(true, None)),
            "The root controller needs a folder"
        );
        assert!(hub.controllers().is_empty(), "a refusal stored something");

        // What passes: the edges, trimmed, the project under its own name here.
        for good in ["00:00", "23:59", " 07:30 "] {
            hub.set_controller(at(good)).unwrap();
        }
        let mut lower = acme(true, &"é".repeat(20_000));
        lower.project = Some(" acme ".into());
        hub.set_controller(lower).unwrap();
        let stored = hub.controllers();
        assert_eq!(stored.len(), 1, "{stored:?}");
        assert_eq!(stored[0].settings.project.as_deref(), Some("Acme"));
        assert_eq!(stored[0].settings.summary_time, "09:00");
        hub.set_controller(root(true, Some(dir.path()))).unwrap();

        // Turning one off works once its project or folder is gone here; an unknown one is
        // still refused.
        hub.remove_project("Acme").unwrap();
        hub.set_controller(acme(false, "x")).unwrap();
        hub.set_controller(root(false, Some(&gone))).unwrap();
        assert!(hub.controllers().iter().all(|c| !c.settings.on));
        assert_eq!(
            refused(ControllerSettings {
                project: Some("Nope".into()),
                ..acme(false, "x")
            }),
            "Project Nope has no folder on h"
        );
    }

    #[test]
    fn merge_takes_the_newer_pause_and_claims() {
        let (me, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut local = Sharing {
            paused: true,
            paused_rev: 10,
            claims: vec![claim(Some("acme"), me, true, 10)],
        };
        let before = local.clone();
        // An older pause and an older claim change nothing; nor does the same state again.
        let older = Sharing {
            paused: false,
            paused_rev: 9,
            claims: vec![claim(Some("acme"), other, true, 9)],
        };
        assert!(!merge_state(&mut local, &older));
        assert!(!merge_state(&mut local, &before));
        assert_eq!(local, before);
        // A newer pause wins; at the same rev, paused wins.
        let resumed = Sharing {
            paused: false,
            paused_rev: 11,
            claims: Vec::new(),
        };
        assert!(merge_state(&mut local, &resumed));
        assert_eq!((local.paused, local.paused_rev), (false, 11));
        let paused = Sharing {
            paused: true,
            ..resumed.clone()
        };
        assert!(merge_state(&mut local, &paused));
        assert!(!merge_state(&mut local, &resumed));
        assert_eq!((local.paused, local.paused_rev), (true, 11));
        // A newer claim for another machine takes the place of ours; one for a controller we
        // have no claim for is added (the root's first).
        let newer = Sharing {
            paused: false,
            paused_rev: 0,
            claims: vec![
                claim(Some("acme"), other, true, 12),
                claim(None, other, false, 3),
            ],
        };
        assert!(merge_state(&mut local, &newer));
        assert_eq!(
            local.claims,
            [
                claim(None, other, false, 3),
                claim(Some("acme"), other, true, 12)
            ]
        );
        assert!(local.paused, "an older pause changed it");

        // On this machine's settings: that newer claim turns our Acme off, its instructions
        // kept; Beta, claimed by the other machine before we turned it on, stays on.
        let (c, _) = Controllers::load(None);
        c.set(
            acme(true, "Ship it."),
            Some("Acme".into()),
            "h",
            me,
            10,
            None,
        )
        .unwrap();
        let beta = ControllerSettings {
            project: Some("Beta".into()),
            ..acme(true, "Beta's.")
        };
        c.set(beta, Some("Beta".into()), "h", me, 10, None).unwrap();
        let mut changes = c.watch();
        changes.borrow_and_update();
        let theirs = Sharing {
            paused: false,
            paused_rev: 0,
            claims: vec![
                claim(Some("acme"), other, true, 12),
                claim(Some("beta"), other, true, 5),
            ],
        };
        assert!(c.merge(&theirs, me));
        assert!(changes.has_changed().unwrap());
        let listed = c.list();
        assert_eq!(listed[0].settings, acme(false, "Ship it."));
        assert_eq!(listed[0].rev, 10, "the user's own rev is kept");
        assert!(listed[1].settings.on, "Beta was turned off");
        // Nothing new the second time; a claim about this machine itself, or one turning
        // nothing on, turns nothing off.
        assert!(!c.merge(&theirs, me));
        c.set(
            acme(true, "Ship it."),
            Some("Acme".into()),
            "h",
            me,
            20,
            None,
        )
        .unwrap();
        let echo = Sharing {
            paused: false,
            paused_rev: 0,
            claims: vec![
                claim(Some("acme"), me, true, 30),
                claim(Some("beta"), other, false, 30),
            ],
        };
        c.merge(&echo, me);
        assert!(c.list().iter().all(|c| c.settings.on));

        // Claims from another member are taken by project key, and only valid ones.
        let odd = Sharing {
            paused: true,
            paused_rev: u64::MAX,
            claims: vec![
                claim(Some(" Gamma "), other, false, 40),
                claim(Some(""), other, true, 40),
                claim(None, other, false, u64::MAX),
            ],
        };
        assert!(c.merge(&odd, me));
        assert!(!c.paused(), "a rev the file can't hold was taken");
        let keys: Vec<_> = (c.sharing().claims.into_iter())
            .map(|c| (c.project, c.rev))
            .collect();
        assert_eq!(
            keys,
            [
                (Some("acme".to_owned()), 30),
                (Some("beta".to_owned()), 30),
                (Some("gamma".to_owned()), 40)
            ]
        );

        // Without this machine's id (no network), nothing is turned off: its own claims would
        // look like another machine's.
        let (lone, _) = Controllers::load(None);
        lone.set(
            acme(true, "x"),
            Some("Acme".into()),
            "h",
            Uuid::nil(),
            10,
            None,
        )
        .unwrap();
        let newer = Sharing {
            paused: false,
            paused_rev: 0,
            claims: vec![claim(Some("acme"), other, true, 99)],
        };
        assert!(lone.merge(&newer, Uuid::nil()));
        assert!(lone.list()[0].settings.on);

        // Leaving the network drops the other machines' claims.
        c.forget_others(me);
        let left: Vec<_> = c.sharing().claims.into_iter().map(|c| c.machine).collect();
        assert_eq!(left, [me]);
    }

    #[test]
    fn a_machine_that_never_ran_it_claims_nothing_by_turning_it_off() {
        let (me, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let (c, _) = Controllers::load(None);
        // Another machine runs Acme.
        let theirs = Sharing {
            paused: false,
            paused_rev: 0,
            claims: vec![claim(Some("acme"), other, true, 100)],
        };
        assert!(c.merge(&theirs, me));
        // Set off here later (its instructions edited here, say): that claims nothing, so the
        // other machine runs it on, and only one machine does.
        (c.set(acme(false, "x"), Some("Acme".into()), "h", me, 200, None)).unwrap();
        assert_eq!(c.sharing().claims, [claim(Some("acme"), other, true, 100)]);
        assert_eq!(c.list()[0].rev, 200);
        // Turned on here, it is ours; turned off where it ran, the off claim is ours too.
        (c.set(acme(true, "x"), Some("Acme".into()), "h", me, 300, None)).unwrap();
        assert_eq!(c.sharing().claims, [claim(Some("acme"), me, true, 300)]);
        (c.set(acme(false, "x"), Some("Acme".into()), "h", me, 400, None)).unwrap();
        assert_eq!(c.sharing().claims, [claim(Some("acme"), me, false, 400)]);
        // One nobody ever turned on: no claim at all.
        let beta = ControllerSettings {
            project: Some("Beta".into()),
            ..acme(false, "y")
        };
        c.set(beta, Some("Beta".into()), "h", me, 500, None)
            .unwrap();
        assert_eq!(c.sharing().claims.len(), 1, "{:?}", c.sharing());
    }

    #[test]
    fn each_pause_is_told_once_and_numbered() {
        let me = Uuid::from_u128(1);
        let (c, _) = Controllers::load(None);
        assert_eq!((c.take_pause(), c.pause_generation()), (None, None));
        c.set_paused(true, 10);
        assert_eq!(c.pause_generation(), Some(1));
        assert_eq!(c.take_pause(), Some(1));
        assert_eq!(c.take_pause(), None, "once");
        // Paused again while paused: the same pause.
        c.set_paused(true, 20);
        assert_eq!((c.take_pause(), c.pause_generation()), (None, Some(1)));
        // Resumed, then paused again (here by another member): a new one.
        c.set_paused(false, 30);
        assert_eq!(c.pause_generation(), None);
        let theirs = Sharing {
            paused: true,
            paused_rev: 40,
            claims: Vec::new(),
        };
        assert!(c.merge(&theirs, me));
        assert_eq!(c.pause_generation(), Some(2));
        assert_eq!(c.take_pause(), Some(2));
        // Resumed before anyone asked: nothing to tell.
        c.set_paused(false, 50);
        c.set_paused(true, 60);
        c.set_paused(false, 70);
        assert_eq!(c.take_pause(), None);
    }

    #[test]
    fn each_days_summary_is_asked_for_once_and_kept_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("controllers.toml");
        let me = Uuid::from_u128(1);
        let (c, _) = Controllers::load(Some(file.clone()));
        let at_930 = ControllerSettings {
            summary_time: "09:30".into(),
            ..acme(true, "x")
        };
        c.set(at_930.clone(), Some("Acme".into()), "h", me, 10, None)
            .unwrap();
        c.set(root(true, Some(dir.path())), None, "h", me, 11, None)
            .unwrap();
        let monday = "2026-11-30";
        // Due once its time is reached; the root has no summary.
        assert!(c.summaries_due(monday, (9, 29)).is_empty());
        assert_eq!(c.summaries_due(monday, (9, 30)), ["Acme"]);
        assert_eq!(c.summaries_due(monday, (17, 0)), ["Acme"]);

        // Asked for (here: missed, its controller wasn't running): not again that day.
        let mut changes = c.watch();
        changes.borrow_and_update();
        c.summary_prompted("acme", monday, true);
        assert!(changes.has_changed().unwrap());
        assert!(c.summaries_due(monday, (23, 59)).is_empty());
        assert!(c.list()[1].missed_summary);
        assert!(!c.list()[0].missed_summary, "the root's");
        // Kept in the file, and through a change of the setting.
        let (again, _) = Controllers::load(Some(file.clone()));
        assert!(again.summaries_due(monday, (23, 59)).is_empty());
        assert!(again.list()[1].missed_summary);
        c.set(at_930, Some("Acme".into()), "h", me, 20, None)
            .unwrap();
        assert!(c.summaries_due(monday, (23, 59)).is_empty());
        assert!(c.list()[1].missed_summary);
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("prompted_on = \"2026-11-30\""), "{text}");
        assert!(text.contains("missed_summary = true"), "{text}");
        // It stays today's.
        c.forget_missed_before(monday);
        assert!(c.list()[1].missed_summary);

        // A summary posted clears it, and is announced.
        changes.borrow_and_update();
        c.summary_posted("acme");
        assert!(changes.has_changed().unwrap());
        assert!(!c.list()[1].missed_summary);
        let (again, _) = Controllers::load(Some(file.clone()));
        assert!(!again.list()[1].missed_summary);
        // The next day it is due again; asked for, nothing is missed.
        let tuesday = "2026-12-01";
        assert_eq!(c.summaries_due(tuesday, (9, 30)), ["Acme"]);
        c.summary_prompted("acme", tuesday, false);
        assert!(c.summaries_due(tuesday, (9, 30)).is_empty());
        assert!(!c.list()[1].missed_summary);
        // Missed on Wednesday: on Thursday it isn't today's any more (saved, announced).
        c.summary_prompted("acme", "2026-12-02", true);
        changes.borrow_and_update();
        c.forget_missed_before("2026-12-03");
        assert!(!c.list()[1].missed_summary);
        assert!(changes.has_changed().unwrap());
        let (again, _) = Controllers::load(Some(file.clone()));
        assert!(!again.list()[1].missed_summary);
        // A controller that is off isn't due.
        c.set(acme(false, "x"), Some("Acme".into()), "h", me, 30, None)
            .unwrap();
        assert!(c.summaries_due("2026-12-04", (9, 30)).is_empty());
    }

    #[test]
    fn a_controller_turned_on_after_its_time_starts_summarising_the_next_day() {
        let me = Uuid::from_u128(1);
        let (c, _) = Controllers::load(None);
        let monday = |hour, minute| LocalTime {
            year: 2026,
            month: 11,
            day: 30,
            weekday: 1,
            hour,
            minute,
        };
        let at_930 = |on| ControllerSettings {
            summary_time: "09:30".into(),
            ..acme(on, "x")
        };
        let set = |c: &Controllers, on, local| {
            (c.set(at_930(on), Some("Acme".into()), "h", me, 10, Some(local))).unwrap();
        };
        // New, after its time: not today, but the next day.
        set(&c, true, monday(10, 0));
        assert!(c.summaries_due("2026-11-30", (10, 0)).is_empty());
        assert_eq!(c.summaries_due("2026-12-01", (9, 30)), ["Acme"]);
        assert!(!c.list()[0].missed_summary);

        // New before its time: asked at its time.
        let (c, _) = Controllers::load(None);
        set(&c, true, monday(8, 30));
        assert!(c.summaries_due("2026-11-30", (9, 29)).is_empty());
        assert_eq!(c.summaries_due("2026-11-30", (9, 30)), ["Acme"]);
        // Changed while on, after its time: still asked (only turning on skips the day).
        set(&c, true, monday(11, 0));
        assert_eq!(c.summaries_due("2026-11-30", (11, 0)), ["Acme"]);
        // Turned off and on again after its time: not today.
        set(&c, false, monday(11, 0));
        set(&c, true, monday(11, 0));
        assert!(c.summaries_due("2026-11-30", (11, 0)).is_empty());

        // At its time exactly, it is due already: not today either.
        let (c, _) = Controllers::load(None);
        set(&c, true, monday(9, 30));
        assert!(c.summaries_due("2026-11-30", (9, 30)).is_empty());
    }

    #[test]
    fn giving_up_is_kept_until_the_setting_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("controllers.toml");
        let me = Uuid::from_u128(1);
        let (c, _) = Controllers::load(Some(file.clone()));
        (c.set(acme(true, "x"), Some("Acme".into()), "h", me, 10, None)).unwrap();
        let rev = c.list()[0].rev;
        let mut changes = c.watch();
        changes.borrow_and_update();
        // Only for the setting as it is.
        assert!(!c.give_up(Some("acme"), rev + 1));
        assert!(!c.give_up(Some("beta"), rev));
        assert!(c.give_up(Some("acme"), rev));
        assert!(!c.give_up(Some("acme"), rev), "twice");
        assert!(c.list()[0].gave_up);
        assert!(changes.has_changed().unwrap());
        // Kept in the file.
        let (again, _) = Controllers::load(Some(file.clone()));
        assert!(again.list()[0].gave_up);
        // Turned off and on again (or changed at all): cleared.
        (c.set(acme(false, "x"), Some("Acme".into()), "h", me, 20, None)).unwrap();
        assert!(!c.list()[0].gave_up);
        let off = c.list()[0].rev;
        assert!(!c.give_up(Some("acme"), off), "it is off");

        // A session of it runs again (started by hand, a late host): cleared too.
        (c.set(acme(true, "x"), Some("Acme".into()), "h", me, 30, None)).unwrap();
        let rev = c.list()[0].rev;
        assert!(c.give_up(Some("acme"), rev));
        changes.borrow_and_update();
        assert!(c.clear_gave_up(Some("acme")));
        assert!(!c.list()[0].gave_up);
        assert_eq!(c.list()[0].rev, rev, "the setting stays as it is");
        assert!(changes.has_changed().unwrap());
        assert!(!c.clear_gave_up(Some("acme")), "twice");
        let (again, _) = Controllers::load(Some(file.clone()));
        assert!(!again.list()[0].gave_up, "saved");

        // The session each runs, for the windows, in memory only.
        changes.borrow_and_update();
        let id = Uuid::from_u128(7);
        assert!(c.set_session(Some("acme"), Some(id)));
        assert!(changes.has_changed().unwrap());
        assert_eq!(c.list()[0].session, Some(id));
        changes.borrow_and_update();
        assert!(!c.set_session(Some("acme"), Some(id)));
        assert!(!changes.has_changed().unwrap(), "nothing changed");
        assert!(c.set_session(Some("acme"), None));
        assert_eq!(c.list()[0].session, None);
    }
}
