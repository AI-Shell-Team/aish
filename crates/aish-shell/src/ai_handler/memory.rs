use std::sync::LazyLock;

use aish_context::ContextMessage;
use aish_core::{MemoryCategory, MemoryScope, MemoryType};
use aish_memory::ttl::default_ttl;
use aish_memory::MemorySource;

use super::env::floor_char_boundary;
use super::AiHandler;

/// Classify a fact string into a memory category using keyword matching.
pub(super) fn categorize_fact(fact: &str) -> MemoryCategory {
    let lower = fact.to_lowercase();
    // Environment keywords — checked BEFORE preference/solution keywords:
    // generic durability words ("always", "never") must not override
    // environment indicators, otherwise "the server is always 10.0.0.1"
    // would be mis-filed as a permanent Preference instead of a volatile
    // Environment fact subject to the 7-day default TTL.
    if lower.contains("port")
        || lower.contains("host")
        || lower.contains("ip ")
        || lower.contains("server")
        || lower.contains("database")
        || lower.contains("db ")
        || lower.contains("path")
        || lower.contains("directory")
        || lower.contains("folder")
        || lower.contains("version")
        || lower.contains("config")
        || lower.contains("url")
        || lower.contains("endpoint")
        || lower.contains("api ")
        || lower.contains("token")
        || lower.contains("key")
        || lower.contains("password")
        || lower.contains("credential")
    {
        return MemoryCategory::Environment;
    }

    // Preference keywords
    if lower.contains("prefer")
        || lower.contains("like")
        || lower.contains("always")
        || lower.contains("never")
        || lower.contains("favorite")
        || lower.contains("favourite")
        || lower.contains("default")
        || lower.contains("want")
        || lower.contains("don't like")
        || lower.contains("avoid")
    {
        return MemoryCategory::Preference;
    }

    // Solution keywords
    if lower.contains("fix")
        || lower.contains("solve")
        || lower.contains("resolved")
        || lower.contains("error")
        || lower.contains("issue")
        || lower.contains("bug")
        || lower.contains("workaround")
        || lower.contains("solution")
        || lower.contains("patch")
    {
        return MemoryCategory::Solution;
    }

    // Pattern keywords
    if lower.contains("pattern")
        || lower.contains("convention")
        || lower.contains("standard")
        || lower.contains("practice")
        || lower.contains("rule")
        || lower.contains("style")
        || lower.contains("workflow")
        || lower.contains("approach")
    {
        return MemoryCategory::Pattern;
    }

    MemoryCategory::Other
}

/// English stop words to filter from queries.
const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "is", "are", "was", "were", "be", "been", "being", "have", "has", "had",
    "do", "does", "did", "will", "would", "could", "should", "may", "might", "can", "shall",
    "must", "how", "what", "where", "when", "why", "who", "which", "whom", "this", "that", "these",
    "those", "it", "its", "i", "me", "my", "we", "our", "you", "your", "he", "she", "they", "them",
    "their", "and", "or", "but", "not", "no", "nor", "so", "if", "then", "than", "too", "very",
    "just", "about", "above", "after", "before", "between", "into", "through", "during", "from",
    "with", "for", "at", "by", "to", "of", "in", "on", "up", "out", "off", "over", "under",
    "again", "all", "each", "every", "both", "few", "more", "most", "other", "some", "such",
    "only", "own", "same", "also", "there", "here",
];

/// Extract meaningful keywords from a query string for memory search.
pub(super) fn extract_keywords(query: &str) -> Vec<String> {
    let lower = query.to_lowercase();
    let words: Vec<String> = lower
        .split(|c: char| c.is_whitespace() || ".,;:!?()[]{}\"'`/\\@#$%^&*+=|<>~".contains(c))
        .filter(|w| !w.is_empty() && w.len() >= 2)
        .filter(|w| !STOP_WORDS.contains(&&w[..]))
        .map(|w| w.to_string())
        .collect();

    let mut seen = std::collections::HashSet::new();
    words
        .into_iter()
        .filter(|w| seen.insert(w.clone()))
        .take(10)
        .collect()
}

/// Pre-compiled regex patterns for fact extraction.
static RETAIN_PATTERNS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
    let patterns: &[&str] = &[
        r"(?i)^(?:please\s+)?remember(?:\s+that)?\s+(.+)",
        r"(?i)^(?:please\s+)?note(?:\s+that)?\s+(.+)",
        r"(?i)^(for\s+future\s+reference[:,]?\s*)(.+)",
        r"(?i)^(i\s+prefer.+)",
        r"(?i)^(my\s+preferred.+)",
        r"(?i)^(my\s+project.+)",
        r"(?i)^(i\s+(?:always|never)\s+.+)",
        r"(?i)^(we\s+use.+)",
        r"(?i)^(our\s+.+\s+(?:is|are)\s+.+)",
        r"(?i)^(the\s+(?:api|server|database|port|host|endpoint)\s+.+)",
    ];
    patterns
        .iter()
        .filter_map(|pat| regex::Regex::new(pat).ok())
        .collect()
});

