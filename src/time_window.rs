use std::sync::OnceLock;

use chrono::{
    DateTime, Datelike, Duration, Local, Months, NaiveDate, NaiveTime, TimeZone, Utc,
};
use regex::Regex;

/// A recency constraint parsed from the query in code: "in the past 24 hours", "yesterday",
/// "this week". Jev never does date math; it only sees the phrase and each candidate's recency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeWindow {
    /// The words that expressed the window, exactly as typed.
    pub phrase: String,
    /// Oldest moment that still counts. Items older than this are dropped before Jev sees them.
    pub since: DateTime<Utc>,
    /// Newest moment that still counts, for windows like "yesterday". None means up to now.
    pub until: Option<DateTime<Utc>>,
    /// The query with the window phrase removed, for fuzzy matching against titles.
    pub remainder: String,
}

fn relative_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:(?:in|from|within|over|during)\s+)?(?:the\s+)?(?:past|last|previous|recent)\s+(?:(\d+|(?:a\s+)?(?:couple(?:\s+of)?|few)|a|an|one|two|three|four|five|six|seven|eight|nine|ten|twelve)\s+)?(minutes?|mins?|hours?|hrs?|h|days?|weeks?|months?)\b",
        )
        .expect("valid relative regex")
    })
}

fn named_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:(?:from|since|during|on)\s+)?(earlier\s+today|today|yesterday|this\s+morning|this\s+afternoon|this\s+evening|tonight|this\s+week|this\s+month|last\s+week|last\s+month|last\s+night|just\s+now|recently)\b",
        )
        .expect("valid named regex")
    })
}

fn ago_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:(?:from|since)\s+)?(\d+|(?:a\s+)?(?:couple(?:\s+of)?|few)|a|an|one|two|three|four|five|six|seven|eight|nine|ten|twelve)\s+(days?|weeks?|months?)\s+ago\b",
        )
        .expect("valid ago regex")
    })
}

fn unit_seconds(unit: &str) -> Option<f64> {
    match unit {
        "minute" | "minutes" | "min" | "mins" => Some(60.0),
        "hour" | "hours" | "hr" | "hrs" | "h" => Some(3_600.0),
        "day" | "days" => Some(86_400.0),
        "week" | "weeks" => Some(604_800.0),
        "month" | "months" => Some(2_592_000.0),
        _ => None,
    }
}

fn number_word(word: &str) -> Option<u32> {
    match word {
        "a" | "an" | "one" => Some(1),
        "two" | "couple" => Some(2),
        "three" | "few" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        "ten" => Some(10),
        "twelve" => Some(12),
        _ => None,
    }
}

fn parse_count(raw: Option<&str>) -> Option<u32> {
    let Some(raw) = raw else {
        return Some(1);
    };
    let lower = raw.to_lowercase();
    let word = lower
        .split_whitespace()
        .find(|&w| w != "a" && w != "of")
        .unwrap_or("a");
    let value = word.parse::<u32>().ok().or_else(|| number_word(word))?;
    (value > 0).then_some(value)
}

