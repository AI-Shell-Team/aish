use super::*;

#[test]
fn a_valid_notify_reply_parses() {
    let raw = r#"{
            "decision": "act",
            "depth": "notify",
            "rationale": "disk is above its line",
            "evidence": ["watch disk: 95% >= 90%"],
            "message": "disk is at 95%"
        }"#;
    let reply = parse_reply(raw).expect("parses");
    assert_eq!(reply.verdict, ProactiveVerdict::Act);
    assert_eq!(reply.depth, ProactiveDepth::Notify);
    assert_eq!(reply.message, "disk is at 95%");
}

#[test]
fn an_ask_reply_requires_task_and_acceptance() {
    let base = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "disk is filling",
            "evidence": ["watch disk: 95% >= 90%"]
        }"#;
    assert!(parse_reply(base).is_err());

    let raw = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "disk is filling",
            "evidence": ["watch disk: 95% >= 90%"],
            "task": "clean old build artifacts",
            "acceptance": ["disk usage is below 80%"]
        }"#;
    let reply = parse_reply(raw).expect("parses with task");
    assert_eq!(reply.task.as_deref(), Some("clean old build artifacts"));
    assert_eq!(reply.acceptance.len(), 1);
}

#[test]
fn a_proactive_reply_can_propose_a_watch_and_remember_focus() {
    let raw = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "api health probe is missing",
            "evidence": ["watch disk: 95% >= 90%"],
            "watch": {
                "spec": {"id":"api-http","name":"api http","kind":"command","command":"printf 200","limit":500},
                "why": "would catch a failing api endpoint"
            },
            "remember": [{"kind":"focus","text":"watch api health on prod host"}]
        }"#;
    let reply = parse_reply(raw).expect("parses watch proposal");
    let watch = reply.watch.expect("watch proposal");
    assert_eq!(watch.spec.id, "api-http");
    assert_eq!(reply.remember.len(), 1);
    assert_eq!(
        reply.remember[0].kind,
        aish_supervisor::memory::MemoryKind::Focus
    );
    let bad = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "x",
            "evidence": ["x"],
            "watch": {"spec":{"id":"x","name":"x","kind":"command","limit":1},"why":"x"}
        }"#;
    assert!(parse_reply(bad).is_err(), "command watch needs command");

    let command = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "verify directly",
            "evidence": ["timer: failed"],
            "command": "echo check-42"
        }"#;
    let reply = parse_reply(command).expect("command-only ask parses");
    assert_eq!(reply.command.as_deref(), Some("echo check-42"));
    assert!(reply.task.is_none());
    let too_long = format!(
        r#"{{"decision":"act","depth":"ask","rationale":"x","evidence":["x"],"command":"{}"}}"#,
        "x".repeat(aish_supervisor::watch::MAX_COMMAND_CHARS + 1)
    );
    assert!(parse_reply(&too_long).is_err());
    let mixed = r#"{
            "decision": "act",
            "depth": "ask",
            "rationale": "x",
            "evidence": ["x"],
            "command": "echo one",
            "task": "do another thing",
            "acceptance": ["done"]
        }"#;
    assert!(
        parse_reply(mixed).is_err(),
        "one proactive action at a time"
    );
    let shallow = r#"{
            "decision": "act",
            "depth": "notify",
            "rationale": "x",
            "evidence": ["x"],
            "command": "echo nope"
        }"#;
    assert!(
        parse_reply(shallow).is_err(),
        "command requires ask/act depth"
    );
}

#[test]
fn prose_and_out_of_range_values_are_rejected() {
    assert!(parse_reply("I think we should wait").is_err());
    let raw = r#"{
            "decision": "act",
            "depth": "notify",
            "rationale": "ok",
            "evidence": ["x"],
            "message": "ok",
            "next_check_at": -1
        }"#;
    assert!(parse_reply(raw).is_err());
}

#[test]
fn effective_policy_maps_config_and_autonomy() {
    let mut config = aish_config::SupervisorConfig::default();
    fail_quiet(&mut config, "UTC");
    let policy = effective_proactive_policy(&config);
    assert_eq!(policy.mode, ProactiveMode::Active);
    assert!(policy.category(ProactiveCategory::Watch).enabled);
    assert!(policy.slow_judge.enabled);
    assert_eq!(policy.quiet_hours.and_then(|q| q.offset_minutes), Some(0));

    config.autonomy = aish_config::SupervisorAutonomy::Off;
    let policy = effective_proactive_policy(&config);
    assert_eq!(policy.mode, ProactiveMode::Legacy);
    assert!(!policy.slow_judge.enabled);
}

#[test]
fn invalid_quiet_hours_fall_back_to_a_safe_window() {
    let mut config = aish_config::SupervisorConfig::default();
    fail_quiet(&mut config, "Not/AZone");
    let policy = proactive_policy_from_config(&config.proactive);
    let quiet = policy.quiet_hours.expect("quiet hours kept");
    assert_eq!(quiet.start_minute, 22 * 60);
    assert_eq!(quiet.end_minute, 8 * 60);
    assert_eq!(quiet.offset_minutes, None);
}

#[test]
fn bounded_append_never_splits_utf8_or_exceeds_limit() {
    let mut out = String::new();
    append_bounded(&mut out, &"é".repeat(100), 11);
    assert!(out.len() <= 11);
    assert!(out.is_char_boundary(out.len()));
}

