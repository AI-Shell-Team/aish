use super::types::*;

/// Facts a person's own sentence explicitly asks the supervisor to keep.
///
/// Only the *explicit* forms are recognised ("remember that …", "I prefer …",
/// "our database port is …"). This is the supervisor's version of the shell's
/// retain patterns, deliberately narrower: a planner turn must not fill durable
/// memory with things nobody asked to keep, and a sentence that merely mentions
/// a preference is not an instruction to store one.
///
/// Returns the kind and the text; the caller decides where it goes.
pub fn requested_facts(text: &str) -> Vec<(MemoryKind, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let lower = trimmed.to_lowercase();
    let mut facts = Vec::new();

    for (prefix, kind) in [
        ("remember that ", MemoryKind::Preference),
        ("remember: ", MemoryKind::Preference),
        ("i prefer ", MemoryKind::Preference),
        ("i always ", MemoryKind::Preference),
        ("i never ", MemoryKind::Preference),
        ("请记住：", MemoryKind::Preference),
        ("请记住 ", MemoryKind::Preference),
        ("记住：", MemoryKind::Preference),
        ("记住 ", MemoryKind::Preference),
        ("我偏好", MemoryKind::Preference),
        ("我总是", MemoryKind::Preference),
        ("我从不", MemoryKind::Preference),
    ] {
        if lower.starts_with(prefix) {
            // Use the original casing: the fact is the person's own words.
            //
            // The offset is taken in *characters*, never as a byte-length
            // difference against the lowered suffix: lowercasing can change a
            // character's UTF-8 length (U+212A KELVIN SIGN is three bytes and
            // lowercases to a one-byte `k`), and a byte offset derived from
            // `lower` would then land inside a multi-byte character of
            // `trimmed` and panic on the slice.
            let start = trimmed
                .char_indices()
                .nth(prefix.chars().count())
                .map(|(index, _)| index)
                .unwrap_or(trimmed.len());
            push_fact(&mut facts, kind, &trimmed[start..]);
            return facts;
        }
    }

    // Focus instructions: the person asked the supervisor to keep an eye on a
    // project, host, skill or recurring check. The planner also summarizes
    // these into Focus entries; the explicit phrasings are captured here so a
    // failed model round does not lose the request entirely.
    for marker in [
        "关注",
        "监控",
        "盯着",
        "盯住",
        "持续检查",
        "持续监控",
        "跟踪",
        "keep an eye on",
        "watch ",
        "monitor ",
    ] {
        if starts_with_marker(trimmed, &lower, marker)
            && focus_target_meaningful(trimmed, &lower, marker)
        {
            push_fact(&mut facts, MemoryKind::Focus, trimmed);
            return facts;
        }
    }
    // Environment facts: a statement about this machine or deployment.
    for marker in [
        "is on port",
        "runs on port",
        "the port is",
        "the host is",
        "the server is",
        "the version is",
        "our database",
        "our server",
        "the endpoint is",
        "端口是",
        "主机是",
        "版本是",
        "数据库是",
    ] {
        if lower.contains(marker) {
            push_fact(&mut facts, MemoryKind::Environment, trimmed);
            break;
        }
    }
    facts
}

/// Whether a focus instruction names an actual target after its marker.
///
/// A marker alone ("监控一下" / "watch it") is not an instruction to keep
/// watching anything, and Focus entries never expire. Require the remainder
/// after the marker to carry enough alphanumeric/CJK substance without
/// enumerating filler words.
fn focus_target_meaningful(original: &str, lower: &str, marker: &str) -> bool {
    let marker = marker.to_lowercase();
    let Some(position) = lower.find(&marker) else {
        return false;
    };
    let prefix_chars = lower[..position].chars().count();
    let Some((offset, _)) = original
        .char_indices()
        .nth(prefix_chars + marker.chars().count())
    else {
        return false;
    };
    let rest = original[offset..].trim_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, '。' | '，' | '！' | '？' | '.' | ',' | '!' | '?')
    });
    rest.chars().filter(|ch| ch.is_alphanumeric()).count() >= 3
}

