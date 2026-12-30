use super::PendingInputs;

/// The lines go out in the order they were typed: a person who sent three
/// thoughts while the supervisor was thinking expects to be answered about
/// the first one first.
#[test]
fn queued_lines_leave_in_the_order_they_arrived() {
    let mut pending = PendingInputs::default();
    assert_eq!(pending.push("先备份"), Ok(1));
    assert_eq!(pending.push("再轮换"), Ok(2));
    assert_eq!(pending.push("最后验证"), Ok(3));
    assert_eq!(pending.pop().as_deref(), Some("先备份"));
    assert_eq!(pending.pop().as_deref(), Some("再轮换"));
    assert_eq!(pending.pop().as_deref(), Some("最后验证"));
    assert_eq!(pending.pop(), None);
    assert!(pending.is_empty());
}

/// A queue that grows without bound is a leak the person cannot see; the
/// cap is reported so the line can say why it was not taken.
#[test]
fn the_queue_refuses_past_its_cap() {
    let mut pending = PendingInputs::default();
    for n in 0..PendingInputs::CAP {
        assert_eq!(pending.push(&format!("line {n}")), Ok(n + 1));
    }
    assert_eq!(pending.push("one too many"), Err(PendingInputs::CAP));
    assert_eq!(pending.len(), PendingInputs::CAP, "nothing was dropped");
}

/// Blank input is not a queued thought, and it must not consume a slot.
#[test]
fn a_blank_line_is_not_queued() {
    let mut pending = PendingInputs::default();
    assert_eq!(pending.push("   \n\t "), Ok(0));
    assert!(pending.is_empty());
}
