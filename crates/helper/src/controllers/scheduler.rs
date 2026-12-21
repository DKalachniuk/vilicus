use std::collections::{BTreeMap, HashSet};

use vilicus_protocol::{
    AgentProvider, Allowance, ClaudeRole, ClaudeSpawn, ControllerInfo, ControllerSettings,
    MessageFrom, PromptSchedule, ScheduleAction, ScheduleStatus, ScheduleTarget, Uuid, cron::Cron,
};

use super::{Controllers, Setting};
use crate::{
    clock::Clock,
    hub::{Hub, SpawnRequest},
    link::lock,
    log,
    projects::{check_task_name, key},
};

pub(super) fn validate(settings: &mut ControllerSettings) -> Result<(), String> {
    let Some(schedules) = settings.schedules.as_mut() else {
        return Ok(());
    };
    if schedules.len() > 32 {
        return Err("A controller can have up to 32 scheduled prompts".into());
    }
    let mut ids = HashSet::new();
    for schedule in schedules {
        if schedule.id.is_nil() || !ids.insert(schedule.id) {
            return Err("Each scheduled prompt needs a unique ID".into());
        }
        if let Some(cron) = schedule.cron.take() {
            let cron = cron.trim();
            schedule.cron = (!cron.is_empty()).then(|| cron.to_owned());
        }
        schedule.validate(settings.project.is_none())?;
        if let ScheduleTarget::NewSession { task, .. } = &mut schedule.target {
            *task = check_task_name(task)?;
        }
    }
    Ok(())
}

pub(super) fn reconcile(
    settings: &ControllerSettings,
    old: Option<&Setting>,
    now: u64,
    clock: &dyn Clock,
) -> BTreeMap<Uuid, ScheduleStatus> {
    settings
        .schedules
        .iter()
        .flatten()
        .map(|schedule| {
            let kept = old
                .filter(|s| {
                    s.settings.on == settings.on
                        && s.settings
                            .schedules
                            .iter()
                            .flatten()
                            .any(|old| old == schedule)
                })
                .and_then(|s| s.schedule_status.get(&schedule.id))
                .cloned();
            (
                schedule.id,
                kept.unwrap_or_else(|| ScheduleStatus {
                    run_requested: false,
                    next_at: next_at(schedule, now, clock),
                    last_result: None,
                }),
            )
        })
        .collect()
}

impl Controllers {
    pub(crate) fn schedule_action(
        &self,
        project: Option<&str>,
        action: ScheduleAction,
        me: Uuid,
        now: u64,
    ) -> Result<(), String> {
        let mut state = lock(&self.state);
        if state.writable(me)? {
            self.bump();
        }
        if state.sharing.paused {
            return Err("Controllers are paused".into());
        }
        let at = state
            .find(project.map(key).as_deref())
            .ok_or("Controller is not configured on this machine")?;
        let mut settings = state.settings.clone();
        let row = &mut settings[at];
        let missing = "Schedule no longer exists on this controller";
        let editing = !matches!(action, ScheduleAction::Run { .. });
        let schedules = row.settings.schedules.get_or_insert_with(Vec::new);
        match action {
            ScheduleAction::Run { id } => {
                if !row.settings.on {
                    return Err("Turn on the controller to run a schedule".into());
                }
                let status = row.schedule_status.get_mut(&id).ok_or(missing)?;
                if status.run_requested {
                    return Ok(());
                }
                status.run_requested = true;
            }
            ScheduleAction::Create { schedule } => schedules.push(schedule),
            ScheduleAction::Update { id, patch } => {
                let schedule = schedules.iter_mut().find(|s| s.id == id).ok_or(missing)?;
                patch.apply(schedule);
            }
            ScheduleAction::Remove { id } => {
                let index = schedules.iter().position(|s| s.id == id).ok_or(missing)?;
                schedules.remove(index);
            }
        }
        if editing {
            validate(&mut row.settings)?;
            row.schedule_status =
                reconcile(&row.settings, Some(&state.settings[at]), now, &*self.clock);
        }
        state.save_as(&settings, &state.sharing)?;
        state.settings = settings;
        self.bump();
        Ok(())
    }

