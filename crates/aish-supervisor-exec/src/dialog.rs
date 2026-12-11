//! A conversation's turns on disk, so a worker that is gone can be resumed.
//!
//! A worker's model history lives in its process. When the process ends — the
//! person stopped it, the idle timeout closed it, the machine restarted — that
//! history is gone, and the only thing left is the result card. Asking the same
//! worker another question then means a new process with no memory, which is
//! not a conversation.
//!
//! This module is the memory that survives: one JSON line per turn, appended as
//! the turns happen. Reopening a worker reads the file back and replays it as
//! context, so the model answers the next question knowing what came before.
//!
//! Three rules keep it honest:
//!
//! 1. **Append-only, one turn per line.** A crash mid-write costs the last
//!    line, not the conversation, and a torn line is skipped rather than
//!    poisoning the replay.
//! 2. **The file is the worker's, not the supervisor's.** It lives beside the
//!    ticket's other artefacts (`report.md`, the worker log), so deleting a
//!    ticket takes its conversation with it.
//! 3. **A replay never invents a turn.** Only lines that parse are replayed; a
//!    file this build cannot read yields an empty history rather than a guess.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The file a ticket's conversation is kept in, beside its other artefacts.
pub const DIALOG_FILE: &str = ".aish-dialog.jsonl";

/// Longest text one turn stores, in characters.
///
/// A worker can quote a whole file in one answer. Keeping the tail of a
/// conversation costs a resume; keeping a megabyte per turn costs every later
/// turn's context and the next process's start-up. The cut is marked so a
/// reader can see the record is partial.
const MAX_TURN_CHARS: usize = 32 * 1024;

/// Turns kept when the file is rewritten.
const KEPT_TURNS: usize = 64;

/// Size past which the file is rewritten to its most recent turns.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// One turn of a conversation, as it is written.
///
/// Serialised by hand through `serde_json::Value`: `serde` itself is not a
/// dependency of this crate, and a two-field record does not justify adding one
/// for its derive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    /// Who spoke: `user` or `assistant`.
    pub role: String,
    /// What was said.
    pub text: String,
}

impl Turn {
    /// The line this turn is written as.
    fn to_line(&self) -> String {
        Value::Object(
            [
                ("role".to_string(), Value::String(self.role.clone())),
                ("text".to_string(), Value::String(self.stored_text())),
            ]
            .into_iter()
            .collect(),
        )
        .to_string()
    }

    /// The text as it is stored: capped, with the cut marked.
    fn stored_text(&self) -> String {
        if self.text.chars().count() <= MAX_TURN_CHARS {
            return self.text.clone();
        }
        let kept: String = self.text.chars().take(MAX_TURN_CHARS).collect();
        format!("{kept}…")
    }

    /// The turn a line holds, or `None` when it is not one.
    fn from_line(line: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(line).ok()?;
        Some(Self {
            role: value.get("role")?.as_str()?.to_string(),
            text: value.get("text")?.as_str()?.to_string(),
        })
    }
}

impl Turn {
    /// A line the person wrote.
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            text: text.into(),
        }
    }

    /// A line the worker answered.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            text: text.into(),
        }
    }
}

/// Where a ticket's conversation lives, and the append/read pair over it.
#[derive(Debug, Clone)]
pub struct Dialog {
    path: PathBuf,
}