#[test]
fn evidence_grounding_rejects_fabricated_readings() {
    let packet = "monitor disk = 95% (limit 90%)\nwatch disk (disk usage): 95% >= 90%";
    assert!(evidence_line_grounded("disk usage 95% >= 90%", packet));
    assert!(!evidence_line_grounded("disk usage 12%", packet));
    assert!(!evidence_line_grounded("disk is fine", packet));
    // A substring number must not borrow a larger reading's digits.
    assert!(!evidence_line_grounded("disk usage 5% >= 90%", packet));
    assert!(!evidence_line_grounded("disk usage has recovered", packet));
}

#[test]
fn proactive_commands_must_come_from_state_or_signal() {
    let command = "/tmp/httpd-watch/stop-httpd.sh --apply";
    let packet = format!(
            "Supervisor memory:\n- [focus] (person) watch:httpd-130-running trigger -> {command}\nSignal: watch httpd-130-running = 1 (limit 0.5)"
        );
    let mut reply = parse_reply(&format!(
            r#"{{"decision":"act","depth":"act","rationale":"user instruction matches the triggered watch","evidence":["watch httpd-130-running = 1 (limit 0.5)","watch:httpd-130-running trigger -> {command}"],"command":"{command}"}}"#
        ))
        .expect("valid act reply");
    assert!(validate_evidence_grounding(&reply, &packet, Some("httpd-130-running")).is_ok());

    reply.command = Some("rm -rf /tmp/httpd-watch".to_string());
    let error =
        validate_evidence_grounding(&reply, &packet, Some("httpd-130-running")).unwrap_err();
    assert!(error.contains("not grounded"), "{error}");

    // A command mentioned for a different watch is not a binding for this one.
    let other = format!(
            "Supervisor memory:\n- [focus] (person) watch:other-watch trigger -> {command}\nSignal: watch httpd-130-running = 1 (limit 0.5)"
        );
    let original = parse_reply(&format!(
            r#"{{"decision":"act","depth":"act","rationale":"x","evidence":["watch httpd-130-running = 1 (limit 0.5)"],"command":"{command}"}}"#
        ))
        .expect("valid act reply");
    assert!(validate_evidence_grounding(&original, &other, Some("httpd-130-running")).is_err());

    // A model-written (planner) binding never authorizes an action.
    let planner = format!(
            "Supervisor memory:\n- [focus] (planner) watch:httpd-130-running trigger -> {command}\nSignal: watch httpd-130-running = 1 (limit 0.5)"
        );
    assert!(validate_evidence_grounding(&original, &planner, Some("httpd-130-running")).is_err());

    // A shorter prefix or a quoted fragment of the bound command is not the bound command.
    let longer = command.replace(" --apply", " --apply --dry-run");
    let truncated = parse_reply(&format!(
            r#"{{"decision":"act","depth":"act","rationale":"x","evidence":["watch httpd-130-running = 1 (limit 0.5)"],"command":"{command}"}}"#
        ))
        .expect("valid act reply");
    let bound_longer = format!(
            "Supervisor memory:\n- [focus] (person) watch:httpd-130-running trigger -> {longer}\nSignal: watch httpd-130-running = 1 (limit 0.5)"
        );
    assert!(
        validate_evidence_grounding(&truncated, &bound_longer, Some("httpd-130-running")).is_err()
    );
}

#[test]
fn recent_decisions_omit_the_current_signal_and_queued_placeholders() {
    let entry =
        |seq: u64, signal_id: &str, reason: &str, outcome: ProactiveOutcome| ProactiveLogEntry {
            seq,
            signal_id: signal_id.to_string(),
            category: ProactiveCategory::Watch,
            decision: aish_supervisor::proactive::ProactiveDecision {
                signal_id: signal_id.to_string(),
                category: ProactiveCategory::Watch,
                verdict: ProactiveVerdict::Act,
                depth: ProactiveDepth::Notify,
                reason: reason.to_string(),
                evidence: Vec::new(),
                dedupe_key: "watch:disk".to_string(),
                suppressed_by: None,
                evaluated_at: 10,
                next_check_at: 0,
                expires_at: 0,
            },
            action: None,
            outcome,
            created_at: 10,
        };
    let log = vec![
        entry(
            1,
            "ps-old",
            "kept prior decision",
            ProactiveOutcome::Notice("n1".into()),
        ),
        entry(
            2,
            "ps-current",
            "current queued policy allows",
            ProactiveOutcome::Queued,
        ),
        entry(
            3,
            "ps-other-queued",
            "other queued placeholder",
            ProactiveOutcome::Queued,
        ),
    ];
    let text = recent_decisions_section(&log, "ps-current");
    assert!(text.contains("kept prior decision"), "{text}");
    assert!(!text.contains("current queued"), "{text}");
    assert!(!text.contains("other queued"), "{text}");
    assert!(!text.contains("Queued"), "{text}");
}

fn fail_quiet(config: &mut aish_config::SupervisorConfig, timezone: &str) {
    config.proactive.quiet_hours = Some(aish_config::SupervisorQuietHours {
        start: "22:00".to_string(),
        end: "08:00".to_string(),
        timezone: timezone.to_string(),
    });
}
