//! Cron expressions for scheduled prompts (port of `src/main/cron.js`): five fields (minute hour
//! day-of-month month day-of-week) in local time, with *, lists (1,5), ranges (1-5) and steps
//! (*/15, 8-18/2). Day of week: 0 or 7 = Sunday. As in cron, when both day fields are restricted a
//! day matches if either one does.
use chrono::{Datelike, Duration, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Timelike};

struct Field {
    name: &'static str,
    min: u64,
    max: u64,
}

const FIELDS: [Field; 5] = [
    Field { name: "minute", min: 0, max: 59 },
    Field { name: "hour", min: 0, max: 23 },
    Field { name: "day of month", min: 1, max: 31 },
    Field { name: "month", min: 1, max: 12 },
    Field { name: "day of week", min: 0, max: 7 },
];
const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// A parsed expression; each set is a bit mask of the allowed values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cron {
    pub minute: u64,
    pub hour: u64,
    pub dom: u64,
    pub month: u64,
    pub dow: u64,
    pub dom_any: bool,
    pub dow_any: bool,
}

fn has(set: u64, v: u32) -> bool {
    v < 64 && set & (1u64 << v) != 0
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn num(s: &str) -> u64 {
    s.parse::<u64>().unwrap_or(u64::MAX)
}

/// One part of a list: `(\*|\d+(?:-\d+)?)(?:\/(\d+))?` → (range, step).
fn split_part(part: &str) -> Option<(&str, Option<&str>)> {
    let (range, step) = match part.split_once('/') {
        Some((r, s)) => (r, Some(s)),
        None => (part, None),
    };
    if let Some(s) = step {
        if !is_digits(s) {
            return None;
        }
    }
    let range_ok = range == "*"
        || match range.split_once('-') {
            Some((a, b)) => is_digits(a) && is_digits(b),
            None => is_digits(range),
        };
    range_ok.then_some((range, step))
}

fn parse_field(text: &str, f: &Field) -> Result<u64, String> {
    let mut set = 0u64;
    for part in text.split(',') {
        let Some((range, step_s)) = split_part(part) else {
            return Err(format!("Schedule: \"{part}\" is not a valid {}", f.name));
        };
        let step = step_s.map(num).unwrap_or(1);
        if step < 1 {
            return Err(format!("Schedule: step 0 in {}", f.name));
        }
        let (mut lo, mut hi) = (f.min, f.max);
        if range != "*" {
            match range.split_once('-') {
                Some((a, b)) => {
                    lo = num(a);
                    hi = num(b);
                }
                None => {
                    lo = num(range);
                    // "5/15" means from 5 to the end in steps, "5" alone only 5.
                    hi = if step_s.is_none() { lo } else { f.max };
                }
            }
        }
        if lo < f.min || hi > f.max || lo > hi {
            return Err(format!("Schedule: {} must be {}–{}", f.name, f.min, f.max));
        }
        let mut v = lo;
        while v <= hi {
            set |= 1u64 << v;
            v = v.saturating_add(step);
        }
    }
    Ok(set)
}

/// `parseCron(expr)`.
pub fn parse_cron(expr: &str) -> Result<Cron, String> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return Err("Schedule: five fields are needed (minute hour day month weekday)".into());
    }
    let mut sets = [0u64; 5];
    for (i, p) in parts.iter().enumerate() {
        sets[i] = parse_field(p, &FIELDS[i])?;
    }
    let mut dow = sets[4] & 0x7f;
    if has(sets[4], 7) {
        dow |= 1;
    }
    Ok(Cron {
        minute: sets[0],
        hour: sets[1],
        dom: sets[2],
        month: sets[3],
        dow,
        dom_any: parts[2] == "*",
        dow_any: parts[4] == "*",
    })
}

fn day_matches(c: &Cron, d: &NaiveDateTime) -> bool {
    let dom = has(c.dom, d.day());
    let dow = has(c.dow, d.weekday().num_days_from_sunday());
    match (c.dom_any, c.dow_any) {
        (true, true) => true,
        (true, false) => dow,
        (false, true) => dom,
        _ => dom || dow,
    }
}

fn local_ms(n: &NaiveDateTime) -> Option<i64> {
    match Local.from_local_datetime(n) {
        LocalResult::Single(t) => Some(t.timestamp_millis()),
        LocalResult::Ambiguous(a, _) => Some(a.timestamp_millis()),
        LocalResult::None => None, // a time skipped by a DST change
    }
}

fn first_of_next_month(d: &NaiveDateTime) -> NaiveDateTime {
    let (y, m) = if d.month() == 12 { (d.year() + 1, 1) } else { (d.year(), d.month() + 1) };
    NaiveDate::from_ymd_opt(y, m, 1).unwrap_or(d.date()).and_hms_opt(0, 0, 0).unwrap_or(*d)
}

/// `nextRun(cron, from)`: first time (ms) after `from_ms` that matches, in local time; `None` if
/// there is none within five years (e.g. 31 February).
pub fn next_run(c: &Cron, from_ms: i64) -> Option<i64> {
    let from = Local.timestamp_millis_opt(from_ms).single()?.naive_local();
    let mut d = from.with_second(0)?.with_nanosecond(0)? + Duration::minutes(1);
    let limit = from + Duration::days(5 * 366);
    let mut i = 0;
    while i < 200_000 && d <= limit {
        i += 1;
        if !has(c.month, d.month()) {
            d = first_of_next_month(&d);
            continue;
        }
        if !day_matches(c, &d) {
            d = (d.date() + Duration::days(1)).and_hms_opt(0, 0, 0)?;
            continue;
        }
        if !has(c.hour, d.hour()) {
            d = d.with_minute(0)? + Duration::hours(1);
            continue;
        }
        if !has(c.minute, d.minute()) {
            d += Duration::minutes(1);
            continue;
        }
        match local_ms(&d) {
            Some(t) if t > from_ms => return Some(t),
            _ => d += Duration::minutes(1),
        }
    }
    None
}

/// `nextRun(expr, from)` for an expression.
pub fn next_run_expr(expr: &str, from_ms: i64) -> Result<Option<i64>, String> {
    Ok(next_run(&parse_cron(expr)?, from_ms))
}

fn pad(s: &str) -> String {
    format!("{s:0>2}")
}

/// `describeCron(expr)`: short text for the common shapes, the expression itself for everything else.
pub fn describe_cron(expr: &str) -> String {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return expr.to_string();
    }
    let (mi, ho, dom, mon, dow) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
    if dom != "*" || mon != "*" {
        return expr.to_string();
    }
    if is_digits(mi) && ho == "*" && dow == "*" {
        return format!("every hour at :{}", pad(mi));
    }
    if let Some(n) = mi.strip_prefix("*/").filter(|n| is_digits(n)) {
        if ho == "*" && dow == "*" {
            return format!("every {n} minutes");
        }
    }
    if !is_digits(mi) || !is_digits(ho) {
        return expr.to_string();
    }
    let time = format!("{}:{}", pad(ho), pad(mi));
    if dow == "*" {
        return format!("every day at {time}");
    }
    if dow == "1-5" {
        return format!("weekdays at {time}");
    }
    let list: Vec<&str> = dow.split(',').collect();
    if list.iter().all(|d| d.len() == 1 && matches!(d.as_bytes()[0], b'0'..=b'7')) {
        let names: Vec<&str> = list.iter().map(|d| DAYS[(d.as_bytes()[0] - b'0') as usize % 7]).collect();
        return format!("{} at {time}", names.join(", "));
    }
    expr.to_string()
}
