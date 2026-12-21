//! Phase 1 proactive supervisor behavior: shadow logging, legacy silence and
//! persistence round-trips.

use std::collections::BTreeMap;

use aish_supervisor::decision::{DecisionKind, NewDecision};
use aish_supervisor::domain::{Basis, Report, ReportState, Strength};
use aish_supervisor::proactive::{
    CategoryPolicy, ProactiveAction, ProactiveCategory, ProactiveDepth, ProactiveFeedbackKind,
    ProactiveMode, ProactiveOutcome, ProactivePolicy, ProactiveReply, ProactiveSignal,
    ProactiveState, ProactiveTicketRequest, ProactiveVerdict, SlowJudgePolicy,
};
use aish_supervisor::store::{Location, Store, TimerKind, TimerSpec};
use aish_supervisor::watch::{WatchBreach, WatchKind, WatchSpec};
use aish_supervisor::{ExplorePolicy, IntakeEffect, Persisted, Supervisor};

fn policy(mode: ProactiveMode) -> ProactivePolicy {
    let mut categories = BTreeMap::new();
    categories.insert(
        ProactiveCategory::Watch,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Notify,
            cooldown_secs: 60,
            hourly_cap: 4,
            daily_cap: 20,
            allow_auto_ticket: false,
        },
    );
    ProactivePolicy {
        mode,
        categories,
        quiet_hours: None,
        max_open_cards: 1,
        slow_judge: SlowJudgePolicy::default(),
        digest_window_secs: 0,
        digest_max_items: 8,
    }
}

fn breach() -> WatchBreach {
    WatchBreach {
        id: "disk".to_string(),
        name: "disk usage".to_string(),
        value: "95%".to_string(),
        limit: "90%".to_string(),
        above: true,
    }
}

#[test]
fn shadow_records_a_decision_without_any_side_effect() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(policy(ProactiveMode::Shadow));

    let decision = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100))
        .expect("shadow evaluates the signal");

    assert_eq!(
        decision.verdict,
        aish_supervisor::proactive::ProactiveVerdict::Act
    );
    assert_eq!(supervisor.proactive_log().len(), 1);
    assert!(supervisor.notices().is_empty(), "shadow posts no notice");
    assert!(supervisor.decisions().is_empty(), "shadow raises no card");
    assert!(
        supervisor.view().rows().is_empty(),
        "shadow opens no ticket"
    );
}

#[test]
fn legacy_mode_does_not_even_log() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(policy(ProactiveMode::Legacy));

    assert!(supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100))
        .is_none());
    assert!(supervisor.proactive_log().is_empty());
}

#[test]
fn proactive_log_survives_export_restore_and_store_round_trip() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(policy(ProactiveMode::Shadow));
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100));

    let exported = supervisor.export();
    assert_eq!(exported.proactive_log.len(), 1);
    let restored = Supervisor::from_persisted(exported.clone());
    assert_eq!(restored.proactive_log(), exported.proactive_log);

    let dir = tempfile::tempdir().unwrap();
    let store: Store = Location::File(dir.path().join("supervisor.db"))
        .open()
        .expect("store opens");
    store.save(&exported).expect("save proactive state");
    let loaded: Persisted = store.try_load().expect("reload");
    assert_eq!(loaded.proactive_log, exported.proactive_log);
    assert_eq!(loaded.proactive_state, exported.proactive_state);
    assert_eq!(
        loaded.proactive_state,
        ProactiveState {
            last_evaluated_at: 100,
            ..ProactiveState::default()
        }
    );
}

#[test]
fn active_watch_notifies_once_and_respects_cooldown() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(policy(ProactiveMode::Active));

    let first = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100))
        .expect("active evaluates");
    assert_eq!(first.verdict, ProactiveVerdict::Act);
    let notices = supervisor.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].text, "▲ disk usage 超过 95%，阈值 90%");
    assert_eq!(
        supervisor.proactive_log()[0].outcome,
        ProactiveOutcome::Notice("n-proactive-".to_string() + &first.signal_id)
    );

    // The same observation at the same time is idempotent.
    let again = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100))
        .expect("duplicate still evaluates");
    assert_eq!(
        again.suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::DuplicateSignal)
    );
    assert_eq!(supervisor.notices().len(), 1);

    // A different reading shares the dedupe key and waits out the cooldown.
    let changed = WatchBreach {
        value: "96%".to_string(),
        ..breach()
    };
    let cooled = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&changed, 120))
        .expect("cooldown still evaluates");
    assert_eq!(
        cooled.suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::Cooldown)
    );
    assert_eq!(supervisor.notices().len(), 1);

    // The same breach after the cooldown is a new occurrence and may notify.
    let after = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 200))
        .expect("post-cooldown evaluates");
    assert_eq!(after.verdict, ProactiveVerdict::Act);
    assert_eq!(supervisor.notices().len(), 2);
}

