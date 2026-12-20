//! The caps on what controllers do, asked for before each start and tell ([`allow`]) and counted
//! by the background part of the controller's machine in `<claude dir>\allowances.json`, so that
//! they hold across restarts:
//! - **Starts** of sessions by a project's controller: at most 3 per task name (compared like
//!   task names) and 10 per project on one local date; only today's are kept.
//! - **Tells** from one controller to another (`tell_root`, `tell_controller`): at most 10 within
//!   a rolling hour for each (from, to).
//!
//! A refusal says which cap and asks for a needs-you instead; only what is granted counts. The
//! file is written whole after each grant. One that can't be read is logged and counted anew
//! from then on: it holds nothing but these counts. [`Allowances`]' lock is a leaf.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use vilicus_protocol::Allowance;

use crate::{
    config::write_atomic,
    hub::Hub,
    link::lock,
    log,
    projects::{check_name, key},
};

/// Starts of one task name per project and local date.
const STARTS_PER_TASK: usize = 3;
/// Starts per project and local date.
const STARTS_PER_PROJECT: usize = 10;
/// Tells from one controller to another per rolling hour.
const TELLS_PER_HOUR: usize = 10;
const HOUR_MS: u64 = 3_600_000;

/// What `allowances.json` holds: the grants still counted.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Counts {
    #[serde(default)]
    starts: Vec<Start>,
    #[serde(default)]
    tells: Vec<Tell>,
}

/// A start granted on the local date `date` (`YYYY-MM-DD`), of task `task` in project
/// `project` (their keys).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Start {
    date: String,
    project: String,
    task: String,
}

/// A tell granted at `at` (unix ms) from `from` to `to` (project keys; none: the root
/// controller).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Tell {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<String>,
    at: u64,
}

/// The counts of this machine's controllers (see the module's comment).
pub(crate) struct Allowances {
    state: Mutex<State>,
}

struct State {
    /// Where the counts are saved; `None` keeps them in memory (no Claude sessions here, tests).
    file: Option<PathBuf>,
    counts: Counts,
    /// Set by `stop`: the next background part counts from then on.
    stopped: bool,
}

impl Allowances {
    /// Reads `file` (`None`: in memory only); a missing file is nothing counted yet. The second
    /// value is a warning for the log when the file can't be read: the counts start anew then.
    pub fn load(file: Option<PathBuf>) -> (Allowances, Option<String>) {
        let (counts, warning) = match &file {
            None => (Counts::default(), None),
            Some(path) => match read(path) {
                Ok(counts) => (counts, None),
                Err(why) => {
                    let warning = format!(
                        "the allowances file {} can't be read ({why}); the caps on the \
                         controllers' starts and tells count anew",
                        path.display()
                    );
                    (Counts::default(), Some(warning))
                }
            },
        };
        let state = State {
            file,
            counts,
            stopped: false,
        };
        let allowances = Allowances {
            state: Mutex::new(state),
        };
        (allowances, warning)
    }

    /// Grants a start of task `task` in project `project` (their keys) on the local date
    /// `today`, if neither cap is reached (`name`: the project's name, for the refusal). Saved
    /// (a failure is logged).
    fn start(&self, project: &str, task: &str, name: &str, today: &str) -> Result<(), String> {
        let mut state = lock(&self.state);
        state.live()?;
        state.counts.starts.retain(|s| s.date == today);
        let of_project = (state.counts.starts.iter()).filter(|s| s.project == project);
        let all = of_project.clone().count();
        let of_task = of_project.filter(|s| s.task == task).count();
        let refused = |n: usize, cap: usize| {
            format!(
                "{name}'s controller started {n} sessions today (the cap is {cap}); post a \
                 needs you instead"
            )
        };
        if all >= STARTS_PER_PROJECT {
            return Err(refused(all, STARTS_PER_PROJECT));
        }
        if of_task >= STARTS_PER_TASK {
            return Err(refused(of_task, STARTS_PER_TASK));
        }
        state.counts.starts.push(Start {
            date: today.to_owned(),
            project: project.to_owned(),
            task: task.to_owned(),
        });
        state.save();
        Ok(())
    }

