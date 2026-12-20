//! The merged project -> task -> session tree, built from every connected machine (§6.1, §6.6).
//! Pure: no egui, no client locks while building; the sidebar draws a `Tree` it got from
//! `build(&machine_views(client))`.

use std::collections::BTreeMap;

use vilicus_build::{Build, BuildId};
use vilicus_client::{
    ClaudeInfo, ClaudeState, Client, ConnState, ControllerClaim, ControllerInfo, FailedUpdate,
    FeedEntry, JoinProgress, JoinRequestInfo, NearbyMachine, ProjectInfo, SessionInfo, UpdateNote,
    Uuid,
};

use crate::theme;

pub type Rgb = [u8; 3];

/// Task name for a project session that has no task.
pub const UNTITLED: &str = "Untitled";

/// Swatches for new projects; all read well on `theme::SIDEBAR_BG`.
pub const PALETTE: [Rgb; 8] = [
    [124, 108, 242], // violet
    [86, 156, 245],  // blue
    [64, 196, 190],  // teal
    [102, 202, 120], // green
    [226, 192, 84],  // yellow
    [240, 148, 82],  // orange
    [236, 108, 132], // rose
    [200, 126, 226], // orchid
];

/// What the tree needs of one machine, copied from its `MachineState` under a brief lock.
#[derive(Clone, Debug)]
pub struct MachineView {
    pub name: String,
    /// Connected (convenience: `conn` is `Connected`).
    pub online: bool,
    /// The helper knows projects (kept while offline).
    pub projects_feature: bool,
    pub folder_browser: bool,
    /// The helper runs Claude sessions (`controllers`; kept while offline).
    pub controllers_feature: bool,
    pub codex_sessions: bool,
    pub codex_controllers: bool,
    pub scheduler: bool,
    pub schedule_actions: bool,
    pub direct_project_schedules: bool,
    /// A schedule's own Skip permissions decides for the sessions it starts.
    pub schedule_permissions: bool,
    /// The helper runs schedules on cron expressions.
    pub cron_schedules: bool,
    pub automation_advice: bool,
    /// The helper records turn-offs for controllers of away members (`turn_off_controller`).
    pub remote_off: bool,
    /// The network's controller claims as the machine last said (kept while offline).
    pub claims: Vec<ControllerClaim>,
    /// The controllers set up on the machine (the root's first; kept while offline).
    pub controllers: Vec<ControllerInfo>,
    /// Whether the network's controllers are paused, as the machine last said.
    pub paused: bool,
    /// The machine's feed without what is older than 30 days (kept while offline).
    pub feed: Vec<FeedEntry>,
    pub projects: Vec<ProjectInfo>,
    pub sessions: Vec<SessionInfo>,
    pub conn: ConnState,
    pub last_error: Option<String>,
    /// The build the helper runs (kept while offline); `None` for a development build or a
    /// helper that doesn't say.
    pub build: Option<Build>,
    /// What to say about sending a build to this machine, and whether it is a warning.
    pub update_note: Option<(String, bool)>,
    /// This computer's own machine (its helper reports `COMPUTERNAME` as its hostname).
    pub local: bool,
    /// The path of the helper's exe on its machine.
    pub exe: Option<String>,
    /// The name of the background part that relays the connection (a member out of reach).
    pub via: Option<String>,
    /// What the machine network adds to the machine row.
    pub net: NetView,
}

/// What the machine network adds to a machine's row, copied from its `MachineState`.
#[derive(Clone, Debug, Default)]
pub struct NetView {
    /// The machine's id in its network (`None` for a helper without the network).
    pub id: Option<Uuid>,
    /// How many machines its network has, itself included (0: not told, or no network).
    pub members: usize,
    /// It is a member of this computer's network: its id is among the members machine 0
    /// lists (this computer itself included). Only members can be renamed.
    pub member: bool,
    /// The ids of the members of its own network as it last listed them (kept while offline):
    /// the machines a turn-off it records can reach, and whose claims it knows.
    pub member_ids: Vec<Uuid>,
    /// The machines the latest Find machines found.
    pub nearby: Option<Vec<NearbyMachine>>,
    /// How its own request to join another network stands.
    pub join: Option<JoinProgress>,
    /// The open requests to join its network.
    pub requests: Vec<JoinRequestInfo>,
}