/// Extract retainable facts from user input using pattern matching.
/// Returns a list of facts that should be stored in long-term memory.
pub(super) fn extract_retainable_facts(input: &str) -> Vec<String> {
    let mut facts = Vec::new();
    let cleaned = input.trim();

    for re in RETAIN_PATTERNS.iter() {
        if let Some(caps) = re.captures(cleaned) {
            let fact: Option<String> = caps
                .get(2)
                .or_else(|| caps.get(1))
                .map(|m: regex::Match<'_>| m.as_str().trim().to_string());
            if let Some(ref f) = fact {
                let f: &str = f.trim_end_matches(|c: char| ".!,;:".contains(c));
                if f.len() >= 8 && f.len() <= 240 {
                    facts.push(f.to_string());
                }
            }
        }
    }

    facts
}

/// Format a memory category for display.
fn format_category(cat: &MemoryCategory) -> &'static str {
    match cat {
        MemoryCategory::Preference => "Preference",
        MemoryCategory::Environment => "Environment",
        MemoryCategory::Solution => "Solution",
        MemoryCategory::Pattern => "Pattern",
        MemoryCategory::Other => "Other",
    }
}

impl AiHandler {
    /// Recall relevant memories and inject them into the context as knowledge.
    pub(super) fn recall_memories(&mut self, query: &str) {
        if !self.memory_config.auto_recall {
            return;
        }
        let mut guard = self.memory_manager.lock().unwrap();
        if let Some(ref mut mm) = *guard {
            let keywords = extract_keywords(query);
            let search_query = if keywords.is_empty() {
                query.to_string()
            } else {
                keywords.join(" ")
            };
            let results = mm.recall(&search_query, self.memory_config.recall_limit);
            if results.is_empty() {
                // Append-only: keep previous recall blocks in history as
                // plain turn-scoped facts. Deleting the old block would
                // open a hole mid-history and bust the provider prefix
                // cache from that point on.
                return;
            }

            let text = results
                .iter()
                .map(|r| {
                    let cat = format_category(&r.category);
                    format!("- [{}] {}", cat, r.content)
                })
                .collect::<Vec<_>>()
                .join("\n");

            // Enforce token budget (~4 chars per token)
            let budget = self.memory_config.recall_token_budget * 4;
            let text = if text.len() > budget {
                let safe_end = floor_char_boundary(&text, budget);
                let truncated = &text[..safe_end];
                truncated
                    .rfind('\n')
                    .map(|i| text[..i].to_string())
                    .unwrap_or_else(|| truncated.to_string())
            } else {
                text
            };

            let content = format!(
                "<long-term-memory source=\"recall\">\n{}\n</long-term-memory>",
                text
            );

            // Nudge: entries expiring within 7 days may silently vanish from
            // context later. Tell the model so it can mention renewal
            // (/memory verify <id>) when it actually relies on such a fact.
            let expiring = mm.expiring_soon_ids(7);
            let content = if expiring.is_empty() {
                content
            } else {
                format!(
                    "{}\n[memory notice] {} entries expire within 7 days (ids: {}). \
                     If your answer relies on them, tell the user they can renew \
                     with /memory verify <id>.",
                    content,
                    expiring.len(),
                    expiring
                        .iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            // Append-only with consecutive dedupe: skip when the recall
            // equals the most recent stored recall (same memory set) so
            // repeated same-domain questions do not accumulate identical
            // blocks. Old recall blocks age out via transient-system
            // compaction.
            let last_recall_unchanged = self
                .context_manager
                .messages_snapshot()
                .iter()
                .rev()
                .find(|m| m.role == "system" && m.content.contains("<long-term-memory"))
                .is_some_and(|m| m.content == content);
            if !last_recall_unchanged {
                self.context_manager.add_memory(
                    MemoryType::Llm,
                    ContextMessage {
                        role: "system".to_string(),
                        content,
                        memory_type: MemoryType::Llm,
                        name: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    },
                );
            }
        }
    }

    /// Auto-retain user preferences and facts based on pattern matching.
    /// The TTL is category-aware (#472): volatile facts (Environment) get a
    /// short default window, stable ones (Preference, Pattern) never expire.
    /// The user already expressed intent via "remember that..." patterns so
    /// no confirmation gate is needed.
    pub(super) fn auto_retain_memory(&mut self, question: &str, _response: &str) {
        if !self.memory_config.auto_retain {
            return;
        }
        let mut guard = self.memory_manager.lock().unwrap();
        if let Some(ref mut mm) = *guard {
            let facts = extract_retainable_facts(question);
            for fact in facts {
                let category = categorize_fact(&fact);
                let ttl = default_ttl(&category, &MemoryScope::User);
                let _ = mm.store_with_provenance(
                    &fact,
                    category,
                    MemoryScope::User,
                    MemorySource {
                        label: "auto".to_string(),
                        session_uuid: None,
                        host: None,
                    },
                    1.0,
                    ttl,
                );
            }
        }
    }
}