#[test]
fn active_explore_ask_creates_card_and_records_outcome() {
    let supervisor = Supervisor::new();
    let mut categories = BTreeMap::new();
    categories.insert(
        ProactiveCategory::Explore,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Ask,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: false,
        },
    );
    supervisor.set_proactive_policy(ProactivePolicy {
        mode: ProactiveMode::Active,
        categories,
        quiet_hours: None,
        max_open_cards: 1,
        slow_judge: SlowJudgePolicy::default(),
        digest_window_secs: 0,
        digest_max_items: 8,
    });

    let spec = WatchSpec::new("disk", "disk usage", WatchKind::Disk, "%", 90.0, true);
    supervisor.set_watch(vec![aish_supervisor::watch::WatchItem::define(
        &spec,
        aish_supervisor::watch::WatchOrigin::Default,
        0,
    )]);
    // Three consecutive readings in the approach band (>= 80, < 90).
    for (at, value) in [(10, 80.0), (20, 81.0), (30, 82.0)] {
        supervisor.apply_watch_samples(vec![aish_supervisor::watch::WatchItem::sample(
            &spec, value, at,
        )]);
    }
    let explore = ExplorePolicy {
        interval_secs: 0,
        recurrences: 3,
        ..Default::default()
    };

    let card = supervisor
        .explore(&explore, 40)
        .expect("active explore raises an ask card");
    assert_eq!(supervisor.decisions().len(), 1);
    assert_eq!(supervisor.decisions()[0].id, card);
    let log = supervisor.proactive_log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].outcome, ProactiveOutcome::Card(card));
}

#[test]
fn active_explore_depth_cap_suppresses_without_a_card() {
    let supervisor = Supervisor::new();
    let mut categories = BTreeMap::new();
    categories.insert(
        ProactiveCategory::Explore,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Notify,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: false,
        },
    );
    supervisor.set_proactive_policy(ProactivePolicy {
        mode: ProactiveMode::Active,
        categories,
        quiet_hours: None,
        max_open_cards: 1,
        slow_judge: SlowJudgePolicy::default(),
        digest_window_secs: 0,
        digest_max_items: 8,
    });

    let spec = WatchSpec::new("disk", "disk usage", WatchKind::Disk, "%", 90.0, true);
    supervisor.set_watch(vec![aish_supervisor::watch::WatchItem::define(
        &spec,
        aish_supervisor::watch::WatchOrigin::Default,
        0,
    )]);
    for (at, value) in [(10, 80.0), (20, 81.0), (30, 82.0)] {
        supervisor.apply_watch_samples(vec![aish_supervisor::watch::WatchItem::sample(
            &spec, value, at,
        )]);
    }
    let explore = ExplorePolicy {
        interval_secs: 0,
        recurrences: 3,
        ..Default::default()
    };

    assert!(supervisor.explore(&explore, 40).is_none());
    assert!(supervisor.decisions().is_empty());
    assert_eq!(
        supervisor.proactive_log()[0].decision.suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::DepthCap)
    );
}

fn act_policy() -> ProactivePolicy {
    let mut categories = BTreeMap::new();
    categories.insert(
        ProactiveCategory::Watch,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Act,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: true,
        },
    );
    ProactivePolicy {
        mode: ProactiveMode::Active,
        categories,
        quiet_hours: None,
        max_open_cards: 1,
        slow_judge: SlowJudgePolicy::default(),
        digest_window_secs: 0,
        digest_max_items: 8,
    }
}

fn ticket_request(signal: &str, depth: u8) -> ProactiveTicketRequest {
    ProactiveTicketRequest {
        signal_id: signal.to_string(),
        category: ProactiveCategory::Watch,
        subject: "disk".to_string(),
        task: "free up disk space".to_string(),
        acceptance: vec!["disk usage below 80%".to_string()],
        chain_depth: depth,
    }
}

#[test]
fn proactive_intake_creates_an_inferred_ticket_with_origin() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(act_policy());

    let first = supervisor.receive_proactive(&ticket_request("ps-1", 0));
    assert!(first.created());
    assert_eq!(first.tickets.len(), 1);
    let ticket = supervisor
        .export()
        .tickets
        .into_iter()
        .find(|ticket| ticket.id == first.tickets[0])
        .expect("ticket exported");
    assert_eq!(ticket.mandate.strength, Strength::Inferred);
    assert_eq!(ticket.mandate.basis, Basis::Proactive);
    assert!(!ticket.mandate.allows_breadth());
    let origin = ticket.origin.expect("proactive origin recorded");
    assert_eq!(origin.signal_id, "ps-1");
    assert_eq!(origin.chain_depth, 1);

    let duplicate = supervisor.receive_proactive(&ticket_request("ps-1", 0));
    assert!(!duplicate.created());
    assert_eq!(duplicate.effect, IntakeEffect::Duplicate);
    assert_eq!(duplicate.tickets, first.tickets);

    let deeper = supervisor.receive_proactive(&ticket_request("ps-2", 1));
    assert!(!deeper.created());
    assert_eq!(deeper.effect, IntakeEffect::Ignored);
}

#[test]
fn proactive_intake_is_blocked_by_policy_and_mode() {
    let request = ticket_request("ps-1", 0);
    let legacy = Supervisor::new();
    assert_eq!(
        legacy.receive_proactive(&request).effect,
        IntakeEffect::Ignored
    );

    let supervisor = Supervisor::new();
    let mut policy = act_policy();
    policy
        .categories
        .get_mut(&ProactiveCategory::Watch)
        .unwrap()
        .allow_auto_ticket = false;
    supervisor.set_proactive_policy(policy);
    assert_eq!(
        supervisor.receive_proactive(&request).effect,
        IntakeEffect::Ignored
    );
}

