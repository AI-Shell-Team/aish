use super::store::{lock_path, FileLock};
use super::*;
use aish_security::secret::SecretScanner;
use std::io::Write;
use std::path::Path;

fn scanner() -> SecretScanner {
    SecretScanner::new(&[])
}

fn store(dir: &Path) -> SupervisorMemory {
    SupervisorMemory::at(dir.join(SUPERVISOR_MEMORY_FILE), scanner()).expect("store")
}

#[test]
fn an_entry_round_trips_through_the_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Task,
            "wrote the release notes",
            MemorySource::Event,
            Some("sess-1"),
            Some("thread-1"),
        )
        .expect("remember");

    let reopened = store(dir.path());
    let entries = reopened.entries();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].kind, MemoryKind::Task);
    assert_eq!(entries[0].text, "wrote the release notes");
    assert_eq!(entries[0].source, MemorySource::Event);
    assert_eq!(entries[0].session_uuid.as_deref(), Some("sess-1"));
    assert_eq!(entries[0].thread.as_deref(), Some("thread-1"));
    assert!(entries[0].expires_at.is_some());
}

#[test]
fn the_same_fact_twice_is_one_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Preference,
            "Always run tests",
            MemorySource::Person,
            None,
            None,
        )
        .expect("first");
    memory
        .remember(
            MemoryKind::Preference,
            "always run tests",
            MemorySource::Person,
            None,
            None,
        )
        .expect("second");
    assert_eq!(memory.entries().len(), 1, "{:?}", memory.entries());
}

#[test]
fn a_secret_is_redacted_on_write_and_never_reaches_the_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Environment,
            "prod key is sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            MemorySource::Person,
            None,
            None,
        )
        .expect("remember");
    let on_disk = std::fs::read_to_string(memory.path()).expect("read file");
    assert!(!on_disk.contains("sk-aaaa"), "{on_disk}");
    assert!(on_disk.contains("[REDACTED:"), "{on_disk}");
    assert!(!memory.entries()[0].text.contains("sk-aaaa"));
}

#[test]
fn a_hand_added_secret_and_a_loose_mode_are_both_cleaned_at_open() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(SUPERVISOR_MEMORY_FILE);
    std::fs::write(
            &path,
            "# Supervisor memory\n\n## [environment]\n> source: person\n> at: 1\n\nprod key is sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        )
        .expect("seed");
    let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&path, perms).expect("chmod");

    let memory = SupervisorMemory::at(&path, scanner()).expect("open");
    assert!(!memory.entries()[0].text.contains("sk-aaaa"));

    // Opening heals the file itself, not only the in-memory copy: a prompt
    // is not the only reader.
    let on_disk = std::fs::read_to_string(&path).expect("read");
    assert!(!on_disk.contains("sk-aaaa"), "{on_disk}");
    assert!(on_disk.contains("[REDACTED:"), "{on_disk}");
    let mode = std::fs::metadata(&path)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");
}

