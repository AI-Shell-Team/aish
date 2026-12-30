/// How much of an unparsed line is kept for display.
///
/// A progress line or an answer is a few hundred characters; a megabyte of raw
/// bytes is a truncated JSON event, not something a person reads. The cap is on
/// characters rather than bytes so a CJK line is not cut mid-sequence.
pub(crate) const MAX_RAW_LINE_CHARS: usize = 2000;

/// Cut `text` to at most `max` characters, marking the cut.
pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}…")
}

/// Reduce a captured stream to the text the operator would have seen.
///
/// These tools believe they are writing to a terminal: they colour their output,
/// redraw progress lines with `\r`, and erase those lines with `ESC[K`. A naive
/// "delete every escape and every `\r`" mangles the result — it keeps the stale
/// text a redraw was meant to replace. So the few sequences with a visible
/// effect are simulated on a line buffer instead: `\r` returns to column 0,
/// `ESC[K` clears from the cursor to the end of the line.
pub fn clean(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    // Where the next character goes. Kept equal to `line.chars().count()`
    // unless a `\r` moved it back.
    let mut cursor = 0usize;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    let mut final_byte = None;
                    for inner in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&inner) {
                            final_byte = Some(inner);
                            break;
                        }
                        params.push(inner);
                    }
                    // `ESC[K`, `ESC[0K`, `ESC[2K`: erase from the cursor on.
                    if final_byte == Some('K') && matches!(params.trim_start_matches('0'), "" | "2")
                    {
                        let keep: String = line.chars().take(cursor).collect();
                        line = keep;
                    }
                }
                // OSC: a title or hyperlink, terminated by BEL or ST.
                Some(']') => {
                    while let Some(inner) = chars.next() {
                        if inner == '\x07' {
                            break;
                        }
                        if inner == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                // Any other two-byte escape carries no text.
                Some(_) | None => {}
            },
            '\r' => cursor = 0,
            '\n' => {
                lines.push(std::mem::take(&mut line));
                cursor = 0;
            }
            _ => {
                let mut collected: Vec<char> = line.chars().collect();
                if cursor < collected.len() {
                    collected[cursor] = ch;
                } else {
                    while collected.len() < cursor {
                        collected.push(' ');
                    }
                    collected.push(ch);
                }
                cursor += 1;
                line = collected.into_iter().collect();
            }
        }
    }
    lines.push(line);
    lines
        .into_iter()
        .map(|one| one.trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// The lines of a failed run that explain the failure.
///
/// Tools like `codex` echo `user <prompt>` and then a warning or an error. The
/// prompt echo is dropped (the person already knows what they asked), warnings
/// are dropped (they are about model metadata, not about this run), and the
/// remaining lines are joined. Empty when nothing explains it, which the
/// caller shows as a bare exit code.
pub fn diagnostic(text: &str, prompt: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("user ") && line.contains(prompt.trim()) {
            continue;
        }
        if lower.starts_with("warning:") {
            continue;
        }
        kept.push(line);
    }
    if kept.is_empty() {
        return String::new();
    }
    // Prefer the line that reads like an error; fall back to the last one.
    let errorish = kept.iter().rev().find(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("error")
            || lower.contains("denied")
            || lower.contains("not logged in")
            || lower.contains("unauthorized")
            || lower.contains("failed")
            || lower.contains("refused")
    });
    let chosen = errorish
        .copied()
        .unwrap_or_else(|| *kept.last().unwrap_or(&""));
    tail(chosen, 300)
}

/// The last non-empty line, after cleaning.
///
/// Every one of these tools streams progress before its answer, so the answer
/// is the final thing it says.
fn tail(text: &str, max: usize) -> String {
    let one = text.replace('\n', " ");
    let one = one.trim();
    if one.chars().count() <= max {
        return one.to_string();
    }
    let skipped = one.chars().count() - max;
    one.chars().skip(skipped).collect::<String>()
}

/// The answer inside a captured stream.
///
/// Agents print progress such as `Working...` first; the answer is the last
/// non-empty line. A tool that prints its answer over several lines keeps them
/// all: only leading progress is dropped.
pub fn answer_of(raw: &str) -> String {
    let cleaned = clean(raw);
    let lines: Vec<&str> = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    // Drop known progress banners that some agents print before answering.
    let body: Vec<&&str> = lines.iter().filter(|line| !is_progress(line)).collect();
    match body.len() {
        0 => String::new(),
        1 => (*body[0]).to_string(),
        _ => body
            .iter()
            .map(|line| **line)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Whether a line is a progress banner rather than part of the answer.
fn is_progress(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "working..." | "working…" | "thinking..." | "thinking…" | "loading..."
    ) || lower.starts_with("working...")
        || lower.starts_with("thinking...")
}