#[test]
fn approved_proactive_action_opens_a_ticket_and_denial_does_not() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(act_policy());

    let action = ProactiveAction::OpenTicket {
        signal_id: "ps-2".to_string(),
        category: ProactiveCategory::Watch,
        subject: "disk".to_string(),
        task: "clean cache".to_string(),
        acceptance: Vec::new(),
        chain_depth: 0,
        direct_command: false,
    };
    let id = supervisor.request_decision(NewDecision::proactive_action(action, "disk is full"));
    let card = supervisor.decision(&id).expect("card raised");
    assert_eq!(card.kind, DecisionKind::ProactiveAction);
    assert!(
        supervisor.export().tickets.is_empty(),
        "nothing runs before approval"
    );

    supervisor.decide(&id, true).expect("approved");
    let tickets = supervisor.export().tickets;
    assert_eq!(tickets.len(), 1, "approval opens the ticket");
    assert_eq!(tickets[0].mandate.basis, Basis::Proactive);
    assert_eq!(
        tickets[0].origin.as_ref().expect("origin").signal_id,
        "ps-2"
    );

    let denied_action = ProactiveAction::OpenTicket {
        signal_id: "ps-3".to_string(),
        category: ProactiveCategory::Watch,
        subject: "disk".to_string(),
        task: "delete old logs".to_string(),
        acceptance: Vec::new(),
        chain_depth: 0,
        direct_command: false,
    };
    let denied =
        supervisor.request_decision(NewDecision::proactive_action(denied_action, "disk is full"));
    supervisor.decide(&denied, false).expect("denied");
    assert_eq!(
        supervisor.export().tickets.len(),
        1,
        "denial has no side effect"
    );
}

#[test]
fn proactive_origin_survives_the_store_round_trip() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(act_policy());
    let outcome = supervisor.receive_proactive(&ticket_request("ps-store", 0));
    assert!(outcome.created());
    let id = outcome.tickets[0].clone();

    let dir = tempfile::tempdir().unwrap();
    let store: Store = Location::File(dir.path().join("supervisor.db"))
        .open()
        .expect("store opens");
    store.save(&supervisor.export()).expect("save");
    let loaded = store.try_load().expect("load");
    let ticket = loaded
        .tickets
        .into_iter()
        .find(|ticket| ticket.id == id)
        .expect("ticket restored");
    assert_eq!(ticket.mandate.basis, Basis::Proactive);
    assert_eq!(ticket.origin.expect("origin").signal_id, "ps-store");
}

fn slow_policy(max_depth: ProactiveDepth, allow_auto_ticket: bool) -> ProactivePolicy {
    let mut policy = act_policy();
    let category = policy
        .categories
        .get_mut(&ProactiveCategory::Watch)
        .unwrap();
    category.max_depth = max_depth;
    category.allow_auto_ticket = allow_auto_ticket;
    policy.slow_judge = SlowJudgePolicy {
        enabled: true,
        budget_per_hour: 2,
        temperature: 0.2,
        max_tokens: 4096,
    };
    policy
}

#[test]
fn slow_judge_queues_a_signal_and_applies_a_notify_reply() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(slow_policy(ProactiveDepth::Notify, false));

    let decision = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100))
        .expect("signal evaluated");
    assert_eq!(decision.verdict, ProactiveVerdict::Act);
    assert!(supervisor.notices().is_empty(), "queued, not acted yet");
    assert_eq!(
        supervisor.proactive_log()[0].outcome,
        ProactiveOutcome::Queued
    );
    assert_eq!(supervisor.proactive_state().pending_slow.len(), 1);

    let (signal, policy) = supervisor
        .begin_proactive_candidate()
        .expect("slow candidate is offered");
    assert!(policy.slow_judge.enabled);
    assert_eq!(signal.id, decision.signal_id);

    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Act,
        depth: ProactiveDepth::Notify,
        rationale: "disk is above its line".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: "disk is at 95%".to_string(),
        task: None,
        acceptance: Vec::new(),
        remember: Vec::new(),
        watch: None,
        command: None,
        next_check_at: 0,
        expires_at: 0,
    };
    let outcome = supervisor.apply_proactive_reply(&signal.id, &reply);
    assert!(matches!(outcome, ProactiveOutcome::Notice(_)));
    assert_eq!(supervisor.notices().len(), 1);
    assert_eq!(supervisor.notices()[0].text, "disk is at 95%");
    assert!(supervisor.proactive_state().pending_slow.is_empty());
    assert!(supervisor.begin_proactive_candidate().is_none());
}

#[test]
fn slow_judge_ask_creates_a_card_and_approval_opens_the_ticket() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(slow_policy(ProactiveDepth::Ask, false));

    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100));
    let (signal, _) = supervisor
        .begin_proactive_candidate()
        .expect("slow candidate");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Act,
        depth: ProactiveDepth::Ask,
        rationale: "disk is filling".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: String::new(),
        task: Some("clean old build artifacts".to_string()),
        acceptance: vec!["disk usage is below 80%".to_string()],
        remember: Vec::new(),
        watch: None,
        command: None,
        next_check_at: 0,
        expires_at: 0,
    };
    let outcome = supervisor.apply_proactive_reply(&signal.id, &reply);
    let ProactiveOutcome::Card(card_id) = outcome else {
        panic!("ask must raise a card: {outcome:?}");
    };
    assert_eq!(supervisor.decisions().len(), 1);
    assert!(supervisor.export().tickets.is_empty());

    supervisor.decide(&card_id, true).expect("approve card");
    let tickets = supervisor.export().tickets;
    assert_eq!(
        tickets.len(),
        1,
        "person approval opens the ticket even without allow_auto_ticket"
    );
    assert_eq!(tickets[0].mandate.basis, Basis::Proactive);
    assert_eq!(tickets[0].origin.as_ref().expect("origin").chain_depth, 1);
}