#[test]
fn the_open_rewrite_waits_for_the_lock_so_it_cannot_drop_a_concurrent_fact() {
    use std::time::Duration;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(SUPERVISOR_MEMORY_FILE);
    // A secret forces the open-time rewrite, which re-serialises the whole
    // parsed file: from a stale read it would erase what another process
    // appended between the read and the rename.
    std::fs::write(
            &path,
            "# Supervisor memory\n\n## [environment]\n> source: person\n> at: 1\n\nprod key is sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        )
        .expect("seed");

    // Another process holds the lock and is mid-write.
    let lock = FileLock::acquire(&lock_path(&path)).expect("hold the sidecar");
    let (opened, opened_rx) = std::sync::mpsc::channel();
    let open_path = path.clone();
    let opener = std::thread::spawn(move || {
        let memory = SupervisorMemory::at(&open_path, scanner()).expect("open");
        let _ = opened.send(());
        memory
    });
    assert!(
        opened_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "the open must take the sidecar lock before reading the file"
    );

    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("append open");
    file.write_all(b"\n## [preference]\n> source: person\n> at: 2\n\nprefers short diffs\n")
        .expect("append");
    drop(file);
    drop(lock);

    let memory = opener.join().expect("opener thread");
    let texts: Vec<&str> = memory
        .entries()
        .iter()
        .map(|one| one.text.as_str())
        .collect();
    assert!(
        texts.contains(&"prefers short diffs"),
        "the open's rewrite dropped the concurrent fact: {texts:?}"
    );
    let on_disk = std::fs::read_to_string(&path).expect("read");
    assert!(on_disk.contains("prefers short diffs"), "{on_disk}");
    assert!(!on_disk.contains("sk-aaaa"), "{on_disk}");
}

#[test]
fn the_open_create_waits_for_the_lock_so_it_cannot_erase_a_new_file() {
    use std::time::Duration;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(SUPERVISOR_MEMORY_FILE);

    // Another process holds the lock and is about to create the file.
    let lock = FileLock::acquire(&lock_path(&path)).expect("hold the sidecar");
    let (opened, opened_rx) = std::sync::mpsc::channel();
    let open_path = path.clone();
    let opener = std::thread::spawn(move || {
        let memory = SupervisorMemory::at(&open_path, scanner()).expect("open");
        let _ = opened.send(());
        memory
    });
    assert!(
        opened_rx.recv_timeout(Duration::from_millis(250)).is_err(),
        "the open must take the sidecar lock before creating the file"
    );

    std::fs::write(
            &path,
            "# Supervisor memory\n\n## [preference]\n> source: person\n> at: 2\n\nprefers short diffs\n",
        )
        .expect("create under the lock");
    drop(lock);

    let memory = opener.join().expect("opener thread");
    let texts: Vec<&str> = memory
        .entries()
        .iter()
        .map(|one| one.text.as_str())
        .collect();
    assert_eq!(
        texts,
        vec!["prefers short diffs"],
        "the open created an empty file over another process's first fact"
    );
}

#[test]
fn a_secret_hand_edited_into_the_file_is_redacted_on_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(SUPERVISOR_MEMORY_FILE);
    std::fs::write(
            &path,
            "# Supervisor memory\n\n## [environment]\n> source: person\n> at: 1\n\nprod key is sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        )
        .expect("seed");
    let memory = SupervisorMemory::at(&path, scanner()).expect("open");
    let loaded = &memory.entries()[0].text;
    assert!(!loaded.contains("sk-aaaa"), "{loaded}");
    assert!(loaded.contains("[REDACTED:"), "{loaded}");
    // And the redacted form is what a prompt would carry.
    let block = memory.context_block(CONTEXT_BLOCK_BYTES);
    assert!(!block.contains("sk-aaaa"), "{block}");
}

#[test]
fn an_empty_store_renders_no_block_at_all() {
    let dir = tempfile::tempdir().expect("tempdir");
    let memory = store(dir.path());
    assert_eq!(memory.context_block(CONTEXT_BLOCK_BYTES), "");
    assert_eq!(memory.worker_block(WORKER_BLOCK_BYTES), "");
}

#[test]
fn the_block_is_wrapped_and_labelled() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Preference,
            "prefers short diffs",
            MemorySource::Person,
            None,
            None,
        )
        .expect("remember");
    let block = memory.context_block(CONTEXT_BLOCK_BYTES);
    assert!(block.starts_with("<supervisor-memory>\n"), "{block}");
    assert!(block.ends_with("</supervisor-memory>"), "{block}");
    assert!(
        block.contains("- [pref] (person) prefers short diffs"),
        "{block}"
    );
}

#[test]
fn the_block_respects_its_byte_budget_with_cjk_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    for n in 0..40 {
        memory
            .remember(
                MemoryKind::Task,
                &format!("第{n}项任务：把发布说明写完整，并检查所有链接"),
                MemorySource::Event,
                None,
                None,
            )
            .expect("remember");
    }
    let block = memory.context_block(CONTEXT_BLOCK_BYTES);
    assert!(block.len() <= CONTEXT_BLOCK_BYTES, "{} bytes", block.len());
    // The block is still valid UTF-8 on its own (no mid-character cut).
    assert!(block.ends_with("</supervisor-memory>"), "{block}");
}

#[test]
fn worker_blocks_carry_rules_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Preference,
            "prefers short diffs",
            MemorySource::Person,
            None,
            None,
        )
        .expect("pref");
    memory
        .remember(
            MemoryKind::Task,
            "rotated the token",
            MemorySource::Event,
            None,
            None,
        )
        .expect("task");
    let block = memory.worker_block(WORKER_BLOCK_BYTES);
    assert!(block.contains("prefers short diffs"), "{block}");
    assert!(!block.contains("rotated the token"), "{block}");
}