impl Dialog {
    /// The conversation file for a ticket working in `dir`.
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            path: dir.join(DIALOG_FILE),
        }
    }

    /// Whether any turn has been recorded.
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Whether the path is, or can become, a regular file.
    ///
    /// A symlink or a FIFO planted in the ticket directory must not be
    /// followed: a FIFO would block the worker before its first model call, and
    /// a symlink would write the conversation somewhere else. The worker shares
    /// this directory with earlier agents on the same ticket, so the path is
    /// not trusted just because this process created it once.
    fn usable(&self) -> bool {
        match std::fs::symlink_metadata(&self.path) {
            Ok(meta) => meta.is_file(),
            Err(err) => err.kind() == std::io::ErrorKind::NotFound,
        }
    }

    /// Append one turn.
    ///
    /// Best effort by design: a conversation that cannot be written must not
    /// fail the turn that produced it. Losing the record costs a later resume,
    /// which is recoverable; failing a running worker is not.
    pub fn append(&self, turn: &Turn) {
        if !self.usable() {
            return;
        }
        // Append-only while the conversation is short; once it would grow
        // without bound, the oldest turns are dropped so the next resume pays a
        // bounded start-up cost instead of replaying a diary.
        if std::fs::metadata(&self.path).is_ok_and(|meta| meta.len() >= MAX_FILE_BYTES) {
            self.rewrite_recent();
        }
        let line = turn.to_line();
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        else {
            return;
        };
        let _ = writeln!(file, "{line}");
    }

    /// Every turn recorded so far, oldest first.
    ///
    /// A line that does not parse is skipped: a torn write from a crash costs
    /// one turn, and refusing the whole conversation over it would be worse
    /// than losing the tail.
    pub fn read(&self) -> Vec<Turn> {
        if !self.usable() {
            return Vec::new();
        }
        let Ok(file) = std::fs::File::open(&self.path) else {
            return Vec::new();
        };
        std::io::BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| Turn::from_line(&line))
            .collect()
    }

    /// Rewrite the file as its most recent turns.
    fn rewrite_recent(&self) {
        let turns = self.read();
        let keep = turns.len().saturating_sub(KEPT_TURNS);
        let body: String = turns[keep..]
            .iter()
            .map(|turn| format!("{}\n", turn.to_line()))
            .collect();
        let staged = self.path.with_extension("jsonl.tmp");
        if std::fs::write(&staged, body).is_ok() {
            let _ = std::fs::rename(&staged, &self.path);
        }
    }

    /// Forget the conversation.
    ///
    /// Nothing in the supervisor calls this today: deleting a session retires
    /// it from the board but leaves its work directory (and therefore this file
    /// and the worker log) in place, the same way it leaves `report.md`. This is
    /// the API for a caller that does remove the tree, so a recreated ticket in
    /// a reused directory cannot inherit a conversation it never had.
    pub fn clear(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_round_trip_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let dialog = Dialog::in_dir(dir.path());
        assert!(!dialog.exists());
        assert!(dialog.read().is_empty(), "no file, no history");

        dialog.append(&Turn::user("rotate the token"));
        dialog.append(&Turn::assistant("done, rotated"));
        assert!(dialog.exists());
        assert_eq!(
            dialog.read(),
            vec![
                Turn::user("rotate the token"),
                Turn::assistant("done, rotated"),
            ],
            "oldest first, both turns"
        );
    }

    /// A crash mid-write leaves a torn line; it must cost one turn, not all.
    #[test]
    fn a_torn_line_costs_one_turn_not_the_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let dialog = Dialog::in_dir(dir.path());
        dialog.append(&Turn::user("first"));
        dialog.append(&Turn::assistant("second"));
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(dir.path().join(DIALOG_FILE))
                .unwrap();
            writeln!(file, "{{\"role\":\"assistant\",\"text\":\"torn").unwrap();
        }
        assert_eq!(
            dialog.read(),
            vec![Turn::user("first"), Turn::assistant("second")],
            "the readable turns survive"
        );
    }

    /// A later append lands after the torn line and is still readable.
    #[test]
    fn a_turn_after_a_torn_line_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let dialog = Dialog::in_dir(dir.path());
        {
            use std::io::Write;
            let mut file = std::fs::File::create(dir.path().join(DIALOG_FILE)).unwrap();
            writeln!(file, "not json at all").unwrap();
        }
        dialog.append(&Turn::user("after"));
        assert_eq!(dialog.read(), vec![Turn::user("after")]);
    }

    /// Deleting a ticket takes its conversation with it.
    #[test]
    fn clearing_removes_the_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let dialog = Dialog::in_dir(dir.path());
        dialog.append(&Turn::user("x"));
        assert!(dialog.exists());
        dialog.clear();
        assert!(!dialog.exists());
        assert!(dialog.read().is_empty());
    }

    /// A planted symlink is neither read nor written through.
    #[test]
    fn a_symlink_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.jsonl");
        let seeded = "{\"role\":\"user\",\"text\":\"secret\"}\n";
        std::fs::write(&target, seeded).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(DIALOG_FILE)).unwrap();
        let dialog = Dialog::in_dir(dir.path());
        assert!(dialog.read().is_empty(), "a symlink is not a conversation");
        dialog.append(&Turn::user("x"));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            seeded,
            "the append must not land in the link target"
        );
    }

    /// A file this build cannot read yields nothing rather than a guess.
    #[test]
    fn an_unreadable_file_yields_no_history() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(DIALOG_FILE), b"\x00\xff not text").unwrap();
        assert!(Dialog::in_dir(dir.path()).read().is_empty());
    }
}
