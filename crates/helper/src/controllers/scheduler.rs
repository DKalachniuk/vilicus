use std::collections::{BTreeMap, HashSet};

use vilicus_protocol::{
    AgentProvider, Allowance, ClaudeRole, ClaudeSpawn, ControllerInfo, ControllerSettings,
    MessageFrom, PromptSchedule, ScheduleAction, ScheduleStatus, ScheduleTarget, Uuid, cron::Cron,
};

use super::{Controllers, Setting};
use crate::{
    clock::{Clock, LocalTime},
    hub::{Hub, SpawnRequest},
    link::lock,
    log,
    projects::{check_task_name, key},
};

/// Checks `settings` before they are saved.
pub(super) fn validate(settings: &mut ControllerSettings) -> Result<(), String> {
    validate_stored(settings)?;
    for schedule in settings.schedules.iter_mut().flatten() {
        if let ScheduleTarget::NewSession { task, .. } = &mut schedule.target {
            *task = check_task_name(task)?;
        }
    }
    Ok(())
}

/// [`validate`] for settings read from the file, but for the task names: one stored by an
/// earlier build may be refused by now, and that never costs the whole file.
pub(super) fn validate_stored(settings: &mut ControllerSettings) -> Result<(), String> {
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
/// match, but goes minute by minute where the local clock is changed. A schedule of every hour
/// follows real time through such a change. Any other goes by the local time: what falls in
/// the gap of a clock put forward is due once, in the first minute after it, and what a clock
/// put back repeats is due the first time only.
fn next_cron(cron: &Cron, now: u64, clock: &dyn Clock) -> Option<u64> {
    let mut at = now / MINUTE * MINUTE;
    let end = now.saturating_add(10 * 366 * 24 * 60 * MINUTE);
    let day = |t: &LocalTime| cron.day_matches(t.month, t.day, t.weekday);
    let named =
        |t: &LocalTime| day(t) && cron.hour_matches(t.hour) && cron.minute_matches(t.minute);
    let by_local_time = !cron.every_hour();
    let mut local = clock.local(at);
    while at <= end {
        let mut step = if !day(&local) {
            24 * 60 - (i64::from(local.hour) * 60 + i64::from(local.minute))
        } else if !cron.hour_matches(local.hour) {
            60 - i64::from(local.minute)
        } else {
            1
        };
        let before = local.minutes();
        local = clock.local(at + step as u64 * MINUTE);
        if step > 1 && local.minutes() != before + step {
            // The clock is changed on the way.
            step = 1;
            local = clock.local(at + MINUTE);
        }
        at += step as u64 * MINUTE;
        let mut skipped = before + step..local.minutes();
        if by_local_time && skipped.any(|m| named(&LocalTime::at_minute(m))) {
            return Some(at);
        }
        if named(&local) && !(by_local_time && repeated(at, &local, clock)) {
            return Some(at);
        }
    }
    None
}

/// Whether the local clock showed `local`, its time at `at`, once before: it was put back
/// less than a day ago, by more than has passed since.
fn repeated(at: u64, local: &LocalTime, clock: &dyn Clock) -> bool {
    let earlier = at.saturating_sub(24 * 60 * MINUTE);
    let passed = ((at - earlier) / MINUTE) as i64;
    let put_back = clock.local(earlier).minutes() + passed - local.minutes();
    put_back > 0
        && at
            .checked_sub(put_back as u64 * MINUTE)
            .is_some_and(|first| clock.local(first) == *local)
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

    /// `before` minutes off UTC until `at` (unix ms), `after` from then on.
    struct Shift {
        at: u64,
        before: i64,
        after: i64,
    }

    impl Clock for Shift {
        fn now_ms(&self) -> u64 {
            self.at
        }

        fn local(&self, ms: u64) -> LocalTime {
            let offset = if ms < self.at {
                self.before
            } else {
                self.after
            };
            TestClock::new(0).local(ms.checked_add_signed(offset * MINUTE as i64).unwrap())
        }
    }

    /// When `cron` runs from `hours` before the change of `clock` to `hours` after it: how many
    /// minutes after the change, and the local time (`DD HH:MM`).
    fn runs(cron: &str, clock: &Shift, hours: u64) -> Vec<String> {
        let cron = Cron::parse(cron).unwrap();
        let mut at = clock.at - hours * HOUR - 1;
        let mut out = Vec::new();
        while let Some(next) = next_cron(&cron, at, clock)
            && next <= clock.at + hours * HOUR
        {
            assert!(next > at);
            let minutes = (next as i64 - clock.at as i64) / MINUTE as i64;
            out.push(format!("{minutes} {}", &clock.local(next).stamp()[8..]));
            at = next;
        }
        out
    }

    /// Amsterdam, 2027-03-28: 02:00 becomes 03:00.
    const SPRING: Shift = Shift {
        at: 1_806_195_600_000,
        before: 60,
        after: 120,
    };
    /// Amsterdam, 2027-10-31: 03:00 becomes 02:00.
    const AUTUMN: Shift = Shift {
        at: 1_824_944_400_000,
        before: 120,
        after: 60,
    };

    #[test]
    fn a_fixed_hour_skipped_in_spring_runs_once_right_after_the_gap() {
        assert_eq!(SPRING.local(SPRING.at).stamp(), "2027-03-28 03:00");
        assert_eq!(runs("30 2 * * *", &SPRING, 23), ["0 28 03:00"]);
        assert_eq!(runs("*/15 2 * * *", &SPRING, 12), ["0 28 03:00"]);
        // Both sides of the gap as always, and what is due at its end anyway only once.
        assert_eq!(
            runs("30 1,2,3 * * *", &SPRING, 3),
            ["-30 28 01:30", "0 28 03:00", "30 28 03:30"]
        );
        assert_eq!(runs("0 2,3 * * *", &SPRING, 3), ["0 28 03:00"]);
        // The skipped time's own day counts: a Sunday, the 28th of March.
        assert_eq!(runs("30 2 * * SUN", &SPRING, 12), ["0 28 03:00"]);
        assert_eq!(runs("30 2 28 3 *", &SPRING, 12), ["0 28 03:00"]);
        assert!(runs("30 2 * * MON", &SPRING, 12).is_empty());
    }

    #[test]
    fn a_fixed_hour_repeated_in_autumn_runs_the_first_time_only() {
        assert_eq!(AUTUMN.local(AUTUMN.at).stamp(), "2027-10-31 02:00");
        assert_eq!(runs("30 2 * * *", &AUTUMN, 12), ["-30 31 02:30"]);
        assert_eq!(
            runs("0,30 2,3 * * *", &AUTUMN, 3),
            ["-60 31 02:00", "-30 31 02:30", "60 31 03:00", "90 31 03:30"]
        );
        // The next day's is an hour later in real time.
        let cron = Cron::parse("30 2 * * *").unwrap();
        let first = AUTUMN.at - 30 * MINUTE;
        assert_eq!(next_cron(&cron, first, &AUTUMN), Some(first + 25 * HOUR));
    }

    #[test]
    fn schedules_of_every_hour_run_on_through_both_changes() {
        for change in [&SPRING, &AUTUMN] {
            let quarters = runs("*/15 * * * *", change, 3);
            assert_eq!(quarters.len(), 25, "{quarters:?}");
            for (i, run) in quarters.iter().enumerate() {
                let minutes: i64 = run.split(' ').next().unwrap().parse().unwrap();
                assert_eq!(minutes, i as i64 * 15 - 180);
            }
            for hourly in ["0 * * * *", "0 0-23 * * *"] {
                assert_eq!(runs(hourly, change, 3).len(), 7);
            }
        }
    }

    #[test]
    fn half_hour_and_midnight_changes_work_too() {
        // The 28th of March, 00:00 UTC.
        let day = SPRING.at - HOUR;
        // Lord Howe Island: 02:00 becomes 02:30 in spring, and 01:30 in autumn.
        let spring = Shift {
            at: day + 2 * HOUR - 630 * MINUTE,
            before: 630,
            after: 660,
        };
        let times = |cron: &str, clock: &Shift| -> Vec<String> {
            let runs = runs(cron, clock, 12);
            runs.iter().map(|r| r[r.len() - 5..].to_owned()).collect()
        };
        assert_eq!(times("15 2 * * *", &spring), ["02:30"]);
        assert_eq!(times("45 2 * * *", &spring), ["02:45"]);
        assert_eq!(times("15,45 2 * * *", &spring), ["02:30", "02:45"]);
        let autumn = Shift {
            at: day + 2 * HOUR - 660 * MINUTE,
            before: 660,
            after: 630,
        };
        assert_eq!(times("45 1 * * *", &autumn), ["01:45"]);
        assert_eq!(times("0 2 * * *", &autumn), ["02:00"]);
        assert_eq!(
            times("45 * * * *", &autumn)[10..14],
            ["00:45", "01:45", "01:45", "02:45"]
        );

        // Midnight becomes 01:00.
        let spring = Shift {
            at: day,
            before: 0,
            after: 60,
        };
        assert_eq!(runs("0 0 * * *", &spring, 12), ["0 28 01:00"]);
        assert_eq!(runs("@weekly", &spring, 12), ["0 28 01:00"]);
        assert!(runs("0 0 * * SAT", &spring, 12).is_empty());
        // Midnight becomes 23:00 of the day before.
        let autumn = Shift {
            at: day,
            before: 0,
            after: -60,
        };
        assert_eq!(runs("30 23 * * *", &autumn, 12), ["-30 27 23:30"]);
        assert_eq!(runs("0 0 * * *", &autumn, 12), ["60 28 00:00"]);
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