#[test]
fn expired_entries_are_not_recalled_or_prompted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Environment,
            "port is 5432",
            MemorySource::Person,
            None,
            None,
        )
        .expect("remember");
    // Age it past its window.
    memory.entries[0].expires_at = Some(1);
    let block = memory.context_block(CONTEXT_BLOCK_BYTES);
    assert!(!block.contains("5432"), "{block}");
    assert!(memory.recall("port", 5).is_empty());
}

#[test]
fn cjk_queries_find_cjk_facts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Preference,
            "部署前必须先跑完整测试",
            MemorySource::Person,
            None,
            None,
        )
        .expect("remember");
    let hits = memory.recall("部署前要做什么", 5);
    assert_eq!(hits.len(), 1, "{:?}", memory.recall("部署", 5));
}

#[test]
fn recall_ranks_a_preference_above_a_task_with_the_same_word() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Task,
            "used the staging cluster",
            MemorySource::Event,
            None,
            None,
        )
        .expect("task");
    memory
        .remember(
            MemoryKind::Preference,
            "always use the staging cluster first",
            MemorySource::Person,
            None,
            None,
        )
        .expect("pref");
    let hits = memory.recall("staging cluster", 5);
    assert_eq!(hits[0].kind, MemoryKind::Preference, "{hits:?}");
}

#[test]
fn the_per_kind_cap_drops_the_oldest() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    for n in 0..(MAX_ENTRIES_PER_KIND + 10) {
        memory
            .remember(
                MemoryKind::Decision,
                &format!("decision {n}"),
                MemorySource::Event,
                None,
                None,
            )
            .expect("remember");
        // Distinct timestamps so "oldest" is unambiguous.
        let last = memory.entries.len() - 1;
        memory.entries[last].at = 1_000 + n as u64;
    }
    let decisions = memory
        .entries()
        .iter()
        .filter(|entry| entry.kind == MemoryKind::Decision)
        .count();
    assert_eq!(decisions, MAX_ENTRIES_PER_KIND, "{decisions}");
    assert!(
        memory
            .entries()
            .iter()
            .all(|entry| entry.text != "decision 0"),
        "the oldest was dropped"
    );
}

#[test]
fn two_stores_over_one_directory_keep_both_facts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut a = store(dir.path());
    let mut b = store(dir.path());
    a.remember(
        MemoryKind::Preference,
        "shell A uses staging",
        MemorySource::Person,
        None,
        None,
    )
    .expect("a");
    b.remember(
        MemoryKind::Preference,
        "shell B uses production",
        MemorySource::Person,
        None,
        None,
    )
    .expect("b");

    let reopened = store(dir.path());
    let texts: Vec<&str> = reopened
        .entries()
        .iter()
        .map(|entry| entry.text.as_str())
        .collect();
    assert!(texts.contains(&"shell A uses staging"), "{texts:?}");
    assert!(texts.contains(&"shell B uses production"), "{texts:?}");
}

#[test]
fn the_file_and_directory_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let nested = dir.path().join("profile-aish");
    let mut memory =
        SupervisorMemory::at(nested.join(SUPERVISOR_MEMORY_FILE), scanner()).expect("store");
    memory
        .remember(
            MemoryKind::Task,
            "did a thing",
            MemorySource::Event,
            None,
            None,
        )
        .expect("remember");
    let file_mode = std::fs::metadata(memory.path())
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(file_mode & 0o777, 0o600, "{file_mode:o}");
    let dir_mode = std::fs::metadata(&nested)
        .expect("dir metadata")
        .permissions()
        .mode();
    assert_eq!(dir_mode & 0o777, 0o700, "{dir_mode:o}");
}

#[test]
fn a_loose_file_mode_is_tightened_on_write() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(SUPERVISOR_MEMORY_FILE);
    std::fs::write(&path, "# Supervisor memory\n").expect("seed");
    let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&path, perms).expect("chmod");

    let mut memory = SupervisorMemory::at(&path, scanner()).expect("open");
    memory
        .remember(
            MemoryKind::Task,
            "did a thing",
            MemorySource::Event,
            None,
            None,
        )
        .expect("remember");
    let mode = std::fs::metadata(&path)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");
}

