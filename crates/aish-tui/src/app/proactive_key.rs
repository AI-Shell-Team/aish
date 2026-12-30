use crate::state::Panel;

use super::runtime::say;
use super::{AppHooks, Key};

/// The proactive panel's keys.
///
/// The panel always has one selected decision when the bounded log is
/// non-empty (newest by default), so `u`/`n`/`s`/`m`/`M` act on that row.
/// With no decisions every feedback key only explains itself and never calls
/// the shell: a reaction without a signal id has nothing to attach to.
pub(super) fn proactive_key<H: AppHooks>(key: Key, panel: &mut Panel, hooks: &mut H) {
    use crate::state::ProactiveFeedbackKind;
    match key {
        Key::Cancel | Key::Submit | Key::Help | Key::Char('q') | Key::OpenProactive => {
            panel.close_overlays();
        }
        Key::Up | Key::Char('k') => panel.step_proactive(-1),
        Key::Down | Key::Char('j') => panel.step_proactive(1),
        Key::PageUp => panel.step_proactive(-5),
        Key::PageDown => panel.step_proactive(5),
        Key::Char('u') => proactive_feedback(panel, hooks, ProactiveFeedbackKind::Useful),
        // `n` is translated to `Key::Deny` globally; in this overlay it is the
        // not-useful feedback key rather than a card denial.
        Key::Deny => proactive_feedback(panel, hooks, ProactiveFeedbackKind::NotUseful),
        Key::Char('s') => proactive_feedback(panel, hooks, ProactiveFeedbackKind::NotNow),
        Key::Char('m') => proactive_feedback(panel, hooks, ProactiveFeedbackKind::MuteCategory),
        Key::Char('M') => proactive_feedback(panel, hooks, ProactiveFeedbackKind::UnmuteCategory),
        _ => {}
    }
}

/// Send one feedback action for the selected proactive decision.
fn proactive_feedback<H: AppHooks>(
    panel: &mut Panel,
    hooks: &mut H,
    kind: crate::state::ProactiveFeedbackKind,
) {
    let Some(decision) = panel.selected_proactive() else {
        say(panel, &crate::text::proactive_no_decision_selected());
        return;
    };
    let signal = decision.signal_id.clone();
    let reply = hooks.proactive_feedback(&signal, kind);
    say(panel, &reply);
}
