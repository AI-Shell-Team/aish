use super::*;
use parking_lot::Mutex;

/// Stands in for `aish_security::secret::redact_secrets`: the assertions
/// below are about *where* the redactor is applied, not about which
/// patterns it knows.
fn redactor() -> Arc<dyn Fn(&str) -> String + Send + Sync> {
    Arc::new(|text: &str| text.replace("SECRET-VALUE", "[REDACTED:api_key]"))
}

struct Sink {
    calls: Mutex<Vec<(String, Vec<(String, String)>)>>,
}

impl ArchiveSink for Sink {
    fn archive(&self, summary: &str, turns: &[(String, String)]) -> Result<(), String> {
        self.calls
            .lock()
            .push((summary.to_string(), turns.to_vec()));
        Ok(())
    }
}

fn with_redactor() -> (Conversation, Arc<Sink>) {
    let sink = Arc::new(Sink {
        calls: Mutex::new(Vec::new()),
    });
    let mut conversation =
        Conversation::with_archive(Some(Arc::clone(&sink) as Arc<dyn ArchiveSink>));
    conversation.set_redactor(redactor());
    (conversation, sink)
}

#[test]
fn a_recorded_turn_is_redacted_before_the_planner_can_read_it() {
    let (mut conversation, _sink) = with_redactor();
    conversation.record("you", "connect with SECRET-VALUE now");
    let recent = conversation.recent();
    assert!(!recent.contains("SECRET-VALUE"), "{recent}");
    assert!(recent.contains("[REDACTED:api_key]"), "{recent}");
}

/// Fill the dialogue past the compression trigger without a credential in
/// every turn, so the assertions are about the turns that do carry one.
fn fill(conversation: &mut Conversation) {
    for n in 0..8 {
        conversation.record("you", &format!("turn {n} {}", "padding ".repeat(200)));
        conversation.record("sup", &format!("ack {n}"));
    }
}

#[test]
fn the_archived_copy_is_redacted_too_not_only_the_prompt() {
    // The archive outlives the context, so a redactor that only ran when
    // the prompt was assembled would still leave the credential on disk.
    let (mut conversation, sink) = with_redactor();
    conversation.record("you", "token is SECRET-VALUE");
    conversation.record("sup", "noted");
    fill(&mut conversation);
    let compression = conversation.begin_compression().expect("due");
    conversation
        .commit_compression(&compression, "the person mentioned a token")
        .expect("commit");
    let calls = sink.calls.lock();
    let (_, turns) = &calls[0];
    assert!(
        turns.iter().all(|(_, text)| !text.contains("SECRET-VALUE")),
        "{turns:?}"
    );
}

#[test]
fn an_installed_summary_is_redacted_before_it_becomes_the_prompt_prefix() {
    let (mut conversation, _sink) = with_redactor();
    conversation.record("you", "hello");
    conversation.record("sup", "hi");
    fill(&mut conversation);
    let compression = conversation.begin_compression().expect("due");
    conversation
        .commit_compression(&compression, "the key is SECRET-VALUE")
        .expect("commit");
    assert!(!conversation.summary().contains("SECRET-VALUE"));
    assert!(!conversation.recent().contains("SECRET-VALUE"));
}

#[test]
fn a_conversation_without_a_redactor_is_byte_identical_to_the_old_shape() {
    let mut conversation = Conversation::default();
    assert!(!conversation.has_redactor());
    conversation.record("you", "plain words");
    assert_eq!(conversation.recent(), "you: plain words\n");
}

#[test]
fn worker_material_is_still_not_recorded_with_a_redactor_present() {
    let (mut conversation, _sink) = with_redactor();
    conversation.record("worker", "SECRET-VALUE");
    assert_eq!(conversation.turn_count(), 0);
}