#[test]
fn slow_judge_watch_proposal_only_installs_after_approval() {
    use aish_supervisor::watch::WatchProposal;
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(slow_policy(ProactiveDepth::Ask, false));
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100));
    let (signal, _) = supervisor.begin_proactive_candidate().expect("candidate");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Act,
        depth: ProactiveDepth::Ask,
        rationale: "an api health monitor is missing".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: String::new(),
        task: None,
        acceptance: Vec::new(),
        remember: Vec::new(),
        watch: Some(WatchProposal {
            spec: WatchSpec::command("api-http", "api http", "printf 200", "", 500.0, true, 30),
            why: "would catch a failing endpoint".to_string(),
        }),
        command: None,
        next_check_at: 0,
        expires_at: 0,
    };
    let outcome = supervisor.apply_proactive_reply(&signal.id, &reply);
    let ProactiveOutcome::Card(card_id) = outcome else {
        panic!("watch proposal must create an approval card: {outcome:?}");
    };
    assert!(
        supervisor.watch_item("api-http").is_none(),
        "proposal must not install before consent"
    );
    supervisor
        .decide(&card_id, true)
        .expect("approve watch card");
    let item = supervisor.watch_item("api-http").expect("installed watch");
    assert_eq!(item.kind, WatchKind::Command);
    assert_eq!(item.command, "printf 200");
    assert_eq!(item.origin, aish_supervisor::watch::WatchOrigin::Proposed);
}

#[test]
fn slow_judge_command_action_requires_approval_then_queues_direct_ticket() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(slow_policy(ProactiveDepth::Ask, false));
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100));
    let (signal, _) = supervisor.begin_proactive_candidate().expect("candidate");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Act,
        depth: ProactiveDepth::Ask,
        rationale: "check free disk directly".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: String::new(),
        task: None,
        acceptance: Vec::new(),
        remember: Vec::new(),
        watch: None,
        command: Some("echo proactive-42".to_string()),
        next_check_at: 0,
        expires_at: 0,
    };
    let outcome = supervisor.apply_proactive_reply(&signal.id, &reply);
    let ProactiveOutcome::Card(card_id) = outcome else {
        panic!("command action must create an approval card: {outcome:?}");
    };
    assert!(
        supervisor.export().tickets.is_empty(),
        "no ticket before approval"
    );
    supervisor
        .decide(&card_id, true)
        .expect("approve command card");
    let tickets = supervisor.export().tickets;
    assert_eq!(tickets.len(), 1);
    let ticket_id = &tickets[0].id;
    assert_eq!(tickets[0].title, "echo proactive-42");
    assert_eq!(
        supervisor.direct_command(ticket_id).as_deref(),
        Some("echo proactive-42"),
        "the runtime must execute the command directly, not via aish-exec"
    );
}

#[test]
fn slow_judge_act_is_clamped_when_auto_ticket_is_disallowed() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(slow_policy(ProactiveDepth::Act, false));
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), 100));
    let (signal, _) = supervisor.begin_proactive_candidate().expect("candidate");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Act,
        depth: ProactiveDepth::Act,
        rationale: "disk is filling".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: String::new(),
        task: Some("clean old build artifacts".to_string()),
        acceptance: vec!["disk usage is below 80%".to_string()],
        remember: Vec::new(),
        watch: None,
        command: None,
        next_check_at: 0,
        expires_at: 0,
    };
    let outcome = supervisor.apply_proactive_reply(&signal.id, &reply);
    assert!(matches!(outcome, ProactiveOutcome::Card(_)));
    assert!(supervisor.export().tickets.is_empty(), "clamped to ask");
    assert_eq!(supervisor.decisions().len(), 1);
}

#[test]
fn slow_judge_budget_stops_queueing_after_the_hourly_limit() {
    let supervisor = Supervisor::new();
    let mut policy = slow_policy(ProactiveDepth::Notify, false);
    policy.slow_judge.budget_per_hour = 1;
    supervisor.set_proactive_policy(policy);

    let now = aish_supervisor::now_secs();
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now));
    let _ = supervisor.begin_proactive_candidate().expect("first call");
    // The candidate stays pending until applied; observe another signal in the
    // same hour for a different subject and verify the budget refuses it
    // before queueing. (A same-subject signal is a duplicate pending signal,
    // covered separately.)
    let mut second_breach = breach();
    second_breach.id = "mem".to_string();
    second_breach.name = "mem free".to_string();
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(
        &second_breach,
        now.saturating_add(10),
    ));
    let entries = supervisor.proactive_log();
    assert!(
        entries.iter().any(|entry| matches!(
            &entry.outcome,
            ProactiveOutcome::Refused(reason) if reason == "slow_judge_budget"
        )),
        "budget refusal is logged: {entries:?}"
    );
}

