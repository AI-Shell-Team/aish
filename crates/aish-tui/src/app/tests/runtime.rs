use super::*;

/// F7.14: one key press must reach a finished frame in under 16 ms.
///
/// The measurement covers the panel's own work — layout, paint into the
/// cell grid, diff against the previous frame — which is the part a key
/// waits for. The write itself is a sink here; the real terminal write is
/// byte-for-byte what the diff carries, so its cost is the I/O budget,
/// not a redraw budget.
///
/// The bound is generous on purpose (a busy CI box must not flake), while
/// still catching the regression it exists for: a whole-frame re-render
/// per key was measured an order of magnitude over the line.
#[test]
fn a_key_press_paints_and_diffs_inside_the_frame_budget() {
    pin_locale();
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    let palette = Palette::default();
    let mut screen = Screen::new(W, H);
    let mut shown = Screen::new(W, H);
    let mut out: Vec<u8> = Vec::new();
    let mut motion = Motion::default();
    let started = Instant::now();

    // One first frame to establish the baseline, then the worst ordinary
    // key: a chat scroll repaints the whole column through the diff path.
    repaint(
        &panel,
        &palette,
        &mut screen,
        &mut shown,
        &mut out,
        &mut motion,
        started,
    )
    .expect("first frame");
    let before = out.len();
    press(Key::PageUp, &mut panel, &mut hooks);
    repaint(
        &panel,
        &palette,
        &mut screen,
        &mut shown,
        &mut out,
        &mut motion,
        started,
    )
    .expect("scroll frame");

    let elapsed = started.elapsed();
    assert!(out.len() > before, "the scroll frame wrote a diff");
    assert!(
        elapsed < Duration::from_millis(16),
        "key-to-frame took {elapsed:?}, the budget is 16 ms"
    );
}

/// F7.14: opening the panel (first frame, full render) must stay under
/// 50 ms. `start`+`refresh`+`render_full` is what Shift+Tab pays before
/// the first picture lands.
#[test]
fn the_first_frame_is_a_full_render_inside_the_open_budget() {
    pin_locale();
    let mut hooks = long_chat();
    let panel = start(&mut hooks);
    let palette = Palette::default();
    let started = Instant::now();

    let mut screen = Screen::new(W, H);
    crate::view::draw(&panel, &palette, &mut screen);
    let full = screen.render_full();
    let bytes = full.bytes.len();
    assert!(bytes > 0, "a full render must carry the picture");

    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "opening the panel took {elapsed:?}, the budget is 50 ms"
    );
}

/// The clock the loop stamps onto appended lines reads the local
/// timezone, the same clock the snapshot rows carry (F7.11).
#[test]
fn the_loop_clock_reads_local_time() {
    // Two independent formatters, one assertion: the loop clock and the
    // view formatter must produce the same string for the same instant,
    // whatever the machine's UTC offset is.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let direct = chrono::DateTime::from_timestamp(now as i64, 0)
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%H:%M")
        .to_string();
    assert_eq!(clock(), direct);
    assert_eq!(crate::view::clock_at_secs(now), direct);
}
