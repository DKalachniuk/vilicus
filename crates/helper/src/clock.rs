//! The time as the background part's controllers see it ([`Clock`]): now, in unix
//! milliseconds, and the local calendar time of an instant. The summary schedule, the caps on
//! starts and tells, the controllers' revs and the feed's times all take it from the hub's
//! clock (`HubConfig.clock`): the system's ([`SystemClock`]), or in tests a [`TestClock`] they
//! set. (Claude records and the delivery keep the system time.)

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// Where the time comes from.
pub trait Clock: Send + Sync {
    /// Unix milliseconds now.
    fn now_ms(&self) -> u64;
    /// The local calendar time at `ms` (unix milliseconds), to the minute.
    fn local(&self, ms: u64) -> LocalTime;
}

/// A calendar time to the minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    /// 0 = Sunday, 1 = Monday, … 6 = Saturday.
    pub weekday: u8,
    pub hour: u8,
    pub minute: u8,
}

impl LocalTime {
    /// (year, month, day).
    pub fn date(&self) -> (u16, u8, u8) {
        (self.year, self.month, self.day)
    }

    /// `YYYY-MM-DD HH:MM`.
    pub fn stamp(&self) -> String {
        format!("{} {:02}:{:02}", self.day(), self.hour, self.minute)
    }

    /// The date as `YYYY-MM-DD`.
    pub fn day(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// Monday to Friday.
    pub fn is_weekday(&self) -> bool {
        (1..=5).contains(&self.weekday)
    }

    /// The calendar's minutes from 1970-01-01 00:00 to this time.
    pub(crate) fn minutes(&self) -> i64 {
        let days = days_from_civil(self.year.into(), self.month.into(), self.day.into());
        (days * 24 + i64::from(self.hour)) * 60 + i64::from(self.minute)
    }

    /// The time that many [`LocalTime::minutes`] in.
    pub(crate) fn at_minute(minutes: i64) -> LocalTime {
        utc(u64::try_from(minutes).unwrap_or(0) * 60_000)
    }
}

/// The system's clock, in the time zone Windows is set to.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        crate::claude::now_ms()
    }

    #[cfg(windows)]
    fn local(&self, ms: u64) -> LocalTime {
        use windows_sys::Win32::{
            Foundation::{FILETIME, SYSTEMTIME},
            System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
        };
        /// From 1601-01-01 (FILETIME's start) to 1970-01-01.
        const FILETIME_EPOCH_MS: u64 = 11_644_473_600_000;
        let ticks = ms.saturating_add(FILETIME_EPOCH_MS).saturating_mul(10_000);
        let file = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        // SAFETY: plain calls on valid pointers; both only write into the structs given.
        let local = unsafe {
            let mut utc: SYSTEMTIME = std::mem::zeroed();
            let mut local: SYSTEMTIME = std::mem::zeroed();
            let ok = FileTimeToSystemTime(&file, &mut utc) != 0
                && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0;
            ok.then_some(local)
        };
        // Out of the calendar Windows handles (it never is for a real time): UTC.
        let Some(t) = local else {
            return utc(ms);
        };
        let days = days_from_civil(t.wYear.into(), t.wMonth.into(), t.wDay.into());
        LocalTime {
            year: t.wYear,
            month: t.wMonth as u8,
            day: t.wDay as u8,
            weekday: weekday(days),
            hour: t.wHour as u8,
            minute: t.wMinute as u8,
        }
    }

    #[cfg(unix)]
    fn local(&self, ms: u64) -> LocalTime {
        let Some(t) = local_tm(ms) else {
            return utc(ms);
        };
        LocalTime {
            year: (t.tm_year + 1900) as u16,
            month: (t.tm_mon + 1) as u8,
            day: t.tm_mday as u8,
            weekday: t.tm_wday as u8,
            hour: t.tm_hour as u8,
            minute: t.tm_min as u8,
        }
    }
}

/// A clock for tests: UTC, and now is what the test sets.
#[doc(hidden)]
pub struct TestClock {
    now: AtomicU64,
}

impl TestClock {
    /// Stopped at `ms` (unix milliseconds) until set or moved on.
    pub fn new(ms: u64) -> TestClock {
        TestClock {
            now: AtomicU64::new(ms),
        }
    }

    pub fn set(&self, ms: u64) {
        self.now.store(ms, Ordering::SeqCst);
    }

