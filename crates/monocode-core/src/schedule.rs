//! Shared schedule kinds, validation, labels and DST-aware occurrence math
//! used by both Mono habits and Automations.
use chrono::{Datelike, Local, TimeZone, Timelike};
use serde::{Deserialize, Serialize};

pub const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

pub const DEFAULT_TIME: &str = "09:00";
pub const DEFAULT_DAY_OF_WEEK: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleKind {
    Hourly,
    Daily,
    Weekdays,
    Weekly,
}

impl ScheduleKind {
    pub const ALL: [Self; 4] = [Self::Hourly, Self::Daily, Self::Weekdays, Self::Weekly];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Hourly => "hourly",
            Self::Daily => "daily",
            Self::Weekdays => "weekdays",
            Self::Weekly => "weekly",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Hourly => "Hourly",
            Self::Daily => "Daily",
            Self::Weekdays => "Weekdays",
            Self::Weekly => "Weekly",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.id() == id)
    }
}

pub fn default_time() -> String {
    DEFAULT_TIME.into()
}

pub fn default_day_of_week() -> u32 {
    DEFAULT_DAY_OF_WEEK
}

pub fn default_day_of_week_i64() -> i64 {
    DEFAULT_DAY_OF_WEEK as i64
}

/// Validates a 24-hour `HH:MM` string with two-digit hour and minute.
pub fn valid_time(value: &str) -> bool {
    parse_time(value).is_some()
}

pub fn parse_time(value: &str) -> Option<(u32, u32)> {
    let (h, m) = value.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let hour = h.parse::<u32>().ok().filter(|h| *h < 24)?;
    let minute = m.parse::<u32>().ok().filter(|m| *m < 60)?;
    Some((hour, minute))
}

pub fn validate(
    kind: &str,
    minute: i64,
    time: &str,
    day_of_week: i64,
) -> Result<ScheduleKind, String> {
    let kind = ScheduleKind::parse(kind).ok_or_else(|| {
        "Choose hourly, daily, weekdays or weekly, a valid 24-hour time, minute 0–59 and weekday 0–6"
            .to_string()
    })?;
    if !(0..=59).contains(&minute) || !(0..=6).contains(&day_of_week) || !valid_time(time) {
        return Err(
            "Choose hourly, daily, weekdays or weekly, a valid 24-hour time, minute 0–59 and weekday 0–6"
                .into(),
        );
    }
    Ok(kind)
}

pub fn label(kind: &str, minute: u32, time: &str, day_of_week: u32) -> String {
    match ScheduleKind::parse(kind) {
        Some(ScheduleKind::Hourly) => format!("Hourly at :{minute:02}"),
        Some(ScheduleKind::Weekdays) => format!("Weekdays at {time}"),
        Some(ScheduleKind::Weekly) => format!(
            "{} at {}",
            WEEKDAYS.get(day_of_week as usize).unwrap_or(&"Weekly"),
            time
        ),
        Some(ScheduleKind::Daily) | None => format!("Daily at {time}"),
    }
}

pub fn next_at(kind: &str, minute: i64, time: &str, day_of_week: i64, after: i64) -> i64 {
    next_at_in_tz(&Local, kind, minute, time, day_of_week, after)
}