#[test]
fn a_pending_duplicate_signal_is_suppressed_before_the_slow_judge_budget() {
    let supervisor = Supervisor::new();
    let mut policy = slow_policy(ProactiveDepth::Notify, false);
    policy.slow_judge.budget_per_hour = 3;
    supervisor.set_proactive_policy(policy);

    let now = aish_supervisor::now_secs();
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now));
    let _ = supervisor.begin_proactive_candidate().expect("first call");
    let mut repeat = breach();
    repeat.value = "96%".to_string();
    let second = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&repeat, now + 5))
        .expect("a new crossing evaluates");
    assert_eq!(
        second.suppressed_by, None,
        "a new crossing with a new signal id is not a duplicate of the old one"
    );
    assert_eq!(
        supervisor.proactive_state().pending_slow.len(),
        2,
        "each distinct signal keeps its own slow-judge candidate"
    );
    assert!(
        !supervisor
            .proactive_log()
            .iter()
            .any(|entry| matches!(&entry.outcome, ProactiveOutcome::Refused(_))),
        "a new crossing within budget must not be refused: {:?}",
        supervisor.proactive_log()
    );
}

#[test]
fn feedback_snoozes_and_mutes_the_category() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(policy(ProactiveMode::Active));
    let now = aish_supervisor::now_secs();
    let first = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now))
        .expect("first signal");
    assert_eq!(supervisor.notices().len(), 1);
    let signal_id = first.signal_id.clone();

    supervisor
        .record_proactive_feedback(&signal_id, ProactiveFeedbackKind::NotNow)
        .expect("feedback recorded");
    let mut changed = breach();
    changed.value = "96%".to_string();
    let snoozed = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&changed, now + 1))
        .expect("second signal");
    assert_eq!(
        snoozed.suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::Snoozed)
    );

    supervisor
        .record_proactive_feedback(&signal_id, ProactiveFeedbackKind::MuteCategory)
        .expect("mute recorded");
    changed.value = "97%".to_string();
    let muted = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&changed, now + 2))
        .expect("third signal");
    assert_eq!(
        muted.suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::CategoryMuted)
    );
    assert_eq!(supervisor.proactive_feedback().len(), 2);

    supervisor
        .record_proactive_feedback(&signal_id, ProactiveFeedbackKind::UnmuteCategory)
        .expect("unmute recorded");
    changed.value = "98%".to_string();
    let cooldown = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&changed, now + 3))
        .expect("fourth signal");
    assert_eq!(
        cooldown.suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::Cooldown)
    );
}

#[test]
fn not_useful_feedback_stretches_the_category_cooldown() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(policy(ProactiveMode::Active));
    let now = aish_supervisor::now_secs();
    let first = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now))
        .expect("first signal");
    supervisor
        .record_proactive_feedback(&first.signal_id, ProactiveFeedbackKind::NotUseful)
        .expect("feedback recorded");

    let mut changed = breach();
    changed.value = "99%".to_string();
    let stretched = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&changed, now + 90))
        .expect("second signal");
    assert_eq!(
        stretched.suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::Cooldown),
        "one not_useful doubles the 60s cooldown to 120s"
    );
}

#[test]
fn digest_batches_notices_until_window_or_capacity() {
    let supervisor = Supervisor::new();
    let mut p = policy(ProactiveMode::Active);
    p.categories
        .get_mut(&ProactiveCategory::Watch)
        .unwrap()
        .cooldown_secs = 0;
    p.digest_window_secs = 60;
    p.digest_max_items = 2;
    supervisor.set_proactive_policy(p);

    let now = aish_supervisor::now_secs();
    let first = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now))
        .expect("first signal");
    assert_eq!(
        supervisor.proactive_log()[0].outcome,
        ProactiveOutcome::Digest
    );
    assert!(supervisor.notices().is_empty());
    assert_eq!(supervisor.proactive_state().pending_digest.len(), 1);
    assert!(supervisor.flush_proactive_digest(now + 1).is_none());

    let mut changed = breach();
    changed.value = "96%".to_string();
    supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&changed, now + 2))
        .expect("second signal");
    assert_eq!(supervisor.proactive_state().pending_digest.len(), 2);
    let id = supervisor
        .flush_proactive_digest(now + 3)
        .expect("capacity forces a flush");
    assert!(id.starts_with("n-proactive-digest-"));
    let notices = supervisor.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].text.contains("主动摘要（2 条）"));
    assert!(notices[0].text.contains("disk usage"));
    assert!(supervisor.proactive_state().pending_digest.is_empty());
    let _ = first;
}

#[test]
fn internal_followup_refires_a_signal_once_when_due() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(policy(ProactiveMode::Active));
    let now = aish_supervisor::now_secs();
    let spec = WatchSpec::new("disk", "disk usage", WatchKind::Disk, "%", 90.0, true);
    supervisor.set_watch(vec![aish_supervisor::watch::WatchItem::define(
        &spec,
        aish_supervisor::watch::WatchOrigin::Default,
        0,
    )]);
    supervisor.apply_watch_samples(vec![aish_supervisor::watch::WatchItem::sample(
        &spec, 95.0, now,
    )]);
    let signal = ProactiveSignal::watch_breach(&breach(), now);
    let due = now + 60;
    let id = supervisor
        .schedule_proactive_followup(signal.clone(), due, 0, 1, 0)
        .expect("followup scheduled");
    assert!(id.starts_with("pf-"));
    assert_eq!(supervisor.proactive_state().followups.len(), 1);
    assert_eq!(supervisor.fire_due_followups(now + 30), 0);
    assert_eq!(supervisor.fire_due_followups(due + 1), 1);
    assert!(supervisor.proactive_state().followups.is_empty());
    assert_eq!(supervisor.proactive_log().len(), 1);
    assert_eq!(supervisor.proactive_log()[0].decision.evaluated_at, due + 1);
    assert_eq!(supervisor.notices().len(), 1);

    assert!(supervisor
        .schedule_proactive_followup(signal.clone(), now + 10_000, 0, 1, 0)
        .is_err());
    assert!(supervisor
        .schedule_proactive_followup(signal, now - 1, 0, 1, 0)
        .is_err());
}