#[derive(Clone, Debug)]
pub struct SessionRef {
    pub machine: usize,
    pub info: SessionInfo,
}

#[derive(Clone, Debug)]
pub struct TaskNode {
    pub name: String,
    pub sessions: Vec<SessionRef>,
}

#[derive(Clone, Debug)]
pub struct ProjectNode {
    /// Trimmed, lower-cased name: what projects are merged by.
    pub key: String,
    pub name: String,
    /// `None` for a grey group (no definition).
    pub color: Option<Rgb>,
    /// Connected machines with the projects feature that define it, in machine order.
    pub defined_on: Vec<(usize, ProjectInfo)>,
    pub tasks: Vec<TaskNode>,
}

#[derive(Clone, Debug, Default)]
pub struct Tree {
    pub projects: Vec<ProjectNode>,
    /// Labels no connected machine defines (renamed or removed elsewhere, or a machine away).
    pub unknown: Vec<ProjectNode>,
    pub other: Vec<SessionRef>,
}

/// Copies what the tree needs from each machine, one lock at a time.
///
/// `computer_name` is this computer's name (`COMPUTERNAME`): the machine whose helper reports
/// it as hostname, ignoring case, is the local one.
pub fn machine_views(client: &Client, computer_name: &str) -> Vec<MachineView> {
    let now_ms = crate::feed_view::now_ms();
    // Who is a member of this computer's network, as machine 0 lists them.
    let members: Vec<Uuid> = match client.machine_count() {
        0 => Vec::new(),
        _ => client
            .lock(0)
            .network
            .as_ref()
            .map_or_else(Vec::new, |n| n.members.iter().map(|m| m.id).collect()),
    };
    (0..client.machine_count())
        .map(|m| {
            let s = client.lock(m);
            MachineView {
                name: s.config.name.clone(),
                online: matches!(s.conn, ConnState::Connected { .. }),
                folder_browser: s.supports(vilicus_protocol::FEATURE_FOLDER_BROWSER),
                projects_feature: s
                    .features
                    .iter()
                    .any(|f| f == vilicus_client::FEATURE_PROJECTS),
                controllers_feature: s
                    .features
                    .iter()
                    .any(|f| f == vilicus_client::FEATURE_CONTROLLERS),
                controllers: s.controllers.clone(),
                codex_sessions: s.supports(vilicus_client::FEATURE_CODEX_SESSIONS),
                codex_controllers: s.supports(vilicus_client::FEATURE_CODEX_CONTROLLERS),
                scheduler: s.supports(vilicus_client::FEATURE_CONTROLLER_SCHEDULER),
                schedule_actions: s.supports(vilicus_client::FEATURE_SCHEDULE_ACTIONS),
                direct_project_schedules: s
                    .supports(vilicus_client::FEATURE_DIRECT_PROJECT_SCHEDULES),
                schedule_permissions: s.supports(vilicus_client::FEATURE_SCHEDULE_PERMISSIONS),
                cron_schedules: s.supports(vilicus_client::FEATURE_CRON_SCHEDULES),
                automation_advice: s.supports(vilicus_client::FEATURE_AUTOMATION_ADVICE),
                remote_off: s.supports(vilicus_client::FEATURE_REMOTE_CONTROLLER_OFF),
                claims: s.claims.clone(),
                paused: s.paused,
                feed: s
                    .feed
                    .iter()
                    .filter(|e| e.at.saturating_add(crate::feed_view::KEEP_MS) >= now_ms)
                    .cloned()
                    .collect(),
                projects: s.projects.clone(),
                sessions: s.sessions.clone(),
                conn: s.conn.clone(),
                last_error: s.last_error.clone(),
                build: s
                    .helper
                    .build
                    .as_deref()
                    .and_then(BuildId::parse)
                    .map(|id| Build {
                        id,
                        published: s.helper.published,
                    }),
                update_note: update_note(&s.update, s.helper.failed.as_ref()),
                local: matches!(&s.conn, ConnState::Connected { hostname, .. }
                    if !computer_name.is_empty() && hostname.eq_ignore_ascii_case(computer_name)),
                exe: s.helper.exe.clone(),
                via: s.via.clone(),
                net: NetView {
                    id: s.machine_id,
                    members: s.network.as_ref().map_or(0, |n| n.members.len()),
                    member: s.machine_id.is_some_and(|id| members.contains(&id)),
                    member_ids: (s.network.iter())
                        .flat_map(|n| n.members.iter().map(|m| m.id))
                        .collect(),
                    nearby: s.nearby.clone(),
                    join: s.join.clone(),
                    requests: s.join_requests.clone(),
                },
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DotShape {
    Filled,
    Ring,
    Mark(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dot {
    pub shape: DotShape,
    pub color: Rgb,
    pub label: &'static str,
}

pub fn session_dot(info: &SessionInfo) -> Dot {
    use ClaudeState::*;
    use DotShape::{Filled, Mark, Ring};
    let agent = info.managed();
    let (shape, color, label) = match agent.map(|a| a.state) {
        _ if matches!(info.status, vilicus_client::SessionStatus::Exited { .. }) => {
            (Ring, theme::EXITED, "Exited")
        }
        None | Some(Ended | Unknown) => match info.busy {
            Some(true) => (Filled, theme::ACCENT, "Working"),
            Some(false) => (Filled, theme::RUNNING, "Done"),
            None => (Filled, theme::TEXT_DIM, "State not known"),
        },
        _ if agent.is_some_and(|a| a.stuck) => (Mark("⚠"), theme::WARNING, "Stuck"),
        Some(Waiting) => (Mark("⚠"), theme::WARNING, "Waiting for you"),
        Some(Starting) => (Filled, theme::TEXT_DIM, "Starting"),
        Some(Idle) => (Filled, theme::RUNNING, "Done"),
        Some(Working) => (Filled, theme::ACCENT, "Working"),
    };
    Dot {
        shape,
        color,
        label,
    }
}

/// Lifecycle mark used by the controller rows.
pub fn state_mark(info: &ClaudeInfo) -> (&'static str, Rgb) {
    if info.stuck {
        return ("⚠", theme::WARNING);
    }
    match info.state {
        ClaudeState::Starting => ("○", theme::TEXT_DIM),
        ClaudeState::Idle => ("·", theme::TEXT_DIM),
        ClaudeState::Working => ("◐", theme::ACCENT),
        ClaudeState::Waiting => ("⚠", theme::WARNING),
        ClaudeState::Ended => ("–", theme::TEXT_DIM),
        // A state of a later build: no mark.
        ClaudeState::Unknown => ("", theme::TEXT_DIM),
    }
}

/// A build id as people read it; text that isn't a build id stays as it is.
fn short(build: &str) -> String {
    BuildId::parse(build).map_or_else(|| build.to_owned(), |id| id.short())
}

/// The line under a machine about sending a build to it, and whether it is a warning. A
/// transfer in progress or a refusal wins over the helper's failed-update record.
pub fn update_note(note: &UpdateNote, failed: Option<&FailedUpdate>) -> Option<(String, bool)> {
    match note {
        UpdateNote::Sending { build, sent, size } => {
            let pct = if *size == 0 {
                0
            } else {
                sent.saturating_mul(100) / size
            };
            Some((format!("sending build {} ({pct} %)", short(build)), false))
        }
        UpdateNote::Installing { build } => {
            Some((format!("installing build {}", short(build)), false))
        }
        UpdateNote::Refused { build, reason } => Some((
            format!("update to {} refused: {reason}", short(build)),
            true,
        )),
        UpdateNote::Broken { build, reason } => {
            Some((format!("update to {} failed: {reason}", short(build)), true))
        }
        UpdateNote::None => failed.map(|f| {
            (
                format!("update to {} failed: {}", short(&f.build), f.reason),
                true,
            )
        }),
    }
}

/// What projects are merged by: the name trimmed and lower-cased.
pub fn key_of(name: &str) -> String {
    name.trim().to_lowercase()
}

/// Merges every machine's projects and sessions into one tree.
///
/// Definitions come only from machines that are connected and have the projects feature; the
/// name and colour come from the first such machine. A session labelled with a project nobody
/// defines (a rename made while its machine was away, a project removed elsewhere) goes to a
/// grey group in `unknown`, so no session is ever dropped. Sessions without a project, and all
/// sessions of machines without the feature, go to `other`.
pub fn build(machines: &[MachineView]) -> Tree {
    let mut defined: BTreeMap<String, ProjectNode> = BTreeMap::new();
    for (m, v) in machines.iter().enumerate() {
        if !(v.online && v.projects_feature) {
            continue;
        }
        for p in &v.projects {
            let key = key_of(&p.name);
            let node = defined.entry(key.clone()).or_insert_with(|| ProjectNode {
                key,
                name: p.name.trim().to_string(),
                color: parse_color(&p.color),
                defined_on: Vec::new(),
                tasks: Vec::new(),
            });
            node.defined_on.push((m, p.clone()));
        }
    }

    let mut unknown: BTreeMap<String, ProjectNode> = BTreeMap::new();
    let mut other = Vec::new();
    for (m, v) in machines.iter().enumerate() {
        for info in &v.sessions {
            let label = info.project.as_deref().map(str::trim).unwrap_or("");
            let r = SessionRef {
                machine: m,
                info: info.clone(),
            };
            if !v.projects_feature || label.is_empty() {
                other.push(r);
                continue;
            }
            let key = key_of(label);
            let node = match defined.get_mut(&key) {
                Some(n) => n,
                None => unknown.entry(key.clone()).or_insert_with(|| ProjectNode {
                    key,
                    name: label.to_string(),
                    color: None,
                    defined_on: Vec::new(),
                    tasks: Vec::new(),
                }),
            };
            let task = info
                .task
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or(UNTITLED);
            match node.tasks.iter_mut().find(|t| t.name == task) {
                Some(t) => t.sessions.push(r),
                None => node.tasks.push(TaskNode {
                    name: task.to_string(),
                    sessions: vec![r],
                }),
            }
        }
    }

    let finish = |mut n: ProjectNode| {
        for t in &mut n.tasks {
            t.sessions.sort_by_key(|s| (s.info.started_at, s.info.id));
        }
        n.tasks.sort_by_key(|t| {
            (
                t.sessions.first().map_or(u64::MAX, |s| s.info.started_at),
                t.name.clone(),
            )
        });
        n
    };
    other.sort_by_key(|s| (s.info.started_at, s.info.id));
    // BTreeMap iterates by key, which is the sort order for both lists.
    Tree {
        projects: defined.into_values().map(finish).collect(),
        unknown: unknown.into_values().map(finish).collect(),
        other,
    }
}

/// `#RRGGBB` (either case) to its bytes.
pub fn parse_color(s: &str) -> Option<Rgb> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 || !h.is_ascii() {
        return None;
    }
    let b = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some([b(0)?, b(2)?, b(4)?])
}

/// The other tasks of a project (by key), sorted: where a session can move to.
pub fn move_targets(tree: &Tree, project_key: &str, current_task: &str) -> Vec<String> {
    let mut v: Vec<String> = tree
        .projects
        .iter()
        .chain(&tree.unknown)
        .find(|p| p.key == project_key)
        .map(|p| {
            p.tasks
                .iter()
                .map(|t| t.name.clone())
                .filter(|n| n != current_task)
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use vilicus_client::{SessionStatus, Uuid};

    fn claude(state: vilicus_client::ClaudeState, stuck: bool) -> vilicus_client::ClaudeInfo {
        vilicus_client::ClaudeInfo {
            parent: None,
            role: vilicus_client::ClaudeRole::Worker,
            state,
            stuck,
            changed_at: 0,
            turns: 0,
            last_reply: None,
            carry_ons: 0,
            delivery: None,
            queued: vec![],
            waiting: None,
        }
    }

    #[test]
    fn session_dots() {
        use crate::theme::{ACCENT, EXITED, RUNNING, TEXT_DIM, WARNING};
        use vilicus_client::ClaudeState as S;
        let dot = |busy: Option<bool>, claude: Option<ClaudeInfo>, exited: bool| {
            let mut info = sess(Some("Acme"), Some("Login bug"), 1);
            info.busy = busy;
            info.claude = claude;
            if exited {
                info.status = SessionStatus::Exited { code: 0 };
            }
            session_dot(&info)
        };
        let d = |shape, color, label| Dot {
            shape,
            color,
            label,
        };
        use DotShape::{Filled, Mark, Ring};
        assert_eq!(dot(Some(true), None, true), d(Ring, EXITED, "Exited"));
        assert_eq!(
            dot(None, Some(claude(S::Idle, false)), false),
            d(Filled, RUNNING, "Done")
        );
        assert_eq!(
            dot(Some(false), Some(claude(S::Working, false)), false),
            d(Filled, ACCENT, "Working")
        );
        assert_eq!(
            dot(None, Some(claude(S::Waiting, false)), false),
            d(Mark("⚠"), WARNING, "Waiting for you")
        );
        assert_eq!(
            dot(None, Some(claude(S::Idle, true)), false),
            d(Mark("⚠"), WARNING, "Stuck")
        );
        assert_eq!(
            dot(None, Some(claude(S::Starting, false)), false),
            d(Filled, TEXT_DIM, "Starting")
        );
        // Claude ended, or a later build's state: the shell decides.
        assert_eq!(
            dot(Some(false), Some(claude(S::Ended, false)), false),
            d(Filled, RUNNING, "Done")
        );
        assert_eq!(
            dot(Some(true), Some(claude(S::Unknown, false)), false),
            d(Filled, ACCENT, "Working")
        );
        assert_eq!(dot(Some(true), None, false), d(Filled, ACCENT, "Working"));
        assert_eq!(dot(Some(false), None, false), d(Filled, RUNNING, "Done"));
        assert_eq!(
            dot(None, None, false),
            d(Filled, TEXT_DIM, "State not known")
        );
    }

    #[test]
    fn codex_hooks_take_precedence_over_the_shell() {
        let mut info = sess(None, None, 1);
        info.busy = Some(true);
        info.codex = Some(claude(ClaudeState::Waiting, false));
        assert_eq!(session_dot(&info).label, "Waiting for you");
    }

    #[test]
    fn state_marks() {
        use crate::theme::{ACCENT, TEXT_DIM, WARNING};
        use vilicus_client::ClaudeState as S;
        let mark = |state, stuck| state_mark(&claude(state, stuck));
        assert_eq!(mark(S::Starting, false), ("○", TEXT_DIM));
        assert_eq!(mark(S::Idle, false), ("·", TEXT_DIM));
        assert_eq!(mark(S::Working, false), ("◐", ACCENT));
        assert_eq!(mark(S::Waiting, false), ("⚠", WARNING));
        assert_eq!(mark(S::Ended, false), ("–", TEXT_DIM));
        assert_eq!(
            mark(S::Unknown, false),
            ("", TEXT_DIM),
            "a later build's state"
        );
        // Stuck at start, and stuck in whatever state.
        assert_eq!(mark(S::Starting, true), ("⚠", WARNING));
        assert_eq!(mark(S::Idle, true), ("⚠", WARNING));
    }

    #[test]
    fn update_note_texts() {
        use vilicus_client::UpdateNote as N;
        let b = "20261125T120000Z-abc1234".to_string();
        let short = "2026-11-25 12:00 abc1234";
        let note = |n: &N| update_note(n, None);
        assert_eq!(note(&N::None), None);
        assert_eq!(
            note(&N::Sending {
                build: b.clone(),
                sent: 50,
                size: 200
            }),
            Some((format!("sending build {short} (25 %)"), false))
        );
        assert_eq!(
            note(&N::Installing { build: b.clone() }),
            Some((format!("installing build {short}"), false))
        );
        assert_eq!(
            note(&N::Refused {
                build: b.clone(),
                reason: "folder not writable".into()
            }),
            Some((
                format!("update to {short} refused: folder not writable"),
                true
            ))
        );
        assert_eq!(
            note(&N::Broken {
                build: b.clone(),
                reason: "cut off".into()
            }),
            Some((format!("update to {short} failed: cut off"), true))
        );
        let failed = FailedUpdate {
            build: b,
            reason: "didn't come up within 30 s".into(),
        };
        assert_eq!(
            update_note(&N::None, Some(&failed)),
            Some((
                format!("update to {short} failed: didn't come up within 30 s"),
                true
            ))
        );
        assert_eq!(
            update_note(
                &N::Installing {
                    build: failed.build.clone()
                },
                Some(&failed)
            )
            .map(|n| n.1),
            Some(false),
            "a transfer in progress wins over the old failure"
        );
    }

    fn pinfo(name: &str, color: &str) -> ProjectInfo {
        ProjectInfo {
            description: String::new(),
            name: name.into(),
            color: color.into(),
            folder: "C:\\x".into(),
            direnv: false,
        }
    }

    fn sess(project: Option<&str>, task: Option<&str>, started_at: u64) -> SessionInfo {
        SessionInfo {
            busy: None,
            id: Uuid::from_u128(started_at as u128 + 1),
            command: "claude".into(),
            cwd: String::new(),
            title: String::new(),
            started_at,
            status: SessionStatus::Running,
            cols: 80,
            rows: 24,
            project: project.map(Into::into),
            task: task.map(Into::into),
            codex: None,
            claude: None,
        }
    }

    fn machine(
        name: &str,
        online: bool,
        feature: bool,
        projects: Vec<ProjectInfo>,
        sessions: Vec<SessionInfo>,
    ) -> MachineView {
        MachineView {
            name: name.into(),
            online,
            folder_browser: feature,
            projects_feature: feature,
            controllers_feature: false,
            codex_sessions: false,
            scheduler: true,
            schedule_actions: true,
            direct_project_schedules: true,
            schedule_permissions: true,
            cron_schedules: true,
            automation_advice: true,
            remote_off: true,
            claims: Vec::new(),
            codex_controllers: false,
            controllers: Vec::new(),
            paused: false,
            feed: Vec::new(),
            projects,
            sessions,
            conn: if online {
                ConnState::Connected {
                    hostname: name.into(),
                    desktop: vilicus_client::DesktopState::Unknown,
                }
            } else {
                ConnState::Offline {
                    reason: "down".into(),
                }
            },
            last_error: None,
            build: None,
            update_note: None,
            local: false,
            exe: None,
            via: None,
            net: Default::default(),
        }
    }

    fn count(t: &Tree) -> usize {
        let n = |ps: &[ProjectNode]| -> usize {
            ps.iter()
                .flat_map(|p| &p.tasks)
                .map(|t| t.sessions.len())
                .sum()
        };
        n(&t.projects) + n(&t.unknown) + t.other.len()
    }

    #[test]
    fn projects_merge_by_name_and_the_first_machine_wins_the_colour() {
        let t = build(&[
            machine("a", true, true, vec![pinfo("Acme", "#FF0000")], vec![]),
            machine("b", true, true, vec![pinfo(" acme ", "#00FF00")], vec![]),
        ]);
        assert_eq!(t.projects.len(), 1);
        let p = &t.projects[0];
        assert_eq!(p.name, "Acme");
        assert_eq!(p.key, "acme");
        assert_eq!(p.color, Some([255, 0, 0]));
        let on: Vec<usize> = p.defined_on.iter().map(|(m, _)| *m).collect();
        assert_eq!(on, [0, 1]);
    }

    #[test]
    fn one_task_spans_machines() {
        let t = build(&[
            machine(
                "a",
                true,
                true,
                vec![pinfo("Acme", "#FF0000")],
                vec![sess(Some("Acme"), Some("Login bug"), 20)],
            ),
            machine(
                "b",
                true,
                true,
                vec![pinfo("Acme", "#FF0000")],
                vec![sess(Some("Acme"), Some("Login bug"), 10)],
            ),
        ]);
        let tasks = &t.projects[0].tasks;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name, "Login bug");
        let order: Vec<(usize, u64)> = tasks[0]
            .sessions
            .iter()
            .map(|s| (s.machine, s.info.started_at))
            .collect();
        assert_eq!(order, [(1, 10), (0, 20)]);
    }

    #[test]
    fn labels_without_a_definition_are_kept_in_a_grey_group() {
        let t = build(&[machine(
            "a",
            true,
            true,
            vec![pinfo("Acme", "#FF0000")],
            vec![
                sess(Some("old-client"), Some("t"), 1),
                sess(Some("Acme"), None, 2),
                sess(None, None, 3),
            ],
        )]);
        assert_eq!(t.unknown.len(), 1);
        assert_eq!(t.unknown[0].name, "old-client");
        assert_eq!(t.unknown[0].color, None);
        assert!(t.unknown[0].defined_on.is_empty());
        assert_eq!(t.projects[0].tasks[0].name, "Untitled");
        assert_eq!(t.other.len(), 1);
        assert_eq!(count(&t), 3);
    }

    #[test]
    fn offline_definitions_dont_count() {
        let t = build(&[machine(
            "a",
            false,
            true,
            vec![pinfo("Acme", "#FF0000")],
            vec![sess(Some("Acme"), Some("t"), 1)],
        )]);
        assert!(t.projects.is_empty());
        assert_eq!(t.unknown.len(), 1);
        assert_eq!(t.unknown[0].key, "acme");
        assert_eq!(count(&t), 1);
    }

    #[test]
    fn a_rename_while_a_machine_is_offline_keeps_both() {
        // Machine 1 was offline during the rename; it comes back with the old definition
        // and sessions labelled with the old name: both projects show.
        let t = build(&[
            machine(
                "a",
                true,
                true,
                vec![pinfo("Acme Corp", "#FF0000")],
                vec![sess(Some("Acme Corp"), Some("x"), 1)],
            ),
            machine(
                "b",
                true,
                true,
                vec![pinfo("Acme", "#00FF00")],
                vec![sess(Some("Acme"), Some("y"), 2)],
            ),
        ]);
        assert_eq!(t.projects.len(), 2);
        assert_eq!(count(&t), 2);

        // While b is away its definition doesn't count: its sessions stay in a grey group.
        let t = build(&[
            machine(
                "a",
                true,
                true,
                vec![pinfo("Acme Corp", "#FF0000")],
                vec![sess(Some("Acme Corp"), Some("x"), 1)],
            ),
            machine(
                "b",
                false,
                true,
                vec![pinfo("Acme", "#00FF00")],
                vec![sess(Some("Acme"), Some("y"), 2)],
            ),
        ]);
        assert_eq!(t.projects.len(), 1);
        assert_eq!(t.unknown.len(), 1);
        assert_eq!(t.unknown[0].name, "Acme");
        assert_eq!(count(&t), 2);
    }

    #[test]
    fn old_helpers_sessions_are_other() {
        let t = build(&[machine(
            "a",
            true,
            false,
            vec![],
            vec![sess(Some("Acme"), Some("t"), 1), sess(None, None, 2)],
        )]);
        assert_eq!(t.other.len(), 2);
        assert!(t.projects.is_empty() && t.unknown.is_empty());
    }

    #[test]
    fn ordering() {
        let t = build(&[machine(
            "a",
            true,
            true,
            vec![pinfo("beta", "#FF0000"), pinfo("Alpha", "#FF0000")],
            vec![
                sess(Some("Alpha"), Some("late"), 30),
                sess(Some("Alpha"), Some("early"), 5),
                sess(Some("Alpha"), Some("late"), 10),
                sess(Some("zed"), None, 1),
                sess(Some("Cat"), None, 1),
            ],
        )]);
        let names: Vec<&str> = t.projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "beta"]);
        let tasks: Vec<&str> = t.projects[0]
            .tasks
            .iter()
            .map(|x| x.name.as_str())
            .collect();
        assert_eq!(tasks, ["early", "late"]);
        let starts: Vec<u64> = t.projects[0].tasks[1]
            .sessions
            .iter()
            .map(|s| s.info.started_at)
            .collect();
        assert_eq!(starts, [10, 30]);
        let unk: Vec<&str> = t.unknown.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(unk, ["Cat", "zed"]);
    }

    #[test]
    fn move_targets_offers_other_tasks_of_the_same_project_only() {
        let t = build(&[machine(
            "a",
            true,
            true,
            vec![pinfo("A", "#FF0000"), pinfo("B", "#FF0000")],
            vec![
                sess(Some("A"), Some("one"), 1),
                sess(Some("A"), Some("two"), 2),
                sess(Some("A"), Some("three"), 3),
                sess(Some("B"), Some("elsewhere"), 4),
            ],
        )]);
        assert_eq!(move_targets(&t, "a", "two"), ["one", "three"]);
        assert!(move_targets(&t, "nope", "x").is_empty());
    }

    #[test]
    fn palette_has_8_distinct_colours() {
        let mut p = PALETTE.to_vec();
        p.sort();
        p.dedup();
        assert_eq!(p.len(), 8);
    }

    #[test]
    fn parse_color_reads_hex() {
        assert_eq!(parse_color("#7C6CF2"), Some([124, 108, 242]));
        assert_eq!(parse_color("#7c6cf2"), Some([124, 108, 242]));
        assert_eq!(parse_color("bad"), None);
        assert_eq!(parse_color("#12345"), None);
        assert_eq!(parse_color("#12345G"), None);
    }
}