    /// Grants a tell from `from` to `to` (project keys; none: the root controller) at `now`
    /// (unix ms), if fewer than the cap went from one to the other in the hour before
    /// (`to_name`: the receiver, for the refusal). Saved (a failure is logged).
    fn tell(
        &self,
        from: Option<&str>,
        to: Option<&str>,
        to_name: &str,
        now: u64,
    ) -> Result<(), String> {
        let mut state = lock(&self.state);
        state.live()?;
        // Only those of the last hour count (and none from a clock set back since).
        let since = now.saturating_sub(HOUR_MS);
        state.counts.tells.retain(|t| since < t.at && t.at <= now);
        let n = (state.counts.tells.iter())
            .filter(|t| t.from.as_deref() == from && t.to.as_deref() == to)
            .count();
        if n >= TELLS_PER_HOUR {
            return Err(format!(
                "{n} messages to {to_name} in the last hour (the cap is {TELLS_PER_HOUR}); post \
                 a needs you instead"
            ));
        }
        state.counts.tells.push(Tell {
            from: from.map(str::to_owned),
            to: to.map(str::to_owned),
            at: now,
        });
        state.save();
        Ok(())
    }

    /// From now on nothing is granted or saved: the next background part counts.
    pub fn stop(&self) {
        lock(&self.state).stopped = true;
    }
}

impl State {
    /// Why nothing may be granted any more, if so.
    fn live(&self) -> Result<(), String> {
        if self.stopped {
            return Err("Vilicus is stopping here; try again in a moment".into());
        }
        Ok(())
    }

    /// Writes the counts to the file, if there is one; a failure is logged.
    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let saved = serde_json::to_string(&self.counts)
            .map_err(io::Error::other)
            .and_then(|text| {
                if let Some(dir) = file.parent() {
                    fs::create_dir_all(dir)?;
                }
                write_atomic(file, &text)
            });
        if let Err(e) = saved {
            log::line(format!(
                "can't save the allowances file {}: {e}",
                file.display()
            ));
        }
    }
}

/// The counts in `path`; none if the file doesn't exist. The error never quotes the file.
fn read(path: &Path) -> Result<Counts, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Counts::default()),
        Err(e) => return Err(e.kind().to_string()),
    };
    serde_json::from_str(&text).map_err(|e| format!("not valid at line {}", e.line()))
}

/// Grants `what` within the caps (see the module's comment), at the hub's time: counted, or
/// refused with which cap and to post a needs you instead. Project and task names are checked
/// (1–40 characters) and compared by key; a refusal names the project as it is defined here.
/// Blocking: saves `allowances.json`.
pub(crate) fn allow(hub: &Hub, what: Allowance) -> Result<(), String> {
    let clock = hub.clock();
    let now = clock.now_ms();
    let store = hub.allowances();
    let granted = match &what {
        Allowance::Start { project, task } => {
            let project = check_name("Project", project)?;
            let task = check_name("Task", task)?;
            let today = clock.local(now).day();
            let name = name_here(hub, &project);
            store.start(&key(&project), &key(&task), &name, &today)
        }
        Allowance::Tell { from, to } => {
            let from = from
                .as_deref()
                .map(|p| check_name("Project", p))
                .transpose()?;
            let to = to
                .as_deref()
                .map(|p| check_name("Project", p))
                .transpose()?;
            let to_name = match &to {
                Some(p) => format!("the {} controller", name_here(hub, p)),
                None => "the root controller".to_owned(),
            };
            let (from, to) = (from.as_deref().map(key), to.as_deref().map(key));
            store.tell(from.as_deref(), to.as_deref(), &to_name, now)
        }
    };
    if let Err(why) = &granted {
        log::line(format!("refused {what:?}: {why}"));
    }
    granted
}

/// Project `name` as it is defined here, else as given.
fn name_here(hub: &Hub, name: &str) -> String {
    let projects = hub.projects().into_iter();
    (projects.map(|p| p.name))
        .find(|p| key(p) == key(name))
        .unwrap_or_else(|| name.to_owned())
}