#[test]
fn a_wait_reply_schedules_one_recheck() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(slow_policy(ProactiveDepth::Notify, false));
    let now = aish_supervisor::now_secs();
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now));
    let (signal, _) = supervisor.begin_proactive_candidate().expect("candidate");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Wait,
        depth: ProactiveDepth::Observe,
        rationale: "still early".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: String::new(),
        task: None,
        acceptance: Vec::new(),
        remember: Vec::new(),
        watch: None,
        command: None,
        next_check_at: now + 120,
        expires_at: 0,
    };
    let outcome = supervisor.apply_proactive_reply(&signal.id, &reply);
    assert_eq!(outcome, ProactiveOutcome::Logged);
    assert_eq!(supervisor.proactive_state().followups.len(), 1);
}

#[test]
fn slow_judge_reply_uses_canonical_dedupe_key() {
    let supervisor = Supervisor::new();
    let mut policy = slow_policy(ProactiveDepth::Notify, false);
    policy
        .categories
        .get_mut(&ProactiveCategory::Watch)
        .unwrap()
        .cooldown_secs = 60;
    supervisor.set_proactive_policy(policy);
    let now = aish_supervisor::now_secs();
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now));
    let (signal, _) = supervisor.begin_proactive_candidate().expect("candidate");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Act,
        depth: ProactiveDepth::Notify,
        rationale: "disk is above its line".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: "disk is at 95%".to_string(),
        task: None,
        acceptance: Vec::new(),
        remember: Vec::new(),
        watch: None,
        command: None,
        next_check_at: 0,
        expires_at: 0,
    };
    assert!(matches!(
        supervisor.apply_proactive_reply(&signal.id, &reply),
        ProactiveOutcome::Notice(_)
    ));
    let log = supervisor.proactive_log();
    assert_eq!(log.last().unwrap().decision.dedupe_key, "watch:disk");

    let mut changed = breach();
    changed.value = "96%".to_string();
    let second = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&changed, now + 1))
        .expect("evaluates");
    assert_eq!(
        second.suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::Cooldown)
    );
    assert_eq!(supervisor.notices().len(), 1);
}

#[test]
fn a_muted_category_suppresses_a_queued_slow_judge_reply() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(slow_policy(ProactiveDepth::Notify, false));
    let now = aish_supervisor::now_secs();
    let decision = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now))
        .expect("evaluates");
    let (signal, _) = supervisor.begin_proactive_candidate().expect("candidate");
    supervisor
        .record_proactive_feedback(&decision.signal_id, ProactiveFeedbackKind::MuteCategory)
        .expect("mute recorded");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Act,
        depth: ProactiveDepth::Notify,
        rationale: "disk is above its line".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: "disk is at 95%".to_string(),
        task: None,
        acceptance: Vec::new(),
        remember: Vec::new(),
        watch: None,
        command: None,
        next_check_at: 0,
        expires_at: 0,
    };
    let outcome = supervisor.apply_proactive_reply(&signal.id, &reply);
    assert_eq!(outcome, ProactiveOutcome::Logged);
    assert!(supervisor.notices().is_empty());
    assert_eq!(
        supervisor
            .proactive_log()
            .last()
            .unwrap()
            .decision
            .suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::CategoryMuted)
    );
}

#[test]
fn an_expired_slow_judge_reply_does_not_act() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(slow_policy(ProactiveDepth::Notify, false));
    let now = aish_supervisor::now_secs();
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now));
    let (signal, _) = supervisor.begin_proactive_candidate().expect("candidate");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Act,
        depth: ProactiveDepth::Notify,
        rationale: "disk is above its line".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: "disk is at 95%".to_string(),
        task: None,
        acceptance: Vec::new(),
        remember: Vec::new(),
        watch: None,
        command: None,
        next_check_at: 0,
        expires_at: now.saturating_sub(1),
    };
    let outcome = supervisor.apply_proactive_reply(&signal.id, &reply);
    assert_eq!(outcome, ProactiveOutcome::Refused("expired".to_string()));
    assert!(supervisor.notices().is_empty());
}

#[test]
fn observe_only_review_signals_do_not_consume_slow_judge_budget() {
    let supervisor = Supervisor::new();
    let mut policy = slow_policy(ProactiveDepth::Notify, false);
    policy.categories.insert(
        ProactiveCategory::Review,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Observe,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: false,
        },
    );
    supervisor.set_proactive_policy(policy);
    let now = aish_supervisor::now_secs();
    supervisor.observe_proactive_signal(ProactiveSignal::review_verdict(
        "tk-1", "accepted", true, now,
    ));
    assert!(supervisor.proactive_state().pending_slow.is_empty());
    assert!(supervisor.begin_proactive_candidate().is_none());
    assert_eq!(
        supervisor.proactive_log().last().unwrap().outcome,
        ProactiveOutcome::Logged
    );
}

