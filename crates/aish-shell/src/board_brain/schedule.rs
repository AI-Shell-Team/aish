use super::*;

/// The next local occurrence of `HH:MM`, as unix seconds.
///
/// A clock time already past today means tomorrow: a person asking at 17:05
/// for "17 点" means the next five o'clock, and scheduling into the past would
/// fire the moment it is registered. The flag says which day it landed on, so
/// the CHAT line can say 今天 or 明天.
///
/// Accepts `17:00`, `17：00` (full-width colon), `17点`, `17点整`, `17时`. A bare
/// hour is unambiguous here — the field exists only for clock times — so `17`
/// is 17:00 rather than a refusal.
pub fn next_local_at(clock: &str, now: chrono::DateTime<chrono::Local>) -> Option<(u64, bool)> {
    let text = clock.trim().replace('：', ":");
    let (hour, minute) = if let Some((h, m)) = text.split_once(':') {
        (h.trim().parse::<u32>().ok()?, m.trim().parse::<u32>().ok()?)
    } else {
        let stripped = text
            .trim_end_matches('整')
            .trim_end_matches('点')
            .trim_end_matches('时')
            .trim();
        (stripped.parse::<u32>().ok()?, 0)
    };
    if hour > 23 || minute > 59 {
        return None;
    }
    use chrono::TimeZone;
    let today = now.date_naive();
    let at = today.and_hms_opt(hour, minute, 0)?;
    let candidate = chrono::Local.from_local_datetime(&at).single()?;
    if candidate > now {
        return Some((candidate.timestamp() as u64, true));
    }
    let tomorrow = today.succ_opt()?;
    let at = tomorrow.and_hms_opt(hour, minute, 0)?;
    let next = chrono::Local.from_local_datetime(&at).single()?;
    Some((next.timestamp() as u64, false))
}

/// Longest task text a schedule may carry, in characters.
///
/// Characters for the same reason as [`MAX_MESSAGE`]: the task is the person's
/// own words, and a byte budget would refuse a Chinese one at a third of the
/// length an English one gets.
pub(crate) const MAX_SCHEDULE_TASK: usize = 2_000;
/// Shortest period a schedule may have, in seconds.
///
/// A one-second timer would fire on every pass and turn the board into a
/// runaway worker: the daemon ticks at 500 ms, so this is the smallest period
/// that still leaves the person time to read the row.
pub(crate) const MIN_SCHEDULE_SECONDS: u64 = 30;
/// Longest period a schedule may have, in seconds (30 days).
pub(crate) const MAX_SCHEDULE_SECONDS: u64 = 30 * 86_400;

/// Words that ask for something to happen repeatedly.
///
/// The guard is deliberately *narrow*: a schedule is only accepted when the
/// person's message contains one of these. A model that schedules without them
/// is inventing a recurring job, which is exactly the failure this prevents —
/// the person says "check the CI", and a timer bills every thirty minutes
/// forever. Matching is on the lowercased message, so it is a keyword check
/// and not an understanding of intent; that is the point, because the failure
/// mode of a false negative is a refused schedule the person can retype, while
/// a false positive is an unbounded bill.
pub(crate) const SCHEDULE_INTENT: &[&str] = &[
    "every",
    "each",
    "hourly",
    "daily",
    "weekly",
    "monthly",
    "periodically",
    "recurring",
    "cron",
    "schedule",
    "定时",
    "每隔",
    "每",
    "周期",
    "每天",
    "每小时",
    "每周",
    "每月",
    "regelmäßig",
    "jede",
    "cada",
    "chaque",
    "toutes",
    "定期的",
];

/// Whether `message` asks for a recurring job.
pub fn schedule_intent_clear(message: &str) -> bool {
    let lowered = message.to_lowercase();
    SCHEDULE_INTENT.iter().any(|word| lowered.contains(word))
}

/// Whether the person's own words ask for a clock time rather than a period.
///
/// "今天 17 点" and "at 17:00" are one-shots; "every 30m" is not. The check is
/// deliberately separate from [`schedule_intent_clear`]: a request that says
/// "每天 17 点" contains both a recurring word and a clock, and it is the
/// recurring word that decides — the caller checks that one first.
pub fn one_shot_intent_clear(message: &str) -> bool {
    const ONCE: [&str; 6] = ["点", "时", ":", "：", "at ", "一次"];
    let lowered = message.to_lowercase();
    ONCE.iter().any(|word| lowered.contains(word))
}

