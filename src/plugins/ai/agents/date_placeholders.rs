//! `DiscourseAi::AiHelper::DateFormatter` (lib/ai_helper/date_formatter.rb):
//! the `{{datetime:2pm+1}}` placeholders of a prompt as date BBCode in the
//! user's time zone.

use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Duration, TimeZone};
use chrono_tz::Tz;
use regex::{Captures, Regex};

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\{\{(date_time_offset_minutes|date_offset_days|datetime|date|next_week):([^}]+)\}\}",
    )
    .expect("a valid pattern")
});

const DAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

/// A day name that is none, or an hour past 23: Ruby raises an
/// ArgumentError.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidDate(pub String);

impl std::fmt::Display for InvalidDate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid date placeholder: {}", self.0)
    }
}

impl std::error::Error for InvalidDate {}

/// `process_date_placeholders(text, user)`, at the time given in the
/// user's zone, whose name is as they saved it.
pub fn process(text: &str, zone_name: &str, now: DateTime<Tz>) -> Result<String, InvalidDate> {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for found in PLACEHOLDER.captures_iter(text) {
        let whole = found.get(0).expect("the match");
        out.push_str(&text[at..whole.start()]);
        out.push_str(&placeholder(&found, zone_name, now)?);
        at = whole.end();
    }
    out.push_str(&text[at..]);
    Ok(out)
}

fn placeholder(found: &Captures<'_>, zone: &str, now: DateTime<Tz>) -> Result<String, InvalidDate> {
    let value = &found[2];
    // `a, b = value.split(":")`
    let range = value.split_once(':').map(|(start, rest)| {
        let end = rest.split(':').next().unwrap_or_default();
        (start, end)
    });
    let number = |s: &str| crate::ruby::to_i(s);
    Ok(match (&found[1], range) {
        ("datetime", Some((a, b))) => time_range(offset_time(a, now)?, offset_time(b, now)?, zone),
        ("datetime", None) => date_time(offset_time(value, now)?, zone),
        ("next_week", Some((a, b))) => time_range(next_week(a, now)?, next_week(b, now)?, zone),
        ("next_week", None) => {
            let time = next_week(value, now)?;
            if value.contains('-') {
                date_time(time, zone)
            } else {
                date(time, zone)
            }
        }
        ("date_time_offset_minutes", Some((a, b))) => time_range(
            now + Duration::minutes(number(a)),
            now + Duration::minutes(number(b)),
            zone,
        ),
        ("date_time_offset_minutes", None) => {
            date_time(now + Duration::minutes(number(value)), zone)
        }
        ("date_offset_days", Some((a, b))) => format!(
            "[date-range from={} to={} timezone=\"{zone}\"]",
            days_later(now, number(a)).format("%Y-%m-%d"),
            days_later(now, number(b)).format("%Y-%m-%d"),
        ),
        // `date` and a single `date_offset_days`
        _ => date(days_later(now, number(value)), zone),
    })
}

/// `time + n.days`: the same wall clock that many days on.
fn days_later(time: DateTime<Tz>, days: i64) -> DateTime<Tz> {
    let wall = time.naive_local() + Duration::days(days);
    resolve(time.timezone(), wall)
}

/// A wall clock's moment; one skipped by a clock change is an hour on, and
/// of a repeated one the first is taken, as ActiveSupport does.
fn resolve(zone: Tz, wall: chrono::NaiveDateTime) -> DateTime<Tz> {
    zone.from_local_datetime(&wall)
        .earliest()
        .or_else(|| {
            zone.from_local_datetime(&(wall + Duration::hours(1)))
                .earliest()
        })
        .unwrap_or_else(|| zone.from_utc_datetime(&wall))
}

fn next_week(value: &str, now: DateTime<Tz>) -> Result<DateTime<Tz>, InvalidDate> {
    let mut parts = value.split('-');
    let day = parts.next().unwrap_or_default().to_lowercase();
    let wanted = DAYS
        .iter()
        .position(|d| *d == day)
        .ok_or_else(|| InvalidDate(value.to_string()))? as i64;
    let target = days_later(now, 7);
    let ahead = (wanted - i64::from(target.weekday().num_days_from_sunday())).rem_euclid(7);
    let target = days_later(target, ahead);
    match parts.next() {
        Some(time) => at_hour(time, target),
        None => Ok(target),
    }
}