#[test]
fn explore_with_slow_judge_enabled_still_raises_a_proposed_watch_card() {
    let supervisor = Supervisor::new();
    let mut policy = slow_policy(ProactiveDepth::Ask, false);
    policy.categories.insert(
        ProactiveCategory::Explore,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Ask,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: false,
        },
    );
    supervisor.set_proactive_policy(policy);
    let spec = WatchSpec::new("disk", "disk usage", WatchKind::Disk, "%", 90.0, true);
    supervisor.set_watch(vec![aish_supervisor::watch::WatchItem::define(
        &spec,
        aish_supervisor::watch::WatchOrigin::Default,
        0,
    )]);
    for (at, value) in [(10, 80.0), (20, 81.0), (30, 82.0)] {
        supervisor.apply_watch_samples(vec![aish_supervisor::watch::WatchItem::sample(
            &spec, value, at,
        )]);
    }
    let explore = ExplorePolicy {
        interval_secs: 0,
        recurrences: 3,
        ..Default::default()
    };
    let card = supervisor
        .explore(&explore, 40)
        .expect("active explore raises a card even with slow judge enabled");
    assert_eq!(supervisor.decisions().len(), 1);
    assert_eq!(supervisor.decisions()[0].id, card);
    assert!(supervisor.proactive_state().pending_slow.is_empty());
    assert_eq!(
        supervisor.proactive_log().last().unwrap().outcome,
        ProactiveOutcome::Card(card)
    );
}

#[test]
fn timer_notify_path_posts_a_notice_with_slow_judge_disabled() {
    let supervisor = Supervisor::new();
    let mut policy = policy(ProactiveMode::Active);
    policy.categories.insert(
        ProactiveCategory::Timer,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Notify,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: false,
        },
    );
    supervisor.set_proactive_policy(policy);
    let now = aish_supervisor::now_secs();
    let health = aish_supervisor::store::TimerHealth {
        failures: 1,
        muted: false,
    };
    let decision = supervisor
        .observe_proactive_signal(ProactiveSignal::timer_health(
            "timer-1",
            "nightly backup",
            &health,
            now,
        ))
        .expect("evaluates");
    assert_eq!(decision.verdict, ProactiveVerdict::Act);
    assert!(
        decision
            .evidence
            .iter()
            .any(|line| line.contains("nightly backup") && line.contains("failures=1")),
        "the timer evidence must name the scheduled task: {:?}",
        decision.evidence
    );
    let notices = supervisor.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].text.contains("定时任务"));
    assert!(
        notices[0].text.contains("nightly backup"),
        "the fallback notice must name the scheduled task: {}",
        notices[0].text
    );
}

#[test]
fn a_failed_timer_turn_queues_slow_judge_with_its_task() {
    let supervisor = Supervisor::new();
    let mut p = policy(ProactiveMode::Active);
    p.categories.insert(
        ProactiveCategory::Timer,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Notify,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: false,
        },
    );
    p.slow_judge = SlowJudgePolicy {
        enabled: true,
        ..Default::default()
    };
    supervisor.set_proactive_policy(p);
    supervisor.schedule(TimerSpec {
        id: "tm-backup".to_string(),
        task: "run nightly backup".to_string(),
        every_seconds: 60,
        thread: "th-backup".to_string(),
        next_due: 60,
        kind: TimerKind::Goal,
        once: false,
        acceptance: Vec::new(),
    });
    assert_eq!(supervisor.fire_due_timers(60), 1);
    let id = supervisor.view().rows()[0].id.clone();
    supervisor
        .report(
            &id,
            Report {
                state: ReportState::Failed,
                summary: "backup failed".to_string(),
                question: None,
                reviewed: true,
            },
        )
        .expect("report");
    supervisor.record_timer_outcome(&id);
    let pending = supervisor.proactive_state().pending_slow;
    assert_eq!(pending.len(), 1, "a failed timer turn waits for slow judge");
    let evidence = pending[0].evidence.summary();
    assert!(
        evidence
            .iter()
            .any(|line| line.contains("run nightly backup") && line.contains("failures=1")),
        "slow-judge evidence must carry the task and failure count: {evidence:?}"
    );
    let (signal, _) = supervisor
        .begin_proactive_candidate()
        .expect("slow judge candidate");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Act,
        depth: ProactiveDepth::Notify,
        rationale: "the scheduled backup failed".to_string(),
        evidence,
        message: "nightly backup failed".to_string(),
        task: None,
        acceptance: Vec::new(),
        remember: Vec::new(),
        watch: None,
        command: None,
        next_check_at: 0,
        expires_at: 0,
    };
    assert!(matches!(
        supervisor.apply_proactive_reply(&signal.id, &reply),
        ProactiveOutcome::Notice(_)
    ));
    assert!(supervisor
        .notices()
        .iter()
        .any(|notice| notice.text == "nightly backup failed"));
}

