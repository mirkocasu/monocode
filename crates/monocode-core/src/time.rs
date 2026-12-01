//! Clock and time labels: Sidebar.tsx's relative session time, the footer's
//! countdowns and local calendar dates.
use chrono::{DateTime, Local, NaiveDate, TimeZone};

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn relative(value: u64, now: u64) -> String {
    if value == 0 {
        return String::new();
    }
    let seconds = now.saturating_sub(value).saturating_add(500) / 1_000;
    if seconds < 60 {
        return "now".into();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return if minutes.is_multiple_of(60) {
            format!("{hours}h")
        } else {
            format!("{hours}h {}m", minutes % 60)
        };
    }
    let days = hours / 24;
    if days < 7 {
        return format!("{days}d");
    }
    date_label(value)
}

/// The local wall-clock time of `epoch_ms`, as "09:05".
pub fn local_clock(epoch_ms: u64) -> String {
    #[cfg(unix)]
    {
        let time = (epoch_ms / 1000) as libc::time_t;
        let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
        // localtime_r writes the caller-owned buffer and doesn't share tm storage.
        if !unsafe { libc::localtime_r(&time, local.as_mut_ptr()) }.is_null() {
            let local = unsafe { local.assume_init() };
            return format!("{:02}:{:02}", local.tm_hour, local.tm_min);
        }
    }
    let minutes = epoch_ms / 60_000;
    format!("{:02}:{:02}", (minutes / 60) % 24, minutes % 60)
}

/// The local calendar day of `ms`, as "Nov 14".
pub fn date_label(ms: u64) -> String {
    date_label_in(ms, &chrono::Local)
}

fn date_label_in<Tz: TimeZone>(ms: u64, zone: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .map(|date| date.with_timezone(zone).format("%b %-d").to_string())
        .unwrap_or_default()
}

/// The local calendar day of `ms`.
pub fn local_day(ms: u64) -> Option<NaiveDate> {
    DateTime::from_timestamp_millis(i64::try_from(ms).ok()?)
        .map(|date| date.with_timezone(&Local).date_naive())
}

/// How long something took: "45s", "3m" or "3m 20s", to the nearest second
/// and never less than a second.
pub fn elapsed(ms: u64) -> String {
    let seconds = ms.saturating_add(500).saturating_div(1000).max(1);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    }
}

/// `at` against `now`, in the words of Intl.RelativeTimeFormat: "5 minutes
/// ago", "yesterday", "in 2 weeks". Empty for an unknown time, `0`.
pub fn relative_phrase(at: i64, now: i64) -> String {
    if at == 0 {
        return String::new();
    }
    let mut value = (((at - now) as f64 / 1000.) + 0.5).floor();
    let mut unit = "second";
    for (step, name) in [
        (60., "second"),
        (60., "minute"),
        (24., "hour"),
        (7., "day"),
        (4.34524, "week"),
        (12., "month"),
        (f64::INFINITY, "year"),
    ] {
        unit = name;
        if value.abs() < step {
            break;
        }
        value = ((value / step) + 0.5).floor();
    }
    let amount = value as i64;
    match (unit, amount) {
        ("second", 0) => "now".into(),
        ("day", -1) => "yesterday".into(),
        ("day", 1) => "tomorrow".into(),
        ("week" | "month" | "year", -1) => format!("last {unit}"),
        ("week" | "month" | "year", 1) => format!("next {unit}"),
        _ => {
            let count = amount.unsigned_abs();
            let label = format!("{count} {unit}{}", if count == 1 { "" } else { "s" });
            if amount > 0 {
                format!("in {label}")
            } else {
                format!("{label} ago")
            }
        }
    }
}

/// A countdown such as "3h 54m" or "6d 7h"; "now" once it has run out.
pub fn duration(ms: i64) -> String {
    if ms <= 0 {
        return "now".into();
    }
    let minutes = ms / 60_000;
    let hours = minutes / 60;
    if hours >= 24 {
        let days = hours / 24;
        let rest = hours % 24;
        if rest > 0 {
            format!("{days}d {rest}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        let rest = minutes % 60;
        if rest > 0 {
            format!("{hours}h {rest}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{minutes}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Utc};

    #[test]
    fn session_ages_match_the_sidebar_and_keep_unknown_times_blank() {
        let value = 1_700_000_000_000;
        assert_eq!(relative(0, value), "");
        assert_eq!(relative(value, value - 1_000), "now");
        assert_eq!(relative(value, value + 59_499), "now");
        assert_eq!(relative(value, value + 59_500), "1m");
        assert_eq!(relative(value, value + 900_000), "15m");
        assert_eq!(relative(value, value + 3_600_000), "1h");
        assert_eq!(relative(value, value + 10_740_000), "2h 59m");
        assert_eq!(relative(value, value + 86_400_000), "1d");
        assert_eq!(relative(value, value + 604_800_000), date_label(value));
    }

    #[test]
    fn dates_are_labelled_with_the_local_day() {
        // 2023-11-13 23:30 UTC is already Nov 14 at UTC+1.
        let late_evening_utc = 1_699_918_200_000;
        assert_eq!(date_label_in(late_evening_utc, &Utc), "Nov 13");
        let east = FixedOffset::east_opt(3_600).unwrap();
        assert_eq!(date_label_in(late_evening_utc, &east), "Nov 14");
        let west = FixedOffset::west_opt(3_600).unwrap();
        assert_eq!(date_label_in(late_evening_utc, &west), "Nov 13");
        assert_eq!(date_label(u64::MAX), "");
        let week = 604_800_000;
        assert_eq!(
            relative(late_evening_utc, late_evening_utc + week),
            date_label(late_evening_utc)
        );
    }

    #[test]
    fn elapsed_rounds_to_the_second_and_shows_minutes_once_there_are_some() {
        assert_eq!(elapsed(0), "1s");
        assert_eq!(elapsed(499), "1s");
        assert_eq!(elapsed(12_400), "12s");
        assert_eq!(elapsed(59_499), "59s");
        assert_eq!(elapsed(59_500), "1m");
        assert_eq!(elapsed(72_000), "1m 12s");
        assert_eq!(elapsed(3_600_000), "60m");
    }

    #[test]
    fn relative_phrases_read_like_the_inbox_timeline() {
        let now = 1_700_000_000_000;
        let minutes = |n: i64| now + n * 60_000;
        assert_eq!(relative_phrase(0, now), "");
        assert_eq!(relative_phrase(now, now), "now");
        assert_eq!(relative_phrase(minutes(-1), now), "1 minute ago");
        assert_eq!(relative_phrase(minutes(-120), now), "2 hours ago");
        assert_eq!(relative_phrase(minutes(-24 * 60), now), "yesterday");
        assert_eq!(relative_phrase(minutes(3 * 24 * 60), now), "in 3 days");
        assert_eq!(relative_phrase(minutes(-7 * 24 * 60), now), "last week");
        assert_eq!(relative_phrase(minutes(-60 * 24 * 60), now), "2 months ago");
    }

    #[test]
    fn reset_countdowns_match_the_footer() {
        for (ms, expected) in [
            (0, "now"),
            (-1, "now"),
            (47 * 60_000, "47m"),
            (234 * 60_000, "3h 54m"),
            (9060 * 60_000, "6d 7h"),
        ] {
            assert_eq!(duration(ms), expected);
        }
    }
}