    /// Reserve this occurrence on disk before starting or queueing work. A helper restart
    /// between the two cannot launch a second session for the same occurrence.
    fn reserve(
        &self,
        controller: &ControllerInfo,
        schedule: &PromptSchedule,
        now: u64,
    ) -> Result<Option<u64>, String> {
        let mut state = lock(&self.state);
        let project = controller.settings.project.as_deref().map(key);
        if state.stopped
            || state.sharing.paused
            || state.sessions.get(&project) != controller.session.as_ref()
        {
            return Ok(None);
        }
        let Some(at) = state.find(project.as_deref()) else {
            return Ok(None);
        };
        let mut settings = state.settings.clone();
        let row = &mut settings[at];
        if !row.settings.on
            || row.rev != controller.rev
            || !row
                .settings
                .schedules
                .iter()
                .flatten()
                .any(|s| s == schedule)
        {
            return Ok(None);
        }
        let Some(status) = row.schedule_status.get_mut(&schedule.id) else {
            return Ok(None);
        };
        if schedule.enabled && now >= status.next_at {
            status.next_at = next_at(schedule, now, &*self.clock);
        } else if !status.run_requested {
            return Ok(None);
        }
        let next_at = status.next_at;
        status.run_requested = false;
        status.last_result = Some("Dispatch started".into());
        state.save_as(&settings, &state.sharing)?;
        state.settings = settings;
        self.bump();
        Ok(Some(next_at))
    }

    fn record_result(
        &self,
        controller: &ControllerInfo,
        schedule: &PromptSchedule,
        next_at: u64,
        result: String,
    ) {
        let mut state = lock(&self.state);
        let project = controller.settings.project.as_deref().map(key);
        let Some(at) = state.find(project.as_deref()) else {
            return;
        };
        let row = &mut state.settings[at];
        if !row
            .settings
            .schedules
            .iter()
            .flatten()
            .any(|s| s == schedule)
        {
            return;
        }
        if let Some(status) = row.schedule_status.get_mut(&schedule.id)
            && status.next_at == next_at
        {
            status.last_result = Some(result);
            state.save();
            self.bump();
        }
    }
}

pub(super) fn tick(hub: &Hub, controller: &ControllerInfo) {
    let project = controller.settings.project.as_deref();
    let now = hub.now();
    let mut due: Vec<_> = controller
        .settings
        .schedules
        .iter()
        .flatten()
        .filter_map(|s| {
            let status = controller.schedule_status.get(&s.id)?;
            (status.run_requested || (s.enabled && status.next_at <= now))
                .then_some((status.next_at, s))
        })
        .collect();
    due.sort_by_key(|(at, _)| *at);
    for (_, schedule) in due {
        let target = match schedule.target {
            ScheduleTarget::Controller if project.is_none() => {
                let Some(root) = controller.session else {
                    continue;
                };
                Some(root)
            }
            ScheduleTarget::Worker { session } => Some(session),
            ScheduleTarget::Controller | ScheduleTarget::NewSession { .. } => None,
        };
        if target.is_some_and(|id| hub.claude().is_some_and(|c| c.schedule_busy(id))) {
            continue;
        }
        let store = hub.controller_store();
        let next_at = match store.reserve(controller, schedule, now) {
            Ok(Some(next_at)) => next_at,
            Ok(None) => continue,
            Err(e) => {
                log::line(e);
                continue;
            }
        };
        let result = dispatch(hub, controller, schedule).unwrap_or_else(|why| {
            format!("Failed · {}", why.chars().take(300).collect::<String>())
        });
        store.record_result(controller, schedule, next_at, result);
    }
}

fn dispatch(
    hub: &Hub,
    controller: &ControllerInfo,
    schedule: &PromptSchedule,
) -> Result<String, String> {
    let Some(project) = controller.settings.project.as_deref() else {
        let root = controller
            .session
            .ok_or("The root controller is not running")?;
        hub.queue_scheduled(root, MessageFrom::Vilicus, schedule.prompt.clone())?;
        return Ok("Queued in controller".into());
    };
    let from = MessageFrom::Controller {
        project: project.to_owned(),
    };
    let (task, provider) = match &schedule.target {
        ScheduleTarget::Controller => (
            format!("Scheduled {}", &schedule.id.to_string()[..8]),
            controller.settings.provider,
        ),
        ScheduleTarget::Worker { session } => {
            hub.queue_scheduled(*session, from, schedule.prompt.clone())?;
            return Ok("Queued in worker".into());
        }
        ScheduleTarget::NewSession { task, provider } => (task.clone(), *provider),
    };
    let skip_permissions = schedule.skips_permissions(
        controller.settings.provider,
        controller.settings.codex_skip_permissions,
    );
    let info = start_worker(
        hub,
        Uuid::new_v4(),
        project,
        task,
        provider,
        schedule.prompt.clone(),
        skip_permissions,
    )?;
    Ok(format!("Started session {}", info.id))
}

