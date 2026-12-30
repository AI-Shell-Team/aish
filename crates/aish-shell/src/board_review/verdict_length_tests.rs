use super::*;

/// A review's prose must not turn one verdict into a wall of CHAT.
///
/// Observed live: a single `复盘通过` line wrapped five rows, pushing the
/// round it described off screen.
#[test]
fn a_long_verdict_message_is_bounded_to_one_short_line() {
    let thesis = "报告已给出路径与结论，".repeat(40);
    let reply = ReviewReply {
        accept: true,
        reply: Reply {
            message: thesis,
            steps: Vec::new(),
            watches: Vec::new(),
            remember: Vec::new(),
            sessions: aish_supervisor::hub::SessionBatch::default(),
            schedule: None,
            unschedule: Vec::new(),
            unwatch: Vec::new(),
            refused: Vec::new(),
            ignored_deps: Vec::new(),
        },
        criteria: Vec::new(),
    };
    let event = ReviewEvent {
        key: "k".to_string(),
        kind: ReviewKind::Completed,
        ticket: "tk-1".to_string(),
        title: "do the thing".to_string(),
        goal: "do the thing".to_string(),
        thread: "th".to_string(),
        card: "did it".to_string(),
        card_truncated: false,
        acceptance: Vec::new(),
        generation: 0,
        at: 1,
        round: 1,
        max_rounds: 2,
    };
    let line = reply.verdict_line(&event, true);
    assert!(
        line.len() <= 300,
        "the verdict line must stay short, got {} bytes: {line}",
        line.len()
    );
    assert!(line.contains("复盘通过"), "{line}");
}