/// Calendar arithmetic in `tz`, including daylight-saving changes:
/// - Fall-back (repeated wall-clock hour): picks `.earliest()` so a daily/weekly
///   schedule fires once on that day.
/// - Spring-forward (skipped wall-clock hour): walks up to 180 minutes forward
///   to the first valid local minute after the gap.
/// - Hourly: steps real minutes across up to 180 minutes to match the target
///   minute in `tz`.
pub fn next_at_in_tz<Tz: TimeZone>(
    tz: &Tz,
    kind: &str,
    minute: i64,
    time: &str,
    day_of_week: i64,
    after: i64,
) -> i64 {
    let Some(start) = tz.timestamp_millis_opt(after).single() else {
        return after.saturating_add(86_400_000);
    };
    let parsed_kind = ScheduleKind::parse(kind);
    if parsed_kind == Some(ScheduleKind::Hourly) {
        let target_minute = minute.clamp(0, 59) as u32;
        let mut candidate = (after.div_euclid(60_000) + 1) * 60_000;
        for _ in 0..180 {
            if tz
                .timestamp_millis_opt(candidate)
                .single()
                .is_some_and(|date| date.minute() == target_minute)
            {
                return candidate;
            }
            candidate += 60_000;
        }
        return candidate;
    }
    let (hour, time_minute) = parse_time(time).unwrap_or((9, 0));
    let target_day = day_of_week.clamp(0, 6) as u32;
    for offset in 0..15 {
        let date = start.date_naive() + chrono::Duration::days(offset);
        let weekday = date.weekday().num_days_from_sunday();
        if parsed_kind == Some(ScheduleKind::Weekdays) && (weekday == 0 || weekday == 6) {
            continue;
        }
        if parsed_kind == Some(ScheduleKind::Weekly) && weekday != target_day {
            continue;
        }
        if let Some(naive) = date.and_hms_opt(hour.min(23), time_minute.min(59), 0) {
            for gap in 0..=180 {
                let target = naive + chrono::Duration::minutes(gap);
                if let Some(candidate) = tz.from_local_datetime(&target).earliest() {
                    let at = candidate.timestamp_millis();
                    if at > after {
                        return at;
                    }
                    break;
                }
            }
        }
    }
    after.saturating_add(7 * 86_400_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, LocalResult, NaiveDateTime, Offset};

    /// Fixed DST zone matching EU transitions for 2026:
    /// - Spring forward: 2026-03-29 02:00 CET (+01:00) -> 03:00 CEST (+02:00)
    ///   (UTC 2026-03-29 01:00:00Z)
    /// - Fall back: 2026-10-25 03:00 CEST (+02:00) -> 02:00 CET (+01:00)
    ///   (UTC 2026-10-25 01:00:00Z)
    #[derive(Clone, Copy, Debug)]
    struct EuTestTz;

    const SPRING_UTC_MS: i64 = 1_774_746_000_000; // 2026-03-29T01:00:00Z
    const FALL_UTC_MS: i64 = 1_792_890_000_000; // 2026-10-25T01:00:00Z

    impl EuTestTz {
        fn cet() -> FixedOffset {
            FixedOffset::east_opt(3600).unwrap()
        }
        fn cest() -> FixedOffset {
            FixedOffset::east_opt(7200).unwrap()
        }
        fn utc_ms(s: &str) -> i64 {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .timestamp_millis()
        }
    }

    impl TimeZone for EuTestTz {
        type Offset = FixedOffset;

        fn from_offset(_offset: &Self::Offset) -> Self {
            Self
        }

        fn offset_from_local_date(&self, local: &chrono::NaiveDate) -> LocalResult<Self::Offset> {
            let noon = local.and_hms_opt(12, 0, 0).unwrap();
            self.offset_from_local_datetime(&noon)
        }

        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<Self::Offset> {
            let spring_start =
                NaiveDateTime::parse_from_str("2026-03-29T02:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
            let spring_end =
                NaiveDateTime::parse_from_str("2026-03-29T03:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
            let fall_start =
                NaiveDateTime::parse_from_str("2026-10-25T02:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
            let fall_end =
                NaiveDateTime::parse_from_str("2026-10-25T03:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();

            if *local >= spring_start && *local < spring_end {
                LocalResult::None
            } else if *local >= fall_start && *local < fall_end {
                LocalResult::Ambiguous(Self::cest(), Self::cet())
            } else if *local < spring_start || *local >= fall_end {
                LocalResult::Single(Self::cet())
            } else {
                LocalResult::Single(Self::cest())
            }
        }

        fn offset_from_utc_date(&self, utc: &chrono::NaiveDate) -> Self::Offset {
            let noon = utc.and_hms_opt(12, 0, 0).unwrap();
            self.offset_from_utc_datetime(&noon)
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
            let ms = utc.and_utc().timestamp_millis();
            if (SPRING_UTC_MS..FALL_UTC_MS).contains(&ms) {
                Self::cest()
            } else {
                Self::cet()
            }
        }
    }

    #[test]
    fn spring_forward_gap_fires_at_first_valid_minute_and_never_skips_the_day() {
        let habit = crate::mono::habits::Schedule {
            schedule_kind: "daily".into(),
            time: "02:30".into(),
            ..Default::default()
        };
        let before = EuTestTz::utc_ms("2026-03-29T00:15:00Z"); // 01:15 CET
        let at = habit.next_in_tz(&EuTestTz, before);
        // 02:30 does not exist on 2026-03-29; first valid minute is 03:00 CEST (01:00Z).
        assert_eq!(at, EuTestTz::utc_ms("2026-03-29T01:00:00Z"));
        // Next occurrence after 03:00 CEST is 2026-03-30 02:30 CEST (00:30Z).
        assert_eq!(
            habit.next_in_tz(&EuTestTz, at),
            EuTestTz::utc_ms("2026-03-30T00:30:00Z")
        );
        // AutomationTrigger uses the exact same engine.
        assert_eq!(next_at_in_tz(&EuTestTz, "daily", 0, "02:30", 1, before), at);
        let _ = EuTestTz::cet().fix();
    }

    #[test]
    fn fall_back_repeated_hour_fires_once_for_both_habits_and_automations() {
        let habit = crate::mono::habits::Schedule {
            schedule_kind: "daily".into(),
            time: "02:30".into(),
            ..Default::default()
        };
        let before = EuTestTz::utc_ms("2026-10-24T23:30:00Z"); // 01:30 CEST
        let first = habit.next_in_tz(&EuTestTz, before);
        // First 02:30 CEST = 00:30Z.
        assert_eq!(first, EuTestTz::utc_ms("2026-10-25T00:30:00Z"));
        // After the first 02:30 runs, the next occurrence must be tomorrow 02:30 CET (01:30Z),
        // NOT the second 02:30 CET (01:30Z on the same day).
        let after_first = habit.next_in_tz(&EuTestTz, first);
        assert_eq!(after_first, EuTestTz::utc_ms("2026-10-26T01:30:00Z"));
        assert_eq!(
            next_at_in_tz(&EuTestTz, "daily", 0, "02:30", 1, first),
            after_first
        );
    }
}
