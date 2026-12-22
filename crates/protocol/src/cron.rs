//! Cron expressions for scheduled prompts: five fields (minute, hour, day of month, month, day
//! of week), matched against the helper's local time. Each field takes `*`, a number, a range
//! `a-b`, a step `*/n` or `a-b/n`, and comma-separated lists of those; months and days of the
//! week also take English three-letter names (`JAN`, `MON`), and day of week 7 is Sunday. As in
//! Vixie cron, when both day of month and day of week are restricted, a day matching either
//! matches. `@hourly`, `@daily` (`@midnight`), `@weekly`, `@monthly`, `@yearly` (`@annually`)
//! and `@weekdays` (midnight Monday to Friday) are shorthands; 09:00 on weekdays is
//! `0 9 * * 1-5`.

/// A parsed cron expression: one bit per allowed value of each field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cron {
    minutes: u64,
    hours: u32,
    days: u32,
    months: u16,
    weekdays: u8,
    /// Day of month and day of week were both restricted (neither was `*`): either matches.
    either_day: bool,
}

const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const WEEKDAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
/// The most days each month can have (February in a leap year).
const MONTH_DAYS: [u8; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

impl Cron {
    /// Parses `text`; the error says which field is wrong and why.
    pub fn parse(text: &str) -> Result<Cron, String> {
        let text = text.trim();
        let expanded = match text.to_ascii_lowercase().as_str() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@weekdays" => "0 0 * * 1-5",
            _ if text.starts_with('@') => return Err(format!("Unknown cron shorthand {text}")),
            _ => text,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err(
                "A cron expression has five fields: minute hour day-of-month month day-of-week"
                    .into(),
            );
        };
        let weekdays = field(weekday, "day of week", 0, 7, &WEEKDAYS)?;
        // 7 is Sunday too.
        let weekdays = ((weekdays | (weekdays >> 7)) & 0x7f) as u8;
        let cron = Cron {
            minutes: field(minute, "minute", 0, 59, &[])?,
            hours: field(hour, "hour", 0, 23, &[])? as u32,
            days: field(day, "day of month", 1, 31, &[])? as u32,
            months: field(month, "month", 1, 12, &MONTHS)? as u16,
            weekdays,
            either_day: !starts_with_star(day) && !starts_with_star(weekday),
        };
        let some_day = (1..=12u8)
            .filter(|m| cron.months & (1 << m) != 0)
            .any(|m| (1..=MONTH_DAYS[usize::from(m) - 1]).any(|d| cron.days & (1 << d) != 0));
        if !some_day && !cron.either_day {
            return Err("That cron expression names no day that exists".into());
        }
        Ok(cron)
    }

    /// Whether the day (`month` 1–12, `day` 1–31, `weekday` 0 = Sunday) can hold a run.
    pub fn day_matches(&self, month: u8, day: u8, weekday: u8) -> bool {
        if self.months & (1 << month) == 0 {
            return false;
        }
        let by_date = self.days & (1 << day) != 0;
        let by_weekday = self.weekdays & (1 << weekday) != 0;
        if self.either_day {
            by_date || by_weekday
        } else {
            by_date && by_weekday
        }
    }

    pub fn hour_matches(&self, hour: u8) -> bool {
        self.hours & (1 << hour) != 0
    }

    /// Whether it names every hour of the day.
    pub fn every_hour(&self) -> bool {
        self.hours == (1 << 24) - 1
    }

    pub fn minute_matches(&self, minute: u8) -> bool {
        self.minutes & (1 << minute) != 0
    }
}

fn starts_with_star(field: &str) -> bool {
    field.starts_with('*')
}

/// The bits `min..=max` a field allows (bit n = value n).
fn field(text: &str, what: &str, min: u8, max: u8, names: &[&str]) -> Result<u64, String> {
    let mut bits = 0u64;
    for part in text.split(',') {
        let bad = || format!("The cron {what} field has an invalid part \"{part}\"");
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u8 = step.parse().map_err(|_| bad())?;
                if step == 0 {
                    return Err(format!("The cron {what} field has a step of 0"));
                }
                (range, step)
            }
            None => (part, 1),
        };
        let (from, to) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (
                value(a, names, min).ok_or_else(bad)?,
                value(b, names, min).ok_or_else(bad)?,
            )
        } else {
            let at = value(range, names, min).ok_or_else(bad)?;
            // `5/15` means from 5 to the end, every 15.
            (at, if part.contains('/') { max } else { at })
        };
        if from < min || to > max || from > to {
            return Err(format!(
                "The cron {what} field allows {min}-{max}, not \"{part}\""
            ));
        }
        for v in (from..=to).step_by(usize::from(step)) {
            bits |= 1 << v;
        }
    }
    Ok(bits)
}

fn value(text: &str, names: &[&str], first: u8) -> Option<u8> {
    if let Ok(n) = text.parse() {
        return Some(n);
    }
    let upper = text.to_ascii_uppercase();
    let at = names.iter().position(|n| *n == upper)?;
    u8::try_from(at).ok().map(|at| at + first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekdays_at_nine() {
        let c = Cron::parse("0 9 * * 1-5").unwrap();
        assert!(c.minute_matches(0) && !c.minute_matches(1));
        assert!(c.hour_matches(9) && !c.hour_matches(10));
        assert!(c.day_matches(12, 7, 1));
        assert!(c.day_matches(12, 11, 5));
        assert!(!c.day_matches(12, 12, 6));
        assert!(!c.day_matches(12, 13, 0));
        assert_eq!(c, Cron::parse("0 9 * * mon-FRI").unwrap());
    }

    #[test]
    fn steps_lists_and_sunday_as_seven() {
        let c = Cron::parse("*/15 8-18/2 * * 7").unwrap();
        for m in [0, 15, 30, 45] {
            assert!(c.minute_matches(m));
        }
        assert!(!c.minute_matches(10));
        assert!(c.hour_matches(8) && c.hour_matches(18) && !c.hour_matches(9));
        assert!(c.day_matches(1, 4, 0) && !c.day_matches(1, 5, 1));
        let c = Cron::parse("5/20 0,12 * * *").unwrap();
        assert!(c.minute_matches(5) && c.minute_matches(25) && c.minute_matches(45));
        assert!(!c.minute_matches(0));
    }

    #[test]
    fn day_of_month_or_week_when_both_are_restricted() {
        let c = Cron::parse("0 0 1 * MON").unwrap();
        assert!(c.day_matches(3, 1, 3));
        assert!(c.day_matches(3, 9, 1));
        assert!(!c.day_matches(3, 10, 2));
        let c = Cron::parse("0 0 */2 * *").unwrap();
        assert!(c.day_matches(3, 1, 3) && !c.day_matches(3, 2, 4));
    }

    #[test]
    fn shorthands() {
        assert_eq!(Cron::parse("@daily"), Cron::parse("0 0 * * *"));
        assert_eq!(Cron::parse(" @Hourly "), Cron::parse("0 * * * *"));
        assert_eq!(Cron::parse("@weekdays"), Cron::parse("0 0 * * 1-5"));
        assert!(Cron::parse("@reboot").is_err());
    }

    #[test]
    fn mistakes_are_refused() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "a * * * *",
            "0 0 30 2 *",
            "0 0 31 4,6 *",
        ] {
            assert!(Cron::parse(bad).is_err(), "{bad:?} should be refused");
        }
        assert!(Cron::parse("0 0 29 2 *").is_ok());
        assert!(Cron::parse("0 0 30 2 MON").is_ok());
    }
}