/// Whether `text` starts with `marker`, allowing a short Chinese polite prefix
/// such as `请` / `帮我` before the marker.
fn starts_with_marker(original: &str, lower: &str, marker: &str) -> bool {
    let marker = marker.to_lowercase();
    if lower.starts_with(&marker) {
        return true;
    }
    for prefix in ["请", "帮我", "请帮我", "麻烦"] {
        if let Some(rest) = original.strip_prefix(prefix) {
            if rest.trim_start().to_lowercase().starts_with(&marker) {
                return true;
            }
        }
    }
    false
}

/// Keep one extracted fact when it carries enough text to be useful.
fn push_fact(facts: &mut Vec<(MemoryKind, String)>, kind: MemoryKind, value: &str) {
    let value = value
        .trim()
        .trim_end_matches(['.', '。', '!', '！', ',', '，', ';', '；', ':', '：'])
        .trim();
    if value.chars().count() >= 4 {
        facts.push((kind, clip_chars(value, MAX_ENTRY_CHARS)));
    }
}

/// Collapse a fact to one line and escape the memory file's section marker so
/// a draft cannot forge a new entry header on reload.
pub(super) fn normalize_fact(text: &str) -> String {
    let trimmed = text.trim();
    let mut line = if trimmed.contains(['\n', '\r', '\t']) {
        collapse_whitespace(trimmed)
    } else {
        trimmed.to_string()
    };
    if line.starts_with("## [") {
        line.insert_str(0, "· ");
    }
    line
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A single line of at most `max` characters.
pub(crate) fn one_line(text: &str, max: usize) -> String {
    clip_chars(&collapse_whitespace(text), max)
}

/// Clip to `max` **characters**, never bytes.
///
/// A byte slice panics on a multi-byte boundary, and the person writing these
/// facts may well be writing Chinese.
pub fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max).collect()
}

/// The query terms a lexical match uses.
///
/// ASCII words of at least two characters, plus character bigrams from every
/// CJK run. Bigrams rather than whitespace tokens because `split_whitespace` on
/// Chinese yields the whole sentence as one token, so `contains` would only
/// match a near-identical stored string.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    fn flush_word(word: &mut String, terms: &mut Vec<String>) {
        if word.chars().count() >= 2 {
            terms.push(word.to_lowercase());
        }
        word.clear();
    }
    fn flush_run(run: &mut Vec<char>, terms: &mut Vec<String>) {
        if run.len() >= 2 {
            for pair in run.windows(2) {
                terms.push(pair.iter().collect());
            }
        } else if let Some(ch) = run.first() {
            terms.push(ch.to_string());
        }
        run.clear();
    }

    for ch in query.chars() {
        if is_cjk(ch) {
            flush_word(&mut word, &mut terms);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() || ch == '_' {
            flush_run(&mut cjk_run, &mut terms);
            word.push(ch);
        } else {
            flush_word(&mut word, &mut terms);
            flush_run(&mut cjk_run, &mut terms);
        }
    }
    flush_word(&mut word, &mut terms);
    flush_run(&mut cjk_run, &mut terms);
    terms.sort();
    terms.dedup();
    terms
}

/// Whether `ch` belongs to a script written without spaces between words.
fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3040..=0x30FF      // kana
        | 0x3400..=0x4DBF    // CJK extension A
        | 0x4E00..=0x9FFF    // CJK unified ideographs
        | 0xAC00..=0xD7AF    // hangul
        | 0xF900..=0xFAFF    // compatibility ideographs
        | 0x20000..=0x2FA1F  // extensions B+
    )
}

/// How well one entry answers a set of terms, weighted by kind.
///
/// The raw fraction of matched terms is the score; the kind multiplier is what
/// makes "what do you prefer" prefer a preference over a task outcome that
/// happens to share a word.
pub(super) fn score_entry(terms: &[String], entry: &MemoryEntry) -> f64 {
    let haystack = entry.text.to_lowercase();
    let matched = terms
        .iter()
        .filter(|term| haystack.contains(term.as_str()))
        .count();
    if matched == 0 {
        return 0.0;
    }
    (matched as f64 / terms.len() as f64) * entry.kind.weight()
}
