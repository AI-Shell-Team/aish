use super::*;

fn at(clock: &str, task: &str) -> ModelSchedule {
    ModelSchedule {
        every: String::new(),
        at: clock.to_string(),
        kind: None,
        task: task.to_string(),
        acceptance: Vec::new(),
    }
}

/// A clock time is a one-shot: the request carries the instant and the
/// label, not a period.
#[test]
fn a_clock_time_becomes_a_one_shot() {
    let request = parse_schedule_request(
        &at("17:00", "在 /home/xzx/app/test 让 omp 分析有多少文件"),
        "创建定时任务，今天 17 点整，在 /home/xzx/app/test 让 omp 分析有多少文件",
    )
    .expect("a clock is an explicit one-shot");
    match request.cadence {
        Cadence::At { unix, label, .. } => {
            assert_eq!(label, "17:00");
            let at = chrono::DateTime::from_timestamp(unix as i64, 0)
                .expect("instant")
                .with_timezone(&chrono::Local);
            assert_eq!(at.format("%H:%M").to_string(), "17:00");
        }
        other => panic!("expected a one-shot: {other:?}"),
    }
}

/// Both shapes in one reply is ambiguous, and a model that sends both is
/// guessing: refuse rather than pick.
#[test]
fn a_period_and_a_clock_together_are_refused() {
    let both = ModelSchedule {
        every: "30m".to_string(),
        at: "17:00".to_string(),
        kind: None,
        task: "check".to_string(),
        acceptance: Vec::new(),
    };
    let error = parse_schedule_request(&both, "今天 17 点每 30 分钟检查一次")
        .expect_err("both is ambiguous");
    assert!(error.contains("both"), "{error}");
}

/// A clock without the person asking for one is the model inventing work.
#[test]
fn a_clock_the_person_did_not_name_is_refused() {
    let error = parse_schedule_request(&at("17:00", "check"), "check the CI")
        .expect_err("no clock in the request");
    assert!(error.contains("clock"), "{error}");
}

/// A time already past today means tomorrow: scheduling into the past
/// would fire the moment it is registered.
#[test]
fn a_clock_already_past_today_lands_tomorrow() {
    use chrono::TimeZone;
    let now = chrono::Local
        .with_ymd_and_hms(2026, 12, 7, 18, 30, 0)
        .single()
        .expect("a local noon");
    let (unix, today) = next_local_at("17:00", now).expect("resolves");
    assert!(!today, "17:00 is behind 18:30");
    let at = chrono::DateTime::from_timestamp(unix as i64, 0)
        .unwrap()
        .with_timezone(&chrono::Local);
    assert_eq!(at.format("%Y-%m-%d %H:%M").to_string(), "2026-12-08 17:00");
}

#[test]
fn a_clock_still_ahead_today_stays_today() {
    use chrono::TimeZone;
    let now = chrono::Local
        .with_ymd_and_hms(2026, 12, 7, 9, 0, 0)
        .single()
        .expect("a local morning");
    let (unix, today) = next_local_at("17:00", now).expect("resolves");
    assert!(today);
    let at = chrono::DateTime::from_timestamp(unix as i64, 0)
        .unwrap()
        .with_timezone(&chrono::Local);
    assert_eq!(at.format("%Y-%m-%d %H:%M").to_string(), "2026-12-07 17:00");
}
