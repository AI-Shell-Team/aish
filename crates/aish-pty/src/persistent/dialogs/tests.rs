use super::*;

#[test]
fn test_nested_confirm_buf_truncation_lands_on_char_boundary() {
    // Regression for issue #497: `String::split_off(len - 8KB)` panicked
    // when the cut index fell inside a multi-byte UTF-8 char.
    let run = |content: &str| -> (String, String) {
        let mut buf = content.to_string();
        let original = buf.clone();
        truncate_to_tail(&mut buf, 8 * 1024);
        (buf, original)
    };

    // Pure 3-byte chars: 8193 bytes => the old code cut at byte 1,
    // inside a char, and `split_off` panicked (issue #497).
    let content: String = "中".repeat(2731);
    let (kept, original) = run(&content);
    // No newline to snap to, so the walk may keep up to one extra char.
    assert!(kept.len() <= 8 * 1024 + 2);
    // The kept buffer must be an unmodified suffix of the original,
    // cut on a char boundary.
    assert!(original.ends_with(&kept));
    assert!(kept.chars().all(|c| c == '中'));

    // Mixed multi-byte lines: cut must snap to a line start so the
    // line-anchored scanner keeps seeing complete lines.
    let content: String = (0..500).map(|i| format!("{i:03} 中文内容行\n")).collect();
    let (kept, original) = run(&content);
    // Overshoot is bounded by one line (20 bytes in this fixture).
    assert!(kept.len() <= 8 * 1024 + 20);
    assert!(original.ends_with(&kept));
    // The head is a complete line, not a chopped half-line: it must
    // start with a line number, never a stray mid-line char.
    let head = kept.lines().next().unwrap();
    assert!(
        head.as_bytes()[0].is_ascii_digit(),
        "head is a half line: {head}"
    );

    // 2-byte chars with an odd byte prefix: the raw cut lands on the
    // continuation byte of an 'é' and must walk back one byte.
    let content = format!("{}{}x", "a".repeat(100), "é".repeat(4097));
    assert_eq!(content.len(), 8295);
    let (kept, original) = run(&content);
    assert!(kept.len() <= 8 * 1024 + 2);
    assert!(original.ends_with(&kept));
    assert!(kept.starts_with('é'));

    // ASCII-only content: cut is trivially aligned; exactly `max`
    // bytes survive.
    let content: String = (0..9000).map(|i| (b'a' + (i % 26) as u8) as char).collect();
    let (kept, original) = run(&content);
    assert_eq!(kept.len(), 8 * 1024);
    assert!(original.ends_with(&kept));

    // At or below the cap: buffer must be left untouched.
    let content = "x".repeat(8 * 1024);
    let (kept, original) = run(&content);
    assert_eq!(kept, original);

    // A giant single line must not balloon the buffer: the line-start
    // snap is capped, so the kept tail stays within max + 4KB even
    // when the remote emits a line far larger than the cap.
    let content = format!("{}x\n", "X".repeat(1024 * 1024));
    let (kept, original) = run(&content);
    assert!(kept.len() <= 8 * 1024 + 4 * 1024);
    assert!(original.ends_with(&kept));
    assert!(kept.ends_with("x\n"));

    // Same for a repeated-chunk stream of unterminated giant lines:
    // appending 8MB in one line still leaves a bounded buffer.
    let mut buf = String::new();
    for _ in 0..3 {
        buf.push_str(&"Y".repeat(4 * 1024 * 1024));
    }
    let original = buf.clone();
    truncate_to_tail(&mut buf, 8 * 1024);
    assert!(buf.len() <= 8 * 1024 + 4 * 1024);
    assert!(original.ends_with(&buf));
}