#[test]
fn a_recovered_watch_drops_its_pending_followup() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(policy(ProactiveMode::Active));
    let now = aish_supervisor::now_secs();
    let spec = WatchSpec::new("disk", "disk usage", WatchKind::Disk, "%", 90.0, true);
    supervisor.set_watch(vec![aish_supervisor::watch::WatchItem::define(
        &spec,
        aish_supervisor::watch::WatchOrigin::Default,
        0,
    )]);
    supervisor.apply_watch_samples(vec![aish_supervisor::watch::WatchItem::sample(
        &spec, 95.0, now,
    )]);
    let signal = ProactiveSignal::watch_breach(&breach(), now);
    supervisor
        .schedule_proactive_followup(signal, now + 60, 0, 1, 0)
        .expect("followup scheduled");
    supervisor.apply_watch_samples(vec![aish_supervisor::watch::WatchItem::sample(
        &spec,
        40.0,
        now + 1,
    )]);
    assert_eq!(supervisor.fire_due_followups(now + 61), 0);
    assert!(supervisor.notices().is_empty());
}

#[test]
fn wait_replies_cannot_rearm_followups_forever() {
    let supervisor = Supervisor::new();
    let mut policy = slow_policy(ProactiveDepth::Notify, false);
    policy.slow_judge.budget_per_hour = 10;
    supervisor.set_proactive_policy(policy);
    for i in 0..4 {
        let now = aish_supervisor::now_secs();
        let mut changed = breach();
        changed.value = format!("9{i}%");
        supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&changed, now));
        let (signal, _) = supervisor
            .begin_proactive_candidate()
            .expect("candidate available");
        let reply = ProactiveReply {
            verdict: ProactiveVerdict::Wait,
            depth: ProactiveDepth::Observe,
            rationale: "still early".to_string(),
            evidence: vec!["watch disk: 95% >= 90%".to_string()],
            message: String::new(),
            task: None,
            acceptance: Vec::new(),
            remember: Vec::new(),
            watch: None,
            command: None,
            next_check_at: now + 60,
            expires_at: 0,
        };
        supervisor.apply_proactive_reply(&signal.id, &reply);
    }
    assert_eq!(
        supervisor
            .proactive_state()
            .followup_counts
            .get("watch:disk"),
        Some(&aish_supervisor::proactive::PROACTIVE_FOLLOWUP_MAX_CHECKS)
    );
    assert_eq!(
        supervisor.proactive_state().followups.len(),
        aish_supervisor::proactive::PROACTIVE_FOLLOWUP_MAX_CHECKS as usize
    );
}

#[test]
fn wait_next_check_at_is_clamped_to_the_followup_limit() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(slow_policy(ProactiveDepth::Notify, false));
    let now = aish_supervisor::now_secs();
    supervisor.observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now));
    let (signal, _) = supervisor.begin_proactive_candidate().expect("candidate");
    let reply = ProactiveReply {
        verdict: ProactiveVerdict::Wait,
        depth: ProactiveDepth::Observe,
        rationale: "far future".to_string(),
        evidence: vec!["watch disk: 95% >= 90%".to_string()],
        message: String::new(),
        task: None,
        acceptance: Vec::new(),
        remember: Vec::new(),
        watch: None,
        command: None,
        next_check_at: now + 10_000,
        expires_at: 0,
    };
    supervisor.apply_proactive_reply(&signal.id, &reply);
    let followups = supervisor.proactive_state().followups;
    assert_eq!(followups.len(), 1);
    assert!(
        followups[0].due_at
            <= now + aish_supervisor::proactive::PROACTIVE_FOLLOWUP_MAX_DELAY_SECS + 2
    );
}

#[test]
fn an_open_proactive_ticket_suppresses_a_later_ask_signal() {
    let supervisor = Supervisor::new();
    supervisor.set_proactive_policy(act_policy());
    assert!(supervisor
        .receive_proactive(&ticket_request("ps-open", 0))
        .created());

    let mut policy = act_policy();
    policy.categories.clear();
    policy.categories.insert(
        ProactiveCategory::Explore,
        CategoryPolicy {
            enabled: true,
            max_depth: ProactiveDepth::Ask,
            cooldown_secs: 0,
            hourly_cap: 10,
            daily_cap: 10,
            allow_auto_ticket: false,
        },
    );
    supervisor.set_proactive_policy(policy);
    let now = aish_supervisor::now_secs();
    let decision = supervisor
        .observe_proactive_signal(ProactiveSignal::explore_candidate(
            "disk",
            "disk usage",
            "disk",
            86.0,
            "approaching the line",
            now,
        ))
        .expect("evaluates");
    assert_eq!(
        decision.suppressed_by,
        Some(aish_supervisor::proactive::SuppressionReason::OpenTicket)
    );
}

#[test]
fn digest_flush_drops_items_whose_category_was_muted() {
    let supervisor = Supervisor::new();
    let mut policy = policy(ProactiveMode::Active);
    policy
        .categories
        .get_mut(&ProactiveCategory::Watch)
        .unwrap()
        .cooldown_secs = 0;
    policy.digest_window_secs = 60;
    policy.digest_max_items = 8;
    supervisor.set_proactive_policy(policy);
    let now = aish_supervisor::now_secs();
    let decision = supervisor
        .observe_proactive_signal(ProactiveSignal::watch_breach(&breach(), now))
        .expect("evaluates");
    supervisor
        .record_proactive_feedback(&decision.signal_id, ProactiveFeedbackKind::MuteCategory)
        .expect("mute recorded");
    assert!(supervisor.flush_proactive_digest(now + 61).is_none());
    assert!(supervisor.notices().is_empty());
    assert!(supervisor.proactive_state().pending_digest.is_empty());
}