/// Validate one schedule request against the person's own message.
///
/// Three checks, all of which must pass:
///
/// 1. The message asks for something recurring ([`schedule_intent_clear`]).
/// 2. The period parses and sits inside the allowed range.
/// 3. The task is non-empty and bounded.
///
/// A failure is an error rather than a silent drop: a reply that asked for a
/// schedule and did not get one must not read as "planned".
pub(crate) fn parse_schedule_request(
    schedule: &ModelSchedule,
    message: &str,
) -> Result<ScheduleRequest, String> {
    // The two shapes are gated by their own words: a one-shot needs a clock in
    // the request, a periodic timer needs a recurring word. Checking the
    // recurring one first refused every "今天 17 点" line before the clock was
    // ever read.
    let at = schedule.at.trim();
    let every = schedule.every.trim();
    if !at.is_empty() && !every.is_empty() {
        return Err("schedule has both a period and a clock time: pick one".to_string());
    }
    if !at.is_empty() {
        if !one_shot_intent_clear(message) {
            return Err(
                "schedule refused: the request names no clock time to run once at".to_string(),
            );
        }
        let (unix, today) = next_local_at(at, chrono::Local::now())
            .ok_or_else(|| format!("invalid schedule clock: {at}"))?;
        let task = schedule.task.trim();
        if task.is_empty() {
            return Err("schedule needs a task".to_string());
        }
        if task.chars().count() > MAX_SCHEDULE_TASK {
            return Err(format!(
                "schedule task is too long (max {MAX_SCHEDULE_TASK} characters)"
            ));
        }
        let kind = match schedule.kind.as_deref().map(str::trim) {
            None | Some("") => aish_supervisor::TimerKind::Goal,
            Some(raw) => raw
                .parse()
                .map_err(|error: String| format!("invalid schedule kind: {error}"))?,
        };
        let acceptance = validate_schedule_acceptance(&schedule.acceptance)?;
        return Ok(ScheduleRequest {
            cadence: Cadence::At {
                unix,
                label: at.to_string(),
                today,
            },
            kind,
            task: task.to_string(),
            acceptance,
        });
    }
    if !schedule_intent_clear(message) {
        return Err(
            "schedule refused: the request does not ask for anything recurring".to_string(),
        );
    }
    let every_seconds =
        parse_schedule_period(every).ok_or_else(|| format!("invalid schedule period: {every}"))?;
    if !(MIN_SCHEDULE_SECONDS..=MAX_SCHEDULE_SECONDS).contains(&every_seconds) {
        return Err(format!(
            "schedule period out of range: {every_seconds}s (allowed {MIN_SCHEDULE_SECONDS}..={MAX_SCHEDULE_SECONDS})"
        ));
    }
    let task = schedule.task.trim();
    if task.is_empty() {
        return Err("schedule needs a task".to_string());
    }
    if task.chars().count() > MAX_SCHEDULE_TASK {
        return Err(format!(
            "schedule task is too long (max {MAX_SCHEDULE_TASK} characters)"
        ));
    }
    let kind = match schedule.kind.as_deref().map(str::trim) {
        None | Some("") => aish_supervisor::TimerKind::Goal,
        Some(raw) => raw
            .parse()
            .map_err(|error: String| format!("invalid schedule kind: {error}"))?,
    };
    let acceptance = validate_schedule_acceptance(&schedule.acceptance)?;
    Ok(ScheduleRequest {
        cadence: Cadence::Every {
            seconds: every_seconds,
        },
        kind,
        task: task.to_string(),
        acceptance,
    })
}

/// Validate a schedule's acceptance list under the same limits a plan step
/// uses, so a scheduled ticket's review contract cannot exceed the schema.
pub(crate) fn validate_schedule_acceptance(items: &[String]) -> Result<Vec<String>, String> {
    if items.len() > 16 {
        return Err("schedule has too many acceptance criteria (max 16)".to_string());
    }
    let mut out = Vec::new();
    for item in items {
        let text = item.trim();
        if text.is_empty() {
            continue;
        }
        if text.chars().count() > 500 {
            return Err(
                "schedule acceptance criterion is too long (max 500 characters)".to_string(),
            );
        }
        out.push(text.to_string());
    }
    Ok(out)
}

/// `30s` / `5m` / `2h` / `1d` / `1800` → seconds.
///
/// A bare number is seconds, which is what a model writes when it does not
/// pick a unit. Days are accepted because "daily" is a schedule a person asks
/// for by name.
pub(crate) fn parse_schedule_period(text: &str) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    let (digits, unit) = match text.char_indices().last() {
        Some((index, ch)) if ch.is_ascii_alphabetic() => (&text[..index], &text[index..]),
        _ => (text, ""),
    };
    let count: u64 = digits.trim().parse().ok()?;
    match unit {
        "" | "s" => Some(count),
        "m" => count.checked_mul(60),
        "h" => count.checked_mul(3_600),
        "d" => count.checked_mul(86_400),
        _ => None,
    }
}