fn remove_span(query: &str, start: usize, end: usize) -> String {
    let mut text = String::with_capacity(query.len());
    text.push_str(&query[..start]);
    text.push(' ');
    text.push_str(&query[end..]);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn local_at<Tz: TimeZone>(tz: &Tz, date: NaiveDate, hour: u32) -> DateTime<Utc> {
    let naive = date.and_time(NaiveTime::from_hms_opt(hour, 0, 0).expect("valid hour"));
    tz.from_local_datetime(&naive)
        .earliest()
        .or_else(|| tz.from_local_datetime(&naive).latest())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
}

impl TimeWindow {
    pub fn contains(&self, age_days: f64, now: DateTime<Utc>) -> bool {
        if !age_days.is_finite() || age_days < 0.0 {
            return false;
        }
        let millis = (age_days * 86_400_000.0).round() as i64;
        let moment = now - Duration::milliseconds(millis);
        if moment < self.since {
            return false;
        }
        if let Some(until) = self.until {
            if moment >= until {
                return false;
            }
        }
        true
    }

    pub fn parse(query: &str, now: DateTime<Utc>) -> Option<Self> {
        Self::parse_in_tz(query, now, &Local)
    }

    pub fn parse_in_tz<Tz: TimeZone>(query: &str, now: DateTime<Utc>, tz: &Tz) -> Option<Self> {
        let local_now = now.with_timezone(tz);
        let today = local_now.date_naive();
        let relative = relative_re().captures(query);

        if let Some(caps) = named_re().captures(query) {
            let full = caps.get(0)?;
            let key_raw = caps.get(1)?.as_str();
            let key = key_raw
                .to_lowercase()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if key != "recently" || relative.is_none() {
                let start_of_today = local_at(tz, today, 0);
                let mut since = start_of_today;
                let mut until = None;
                match key.as_str() {
                    "yesterday" => {
                        let yday = today.pred_opt()?;
                        since = local_at(tz, yday, 0);
                        until = Some(start_of_today);
                    }
                    "last night" => {
                        let yday = today.pred_opt()?;
                        since = local_at(tz, yday, 18);
                        until = Some(local_at(tz, today, 6));
                    }
                    "this morning" => {
                        until = Some(local_at(tz, today, 12));
                    }
                    "this afternoon" => {
                        since = local_at(tz, today, 12);
                        until = Some(local_at(tz, today, 18));
                    }
                    "this evening" | "tonight" => {
                        since = local_at(tz, today, 18);
                    }
                    "this week" => {
                        let days_from_sun = today.weekday().num_days_from_sunday() as i64;
                        let week_start = today - Duration::days(days_from_sun);
                        since = local_at(tz, week_start, 0);
                    }
                    "last week" => {
                        let days_from_sun = today.weekday().num_days_from_sunday() as i64;
                        let this_week = today - Duration::days(days_from_sun);
                        let prev_week = this_week - Duration::days(7);
                        since = local_at(tz, prev_week, 0);
                        until = Some(local_at(tz, this_week, 0));
                    }
                    "this month" => {
                        let month_start = NaiveDate::from_ymd_opt(today.year(), today.month(), 1)?;
                        since = local_at(tz, month_start, 0);
                    }
                    "last month" => {
                        let this_month = NaiveDate::from_ymd_opt(today.year(), today.month(), 1)?;
                        let prev_month = this_month.checked_sub_months(Months::new(1))?;
                        since = local_at(tz, prev_month, 0);
                        until = Some(local_at(tz, this_month, 0));
                    }
                    "just now" => {
                        since = now - Duration::minutes(15);
                    }
                    "recently" => {
                        since = now - Duration::days(3);
                    }
                    _ => {
                        since = start_of_today;
                    }
                }
                if full.as_str().to_lowercase().starts_with("since ") {
                    until = None;
                }
                return Some(Self {
                    phrase: full.as_str().to_string(),
                    since,
                    until,
                    remainder: remove_span(query, full.start(), full.end()),
                });
            }
        }

        if let Some(caps) = ago_re().captures(query) {
            let full = caps.get(0)?;
            let count = parse_count(caps.get(1).map(|m| m.as_str()))?;
            let unit = caps.get(2)?.as_str().to_lowercase();
            let seconds = unit_seconds(&unit)?;
            if (count as f64) * seconds > 3.15e10 {
                return None;
            }
            let (since, until) = if unit.starts_with("month") {
                let target = today.checked_sub_months(Months::new(count))?;
                let start = NaiveDate::from_ymd_opt(target.year(), target.month(), 1)?;
                let end = start.checked_add_months(Months::new(1))?;
                (local_at(tz, start, 0), local_at(tz, end, 0))
            } else if unit.starts_with("week") {
                let target = today - Duration::weeks(count as i64);
                let days_from_sun = target.weekday().num_days_from_sunday() as i64;
                let start = target - Duration::days(days_from_sun);
                let end = start + Duration::days(7);
                (local_at(tz, start, 0), local_at(tz, end, 0))
            } else {
                let target = today - Duration::days(count as i64);
                let end = target.succ_opt()?;
                (local_at(tz, target, 0), local_at(tz, end, 0))
            };
            let until = if full.as_str().to_lowercase().starts_with("since ") {
                None
            } else {
                Some(until)
            };
            return Some(Self {
                phrase: full.as_str().to_string(),
                since,
                until,
                remainder: remove_span(query, full.start(), full.end()),
            });
        }

        if let Some(caps) = relative {
            let full = caps.get(0)?;
            let count = parse_count(caps.get(1).map(|m| m.as_str()))?;
            let unit = caps.get(2)?.as_str().to_lowercase();
            let seconds = unit_seconds(&unit)?;
            let duration = (count as f64) * seconds;
            if duration > 3.15e10 {
                return None;
            }
            let since = if unit.starts_with("month") {
                let target = today.checked_sub_months(Months::new(count))?;
                let naive = target.and_time(local_now.time());
                tz.from_local_datetime(&naive)
                    .earliest()
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|| now - Duration::seconds(duration as i64))
            } else {
                now - Duration::seconds(duration.round() as i64)
            };
            return Some(Self {
                phrase: full.as_str().to_string(),
                since,
                until: None,
                remainder: remove_span(query, full.start(), full.end()),
            });
        }

        None
    }

    /// How the window is described to Jev alongside the query.
    pub fn description(&self, now: DateTime<Utc>) -> String {
        let mut text = format!(
            "{}: items from {}",
            self.phrase,
            format_relative(self.since, now)
        );
        if let Some(until) = self.until {
            text.push_str(&format!(" until {}", format_relative(until, now)));
        }
        text
    }
}

fn format_relative(target: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let diff = (now - target).num_seconds();
    let abs = diff.abs();
    let future = diff < 0;
    let phrase = if abs < 60 {
        if abs <= 1 {
            "now".to_string()
        } else {
            format!("{abs} seconds")
        }
    } else if abs < 3_600 {
        let mins = abs / 60;
        if mins == 1 {
            "1 minute".to_string()
        } else {
            format!("{mins} minutes")
        }
    } else if abs < 86_400 {
        let hours = abs / 3_600;
        if hours == 1 {
            "1 hour".to_string()
        } else {
            format!("{hours} hours")
        }
    } else if abs < 2_592_000 {
        let days = abs / 86_400;
        if days == 1 {
            "1 day".to_string()
        } else {
            format!("{days} days")
        }
    } else {
        let months = abs / 2_592_000;
        if months == 1 {
            "1 month".to_string()
        } else {
            format!("{months} months")
        }
    };
    if phrase == "now" {
        phrase
    } else if future {
        format!("in {phrase}")
    } else {
        format!("{phrase} ago")
    }
}