#[test]
fn the_file_stays_under_its_byte_cap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    for n in 0..400 {
        memory
            .remember(
                MemoryKind::Task,
                &format!("task {n} {}", "细节".repeat(80)),
                MemorySource::Event,
                None,
                None,
            )
            .expect("remember");
        let last = memory.entries.len() - 1;
        memory.entries[last].at = 1_000 + n as u64;
    }
    let size = std::fs::metadata(memory.path()).expect("metadata").len();
    assert!(size as usize <= MAX_FILE_BYTES, "{size} bytes");
}

#[test]
fn a_blank_fact_is_not_stored() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Task,
            "   \n\t ",
            MemorySource::Event,
            None,
            None,
        )
        .expect("remember");
    assert!(memory.entries().is_empty());
}

#[test]
fn an_entry_is_one_line_and_clipped_in_characters() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Task,
            &"多字节".repeat(MAX_ENTRY_CHARS),
            MemorySource::Event,
            None,
            None,
        )
        .expect("remember");
    let text = &memory.entries()[0].text;
    assert_eq!(
        text.chars().count(),
        MAX_ENTRY_CHARS,
        "{}",
        text.chars().count()
    );
    assert!(!text.contains('\n'));
}

#[test]
fn query_terms_cover_ascii_and_cjk() {
    let terms = query_terms("deploy 部署到 staging 环境");
    assert!(terms.contains(&"deploy".to_string()), "{terms:?}");
    assert!(terms.contains(&"staging".to_string()), "{terms:?}");
    assert!(terms.contains(&"部署".to_string()), "{terms:?}");
    assert!(terms.contains(&"环境".to_string()), "{terms:?}");
    assert!(query_terms("  ,，。 ").is_empty());
}

#[test]
fn an_entry_too_large_for_the_budget_does_not_hide_shorter_ones() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    memory
        .remember(
            MemoryKind::Preference,
            &"长".repeat(600),
            MemorySource::Person,
            None,
            None,
        )
        .expect("remember");
    memory
        .remember(
            MemoryKind::Focus,
            "watch:httpd trigger -> /tmp/stop.sh",
            MemorySource::Person,
            None,
            None,
        )
        .expect("remember");
    let block = memory.context_block_with_hint(CONTEXT_BLOCK_BYTES, Some("httpd"));
    assert!(
        block.contains("watch:httpd trigger -> /tmp/stop.sh"),
        "a shorter focus entry must still render: {block}"
    );
}

#[test]
fn a_hint_keeps_the_watch_binding_inside_the_block_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    for n in 0..4 {
        memory
            .remember(
                MemoryKind::Preference,
                &format!("preference {n} {}", "x".repeat(360)),
                MemorySource::Person,
                None,
                None,
            )
            .expect("remember");
    }
    memory
        .remember(
            MemoryKind::Focus,
            "watch:httpd trigger -> /tmp/stop-httpd.sh --apply",
            MemorySource::Person,
            None,
            None,
        )
        .expect("remember");
    let block = memory.context_block_with_hint(CONTEXT_BLOCK_BYTES, Some("httpd"));
    assert!(
        block.contains("watch:httpd trigger -> /tmp/stop-httpd.sh --apply"),
        "the hinted watch binding must survive the budget: {block}"
    );
}

#[test]
fn requested_facts_reads_explicit_instructions_only() {
    let facts = requested_facts("remember that the release branch is frozen");
    assert_eq!(facts.len(), 1, "{facts:?}");
    assert_eq!(facts[0].0, MemoryKind::Preference);
    assert_eq!(facts[0].1, "the release branch is frozen");

    let cjk = requested_facts("请记住：部署前必须先跑完整测试。");
    assert_eq!(cjk.len(), 1, "{cjk:?}");
    assert_eq!(cjk[0].0, MemoryKind::Preference);

    let env = requested_facts("our database runs on port 5433");
    assert_eq!(env.len(), 1, "{env:?}");
    assert_eq!(env[0].0, MemoryKind::Environment);

    // A sentence that merely mentions a preference is not an instruction.
    assert!(requested_facts("what do you prefer for the diff size?").is_empty());

    let focus = requested_facts("帮我关注 prod 主机的 nginx 健康");
    assert_eq!(focus.len(), 1, "{focus:?}");
    assert_eq!(focus[0].0, MemoryKind::Focus);
    let focus = requested_facts("请盯住 nightly 构建和部署");
    assert_eq!(focus.len(), 1, "{focus:?}");
    assert_eq!(focus[0].0, MemoryKind::Focus);
    assert!(
        requested_facts("你能监控一下吗？").is_empty(),
        "a question without a target is not a focus instruction"
    );
    assert!(requested_facts("监控一下").is_empty());
    assert!(requested_facts("关注一下").is_empty());
    assert!(requested_facts("watch it").is_empty());
    assert_eq!(requested_facts("关注 api").len(), 1);

    let draft = MemoryDraft {
        kind: MemoryKind::Focus,
        text: "watch:httpd-130-running -> printf '%s' 'a  b'".to_string(),
    }
    .validated()
    .expect("valid draft");
    assert_eq!(
        draft.text, "watch:httpd-130-running -> printf '%s' 'a  b'",
        "single-line memory must preserve literal command whitespace"
    );
}