/// `parse_time_with_offset`: "2pm+1" is two in the afternoon tomorrow.
fn offset_time(value: &str, now: DateTime<Tz>) -> Result<DateTime<Tz>, InvalidDate> {
    let mut parts = value.split('+');
    let time = parts.next().unwrap_or_default();
    match parts.next() {
        Some(days) => at_hour(time, days_later(now, crate::ruby::to_i(days))),
        None => at_hour(time, now),
    }
}

/// `parse_time`: the day at that hour; minutes are not read.
fn at_hour(value: &str, day: DateTime<Tz>) -> Result<DateTime<Tz>, InvalidDate> {
    let mut hour = crate::ruby::to_i(value);
    let lower = value.to_lowercase();
    if lower.contains("pm") && hour != 12 {
        hour += 12;
    } else if lower.contains("am") && hour == 12 {
        hour = 0;
    }
    let wall = u32::try_from(hour)
        .ok()
        .and_then(|h| day.date_naive().and_hms_opt(h, 0, 0))
        .ok_or_else(|| InvalidDate(value.to_string()))?;
    Ok(resolve(day.timezone(), wall))
}

fn date(time: DateTime<Tz>, zone: &str) -> String {
    format!("[date={} timezone=\"{zone}\"]", time.format("%Y-%m-%d"))
}

fn date_time(time: DateTime<Tz>, zone: &str) -> String {
    format!(
        "[date={} time={} timezone=\"{zone}\"]",
        time.format("%Y-%m-%d"),
        time.format("%H:%M:%S")
    )
}

fn time_range(start: DateTime<Tz>, end: DateTime<Tz>, zone: &str) -> String {
    let format = "%Y-%m-%dT%H:%M:%S";
    format!(
        "[date-range from={} to={} timezone=\"{zone}\"]",
        start.format(format),
        end.format(format)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// date_formatter_spec.rb's cases, on its Friday evening in Sydney.
    #[test]
    fn placeholders_become_dates() {
        let now = chrono_tz::Australia::Sydney
            .with_ymd_and_hms(2024, 3, 15, 14, 30, 0)
            .unwrap();
        let zone = "Australia/Sydney";
        let cases = [
            (
                "{{date:1}}",
                "[date=2024-03-16 timezone=\"Australia/Sydney\"]",
            ),
            (
                "{{datetime:2pm+1}}",
                "[date=2024-03-16 time=14:00:00 timezone=\"Australia/Sydney\"]",
            ),
            (
                "{{datetime:12am}}",
                "[date=2024-03-15 time=00:00:00 timezone=\"Australia/Sydney\"]",
            ),
            (
                "{{datetime:2pm+1:3pm+2}}",
                "[date-range from=2024-03-16T14:00:00 to=2024-03-17T15:00:00 timezone=\"Australia/Sydney\"]",
            ),
            (
                "{{next_week:tuesday}}",
                "[date=2024-03-26 timezone=\"Australia/Sydney\"]",
            ),
            (
                "{{next_week:friday-11am}}",
                "[date=2024-03-22 time=11:00:00 timezone=\"Australia/Sydney\"]",
            ),
            (
                "{{date_time_offset_minutes:30:90}}",
                "[date-range from=2024-03-15T15:00:00 to=2024-03-15T16:00:00 timezone=\"Australia/Sydney\"]",
            ),
            (
                "{{date_offset_days:0:7}}",
                "[date-range from=2024-03-15 to=2024-03-22 timezone=\"Australia/Sydney\"]",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(process(text, zone, now).unwrap(), expected, "{text}");
        }
        let mixed = process("on {{date:0}}, {{other:1}}", zone, now).unwrap();
        assert_eq!(mixed, format!("on {}, {{{{other:1}}}}", date(now, zone)));
        assert!(process("{{next_week:someday}}", zone, now).is_err());
    }
}