    pub fn advance(&self, by: Duration) {
        let by = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.now.fetch_add(by, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn local(&self, ms: u64) -> LocalTime {
        utc(ms)
    }
}

/// The UTC calendar time at `ms` (unix milliseconds).
fn utc(ms: u64) -> LocalTime {
    let secs = ms / 1000;
    let (days, rest) = ((secs / 86_400) as i64, secs % 86_400);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    LocalTime {
        year: u16::try_from(year).unwrap_or(u16::MAX),
        month: month as u8,
        day: day as u8,
        weekday: weekday(days),
        hour: (rest / 3_600) as u8,
        minute: (rest % 3_600 / 60) as u8,
    }
}

/// The weekday (0 = Sunday) of the day `days` after 1970-01-01, a Thursday.
fn weekday(days: i64) -> u8 {
    (days + 4).rem_euclid(7) as u8
}

/// Days from 1970-01-01 to the civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The unix milliseconds of a UTC time written as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub(crate) fn parse_utc(text: &str) -> Option<u64> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
    let (time, millis) = time.split_once('.').unwrap_or((time, "0"));
    let three = |text: &str, by: char| {
        let mut parts = text.split(by).map(|part| part.parse::<u16>().ok());
        let all = (parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(all)
    };
    let (year, month, day) = three(date, '-')?;
    let (hour, minute, second) = three(time, ':')?;
    let millis: u16 = millis.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || millis > 999 {
        return None;
    }
    let days = days_from_civil(year.into(), month.into(), day.into());
    let minutes = (days * 24 + i64::from(hour)) * 60 + i64::from(minute);
    u64::try_from((minutes * 60 + i64::from(second)) * 1000 + i64::from(millis)).ok()
}

#[cfg(unix)]
fn local_tm(ms: u64) -> Option<libc::tm> {
    let seconds = libc::time_t::try_from(ms / 1000).ok()?;
    let mut time = std::mem::MaybeUninit::uninit();
    // SAFETY: localtime_r initializes the provided buffer on success.
    unsafe {
        (!libc::localtime_r(&seconds, time.as_mut_ptr()).is_null()).then(|| time.assume_init())
    }
}

#[cfg(unix)]
pub fn local_offset_ms() -> i64 {
    local_tm(crate::claude::now_ms()).map_or(0, |time| time.tm_gmtoff * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Monday 2026-11-30 09:00:00 UTC.
    const MONDAY_9: u64 = 1_796_029_200_000;

    #[test]
    fn local_time_is_read_from_the_clock() {
        let clock = TestClock::new(MONDAY_9);
        let local = clock.local(clock.now_ms());
        assert_eq!(local.weekday, 1);
        assert_eq!((local.hour, local.minute), (9, 0));
        assert_eq!(local.date(), (2026, 11, 30));
        assert_eq!(local.stamp(), "2026-11-30 09:00");
        assert_eq!(local.day(), "2026-11-30");

        // Set, and moved on: Friday's 09:05 three days before; Saturday after the week.
        clock.set(MONDAY_9 - 3 * 86_400_000 + 5 * 60_000);
        let friday = clock.local(clock.now_ms());
        assert_eq!(
            (friday.weekday, friday.stamp()),
            (5, "2026-11-27 09:05".into())
        );
        clock.advance(Duration::from_secs(8 * 86_400 - 5 * 60));
        let saturday = clock.local(clock.now_ms());
        assert_eq!(
            (saturday.weekday, saturday.stamp()),
            (6, "2026-12-05 09:00".into())
        );
    }

    #[test]
    fn a_written_utc_time_is_read_back() {
        assert_eq!(parse_utc("2026-11-30T09:00:00.000Z"), Some(MONDAY_9));
        assert_eq!(
            parse_utc("2026-11-30T09:01:02.345Z"),
            Some(MONDAY_9 + 62_345)
        );
        assert_eq!(parse_utc("2026-11-30T09:00:00Z"), Some(MONDAY_9));
        for bad in [
            "",
            "Z",
            "2026-11-30",
            "2026-13-30T09:00:00Z",
            "2026-11-30T09:00Z",
            "2026-11-30T09:00:00+01:00",
        ] {
            assert_eq!(parse_utc(bad), None, "{bad}");
        }
    }

    #[test]
    fn utc_dates_and_weekdays() {
        let at = |ms| TestClock::new(0).local(ms);
        let epoch = at(0);
        assert_eq!(
            (epoch.stamp(), epoch.weekday),
            ("1970-01-01 00:00".into(), 4)
        );
        // A leap day, a minute before midnight, and the first minute of March.
        let leap = at(1_709_251_140_000);
        assert_eq!((leap.stamp(), leap.weekday), ("2024-02-29 23:59".into(), 4));
        assert_eq!(at(1_709_251_200_000).stamp(), "2024-03-01 00:00");
        // Seconds don't round up.
        assert_eq!(at(MONDAY_9 - 1).stamp(), "2026-11-30 08:59");
    }

    #[cfg(windows)]
    #[test]
    fn the_system_clock_is_utc_moved_by_the_time_zone() {
        let clock = SystemClock;
        let now = clock.now_ms();
        let utc = TestClock::new(0).local(now);
        let local = clock.local(now);
        let minutes = |t: &LocalTime| {
            let (y, m, d) = t.date();
            days_from_civil(i64::from(y), i64::from(m), i64::from(d)) * 1440
                + i64::from(t.hour) * 60
                + i64::from(t.minute)
        };
        // Time zones are whole quarters of an hour, at most 14 hours from UTC.
        let offset = minutes(&local) - minutes(&utc);
        assert_eq!(offset % 15, 0, "{local:?} vs {utc:?}");
        assert!(offset.abs() <= 14 * 60, "{local:?} vs {utc:?}");
        // The weekday follows the local date.
        let days = days_from_civil(
            i64::from(local.year),
            i64::from(local.month),
            i64::from(local.day),
        );
        assert_eq!(i64::from(local.weekday), (days + 4).rem_euclid(7));
    }
}