#[test]
fn model_writable_drafts_validate_and_round_trip_focus() {
    let drafts = validated_drafts(vec![
        MemoryDraft {
            kind: MemoryKind::Focus,
            text: "watch  project alpha: tests and staging health".to_string(),
        },
        MemoryDraft {
            kind: MemoryKind::Environment,
            text: "host prod-a runs the api on 8443".to_string(),
        },
    ])
    .expect("valid drafts");
    assert_eq!(drafts.len(), 2);
    assert!(validated_drafts(vec![MemoryDraft {
        kind: MemoryKind::Task,
        text: "planner cannot claim a finished task".to_string(),
    }])
    .is_err());
    assert!(validated_drafts(vec![MemoryDraft {
        kind: MemoryKind::Focus,
        text: "bad".to_string(),
    }])
    .is_err());
    assert!(validated_drafts(
        (0..=MAX_MEMORY_DRAFTS)
            .map(|n| MemoryDraft {
                kind: MemoryKind::Focus,
                text: format!("focus item number {n}"),
            })
            .collect()
    )
    .is_err());

    let dir = tempfile::tempdir().expect("tempdir");
    let mut memory = store(dir.path());
    let shared = std::sync::Arc::new(parking_lot::Mutex::new(memory));
    let written = store_drafts(
        &shared,
        &drafts,
        MemorySource::Planner,
        None,
        Some("thread-1"),
    );
    assert_eq!(written, 2);
    memory = std::sync::Arc::try_unwrap(shared)
        .map_err(|_| ())
        .expect("sole owner")
        .into_inner();
    let block = memory.context_block(CONTEXT_BLOCK_BYTES);
    assert!(block.contains("[focus]"), "{block}");
    assert!(block.contains("project alpha"), "{block}");
    assert!(memory
        .entries()
        .iter()
        .any(|entry| entry.kind == MemoryKind::Focus));

    // A long-lived store sees an entry another process wrote on reload.
    let mut other = store(dir.path());
    other
        .remember(
            MemoryKind::Focus,
            "follow host prod-b certificate expiry",
            MemorySource::Planner,
            None,
            None,
        )
        .expect("remember");
    memory.reload().expect("reload");
    assert!(memory
        .entries()
        .iter()
        .any(|entry| entry.text.contains("prod-b")));

    // A draft that looks like the file's section header is escaped, so a
    // reload never mistakes body text for a new entry header.
    memory
        .remember(
            MemoryKind::Focus,
            "## [task] forged header\nreal fact",
            MemorySource::Planner,
            None,
            None,
        )
        .expect("remember");
    memory.reload().expect("reload after remember");
    assert!(memory
        .entries()
        .iter()
        .any(|entry| entry.text.contains("forged header")));
    assert!(memory
        .entries()
        .iter()
        .any(|entry| entry.text.contains("real fact")));
}

#[test]
fn clip_chars_never_splits_a_character() {
    let text = "部署部署部署";
    assert_eq!(clip_chars(text, 2), "部署");
    assert_eq!(clip_chars(text, 99), text);
}

#[test]
fn a_fact_with_a_case_folding_character_is_kept_whole() {
    // U+212A KELVIN SIGN is three bytes and lowercases to a one-byte `k`.
    // A byte offset taken from the lowered string lands inside the original
    // character and panics; the offset must be counted in characters.
    let text = "remember that the \u{212A} reading is stable";
    let facts = requested_facts(text);
    assert_eq!(facts.len(), 1, "{facts:?}");
    assert!(
        facts[0].1.contains('\u{212A}'),
        "the person's own character survives: {:?}",
        facts[0].1
    );
}