pub(super) fn start_worker(
    hub: &Hub,
    credential: Uuid,
    project: &str,
    task: String,
    provider: AgentProvider,
    prompt: String,
    skip_permissions: bool,
) -> Result<vilicus_protocol::SessionInfo, String> {
    let from = MessageFrom::Controller {
        project: project.to_owned(),
    };
    hub.allow(Allowance::Start {
        project: project.to_owned(),
        task: task.clone(),
    })?;
    hub.spawn_with_credential(
        credential,
        SpawnRequest {
            project: Some(project.to_owned()),
            task: Some(task),
            provider,
            // An unattended worker can't answer the Codex startup update prompt.
            extras: match provider {
                AgentProvider::Codex => {
                    vec!["-c".into(), "check_for_update_on_startup=false".into()]
                }
                AgentProvider::Claude => Vec::new(),
            },
            role: ClaudeRole::Worker,
            cols: 120,
            rows: 30,
            claude: Some(ClaudeSpawn {
                prompt: Some(prompt),
                skip_permissions,
                from: Some(from),
                args: String::new(),
            }),
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())
}

/// When `schedule` is next due after `now` (unix ms): one interval on, or the next minute its
/// cron expression names in `clock`'s local time. An expression that names no time in the
/// next ten years (it can't happen for one that parsed) is never due.
pub(super) fn next_at(schedule: &PromptSchedule, now: u64, clock: &dyn Clock) -> u64 {
    match schedule.cron.as_deref().map(Cron::parse) {
        Some(Ok(cron)) => next_cron(&cron, now, clock).unwrap_or(u64::MAX),
        Some(Err(_)) => u64::MAX,
        None => schedule.next_after(now),
    }
}

const MINUTE: u64 = 60_000;

/// The first minute after `now` that `cron` names. Steps over whole days and hours that can't
/// match; a day's step stops an hour short of midnight so a daylight-saving change (a day of
/// 23 hours) never steps past the next day's first minutes.
fn next_cron(cron: &Cron, now: u64, clock: &dyn Clock) -> Option<u64> {
    let mut at = (now / MINUTE + 1) * MINUTE;
    let end = now.saturating_add(10 * 366 * 24 * 60 * MINUTE);
    while at <= end {
        let local = clock.local(at);
        let into_day = u64::from(local.hour) * 60 + u64::from(local.minute);
        if !cron.day_matches(local.month, local.day, local.weekday) {
            at += (24 * 60 - into_day).saturating_sub(60).max(1) * MINUTE;
        } else if !cron.hour_matches(local.hour) {
            at += (60 - u64::from(local.minute)) * MINUTE;
        } else if !cron.minute_matches(local.minute) {
            at += MINUTE;
        } else {
            return Some(at);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TestClock;

    /// 2026-12-07 00:00 UTC, a Monday.
    const MONDAY: u64 = 1_796_601_600_000;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;

    fn due(cron: &str, now: u64) -> u64 {
        next_cron(&Cron::parse(cron).unwrap(), now, &TestClock::new(0)).unwrap()
    }

    #[test]
    fn cron_times_come_from_the_clock_local_time() {
        let clock = TestClock::new(0);
        assert_eq!(clock.local(MONDAY).weekday, 1);
        assert_eq!(due("0 9 * * 1-5", MONDAY), MONDAY + 9 * HOUR);
        // Exactly at a due minute: the next one, not this one.
        assert_eq!(
            due("0 9 * * 1-5", MONDAY + 9 * HOUR),
            MONDAY + DAY + 9 * HOUR
        );
        // Friday after nine: the next Monday.
        assert_eq!(
            due("0 9 * * 1-5", MONDAY + 4 * DAY + 10 * HOUR),
            MONDAY + 7 * DAY + 9 * HOUR
        );
        assert_eq!(
            due("*/15 * * * *", MONDAY + 7 * MINUTE),
            MONDAY + 15 * MINUTE
        );
        assert_eq!(
            due("30 * * * *", MONDAY + 45 * MINUTE),
            MONDAY + HOUR + 30 * MINUTE
        );
        // 2027-01-01 00:00 UTC.
        assert_eq!(due("@yearly", MONDAY), MONDAY + 25 * DAY);
        // The next 29 February is in 2028.
        let leap = due("0 0 29 2 *", MONDAY);
        let local = clock.local(leap);
        assert_eq!((local.year, local.month, local.day), (2028, 2, 29));
    }

    #[test]
    fn interval_schedules_are_unchanged() {
        let schedule = PromptSchedule {
            id: Uuid::from_u128(1),
            enabled: true,
            minutes: 30,
            target: ScheduleTarget::Controller,
            prompt: "p".into(),
            skip_permissions: None,
            cron: None,
        };
        let clock = TestClock::new(0);
        assert_eq!(next_at(&schedule, MONDAY, &clock), MONDAY + 30 * MINUTE);
        let cron = PromptSchedule {
            cron: Some("0 9 * * *".into()),
            ..schedule
        };
        assert_eq!(next_at(&cron, MONDAY, &clock), MONDAY + 9 * HOUR);
    }
}
