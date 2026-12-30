use super::ENTRY_ROWS;
use crate::state::{SessionRow, SessionState};

/// Whether `row` passes the filter: case-insensitive substring over the three
/// columns a person can recognise an agent by.
pub(super) fn matches(row: &SessionRow, filter: &str) -> bool {
    let needle = filter.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    [row.id.as_str(), row.backend.as_str(), row.task.as_str()]
        .iter()
        .any(|field| field.to_lowercase().contains(&needle))
}

/// One entry's row height: identity, plus a tool row when it has calls.
pub fn entry_rows(row: &SessionRow) -> u16 {
    if row.tools.is_empty() {
        1
    } else {
        ENTRY_ROWS
    }
}

/// A window over the roster, chosen by accumulated height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pick {
    /// First visible entry.
    pub start: usize,
    /// How many entries are visible.
    pub shown: usize,
    /// Entries hidden above the window.
    pub before: usize,
    /// Entries hidden below the window.
    pub after: usize,
}

/// Choose the visible slice around `selected`, never splitting an entry.
///
/// The window grows from the selection outwards (down first, so the cursor
/// keeps the rows after it), then shrinks until the slice plus its two `… N
/// more` markers fit the budget. The markers cost a row each, which is why
/// this cannot be a plain `skip`/`take`.
pub fn window(needs: &[u16], budget: usize, selected: Option<usize>) -> Pick {
    let total = needs.len();
    let height = |range: std::ops::Range<usize>| -> usize {
        range
            .filter_map(|index| needs.get(index))
            .map(|rows| usize::from(*rows))
            .sum()
    };
    if total == 0 || budget == 0 {
        return Pick {
            start: 0,
            shown: 0,
            before: 0,
            after: total,
        };
    }
    let selected = selected.unwrap_or(0).min(total - 1);
    let mut start = selected;
    let mut end = selected + 1;
    let mut used = height(start..end);
    while end < total && used + usize::from(needs[end]) <= budget {
        used += usize::from(needs[end]);
        end += 1;
    }
    while start > 0 && used + usize::from(needs[start - 1]) <= budget {
        used += usize::from(needs[start - 1]);
        start -= 1;
    }
    loop {
        let before = start;
        let after = total - end;
        let used = height(start..end);
        let markers = usize::from(before > 0) + usize::from(after > 0);
        if used + markers <= budget {
            break;
        }
        if end > selected + 1 {
            end -= 1;
        } else if start < selected {
            start += 1;
        } else {
            break;
        }
    }
    Pick {
        start,
        shown: end - start,
        before: start,
        after: total - end,
    }
}

/// The lifecycle glyph for a roster row (§2.1: `✓ ▶ ○ ✗`).
pub fn state_glyph(state: SessionState) -> char {
    match state {
        SessionState::Running => '▶',
        // Every "a person is needed" state shares one glyph: the roster's left
        // column is about who to look at, and the label beside it says which
        // act each one wants.
        SessionState::Waiting | SessionState::Answer | SessionState::Review => '◆',
        // Alive and reachable, so it reads as live rather than parked: nothing
        // is owed, and the next move is the person's own.
        SessionState::Listening => '▶',
        SessionState::Idle => '○',
        SessionState::Done => '✓',
        SessionState::Failed => '✗',
    }
}

/// Whether `r` can revive this agent.
///
/// Mirrors `aish_supervisor::hub::SessionLifecycle::can_resume`: a running turn
/// is already happening and a waiting one is parked on a question that a silent
/// restart would throw away. The hub refuses locally so the reason is shown
/// without a round trip.
pub fn can_revive(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Idle | SessionState::Done | SessionState::Failed
    )
}

/// Whether `x` can stop this agent.
pub fn can_stop(state: SessionState) -> bool {
    state.active()
}

/// What a delete asks, in the words the confirmation row shows.
///
/// A stop's line and a resume can undo it; this one has to say the session is
/// gone for good, because that is the only difference the person is being asked
/// to weigh. Every lifecycle can be deleted — a running turn is cancelled
/// first — so there is no `can_delete` to check.
pub fn delete_question(id: &str) -> String {
    crate::text::confirm_delete(id)
}

/// Why `r` is refused, for the line the hub writes back.
pub fn revive_refusal(state: SessionState) -> &'static str {
    match state {
        SessionState::Running => "正在运行，无需恢复",
        SessionState::Waiting => "正等你审批，恢复会撤掉这次审批",
        SessionState::Answer => "正等你回答，恢复会丢掉这个问题",
        SessionState::Review => "已完成待验收，恢复会撤掉这张结果卡",
        _ => "",
    }
}

/// Why `x` is refused.
pub fn stop_refusal(state: SessionState) -> &'static str {
    if state.active() {
        ""
    } else {
        "已结束，无需停止"
    }
}
