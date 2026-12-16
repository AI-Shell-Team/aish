//! Checking a worker's result instead of believing it.
//!
//! The supervisor's job is to dispatch and to check. Dispatch is decided in
//! [`crate::escalate`]; this module is the other half.
//!
//! A built-in turn runs aish's own loop against the ticket's directory, so the
//! work it reports is work its own tools performed and the transcript is right
//! there. An external agent instead returns free text: it may have done the job,
//! done part of it, or described what it would do. Two of those are
//! indistinguishable from the answer alone, so an external `ready` is not
//! accepted on its word — a separate read-only turn is asked to confirm or
//! refute the claim against the directory.
//!
//! The policy and the reply parsing are pure, because they are the part that can
//! be wrong in a way no model can rescue: a checker whose own answer is
//! misread is worse than no checker.

use std::path::Path;

/// Whether a worker's report is taken at face value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// The report stands: the work happened in this process and its transcript
    /// is the record.
    Accepted,
    /// An independent turn must confirm the claim first.
    Verify,
}

/// Whether a report from `worker` needs a verification turn.
///
/// Only external agents are checked. They are the ones that hand back prose with
/// no transcript, and their claims are the expensive kind of wrong: a person who
/// is told "done" stops looking.
///
/// `aish` and `aish-exec` are trusted because the check would be the same loop
/// that produced the answer — a second run of the same model agreeing with
/// itself proves nothing and costs a full turn.
pub fn trust(worker: &str) -> Trust {
    // An empty worker means nobody has run yet; there is nothing to check.
    if worker.is_empty() || worker == "aish" || worker == "aish-exec" {
        return Trust::Accepted;
    }
    Trust::Verify
}

/// The line the checker must open with. Anything else is unreadable.
pub const CONFIRMED: &str = "VERIFIED";
/// The line the checker opens with when the claim does not hold.
pub const REFUTED: &str = "NOT VERIFIED";

/// What the checker said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The claim holds.
    Confirmed,
    /// The claim does not hold, with the reason the checker gave.
    Refuted(String),
    /// The checker did not answer in the required form. Treated as refuted by
    /// the caller: an unreadable check is not a pass.
    Unreadable(String),
}

impl Verdict {
    /// Whether the claim can be reported as done.
    pub fn is_confirmed(&self) -> bool {
        matches!(self, Verdict::Confirmed)
    }

    /// The reason to show a person, for anything but a confirmation.
    pub fn reason(&self) -> Option<String> {
        match self {
            Verdict::Confirmed => None,
            Verdict::Refuted(why) => Some(why.clone()),
            Verdict::Unreadable(what) => Some(format!(
                "the check did not answer VERIFIED or NOT VERIFIED: {what}"
            )),
        }
    }
}

/// Read the checker's answer.
///
/// The first non-empty line decides: requiring the verdict up front stops a
/// rambling answer from containing both words and being scored by accident.
/// Everything after the first line is the reason.
pub fn parse_verdict(answer: &str) -> Verdict {
    let mut lines = answer
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return Verdict::Unreadable(String::new());
    };
    let rest = lines.collect::<Vec<_>>().join(" ");
    // `NOT VERIFIED` must be tested first: `VERIFIED` is a substring of it.
    let upper = first.to_ascii_uppercase();
    if upper.starts_with(REFUTED) {
        return Verdict::Refuted(if rest.is_empty() {
            "the check refuted the claim".to_string()
        } else {
            rest
        });
    }
    if upper.starts_with(CONFIRMED) {
        return Verdict::Confirmed;
    }
    Verdict::Unreadable(first.to_string())
}

/// The prompt for the verification turn.
///
/// States the claim, the directory and the exact reply format. The tool budget
/// is left to the caller: the checker is told to look, not to change anything,
/// and the caller restricts the tools to match.
///
/// The *named paths* matter as much as `dir`. A ticket whose work lives outside
/// its own directory (`/tmp/sv-b/greet.sh`) was checked by looking
/// only at the ticket's work dir, where nothing about the claim exists: the
/// checker spent its whole turn discovering that and answered nothing, which the
/// caller then read as "the work is false" and escalated — two more agents re-did
/// work that was already done. The prompt therefore points at the paths the claim
/// itself names, and says that a path outside `dir` is expected rather than
/// suspicious.
pub fn prompt(claim: &str, dir: &Path) -> String {
    let named = paths_in(claim);
    let outside = if named.is_empty() {
        String::new()
    } else {
        format!(
            "\nThe report names these paths; look at each one that exists, wherever it is:\n{}\n\
             A path outside {dir} is normal — tickets routinely work in a project directory. \
             Judge the claim, not the location.\n",
            named
                .iter()
                .map(|path| format!("  - {path}"))
                .collect::<Vec<_>>()
                .join("\n"),
            dir = dir.display()
        )
    };
    format!(
        "Another agent was asked to do the work below. It reports:\n\n\
         --- its report ---\n{claim}\n--- end of report ---\n\n\
         Check whether that report is true, by looking at the artifacts yourself \
         (the working directory is {dir}).{outside}\n\
         Resolve relative paths against that directory. \
         If the report names a test command and run_check is available, re-run that command \
         there and check its actual exit status and pass/fail counts; use read-only git \
         commands with run_check to verify the changed-file scope.\n\
         Do not change anything; this is a check, not a repair. Answer with exactly one of \
         these two words on the first line:\n\
         {CONFIRMED} — the work described is present\n\
         {REFUTED} — it is not, or only partly\n\
         Then, on the following lines, say what you looked at and what you found.",
        dir = dir.display()
    )
}

/// Absolute paths a claim mentions, in order, de-duplicated.
///
/// Only absolute paths are taken: a claim full of relative names ("greet.sh")
/// would point the checker at whatever happens to be in its own directory, which
/// is worse than not pointing at all. A path is kept when it starts with `/` and
/// contains no whitespace, which is what a report quotes verbatim.
pub fn paths_in(claim: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for raw in claim.split(|ch: char| {
        ch.is_whitespace()
            || ch.is_ascii_punctuation() && ch != '/' && ch != '.' && ch != '-' && ch != '_'
    }) {
        let trimmed = raw.trim_end_matches(['.', ',', ')', ']', '`', '"', '\'']);
        if !trimmed.starts_with('/') || trimmed.len() < 2 {
            continue;
        }
        // A path with no file-like tail (a bare `/home`) still helps: it is a
        // place to look. Keep both, de-duplicated, in the order stated.
        if !found.iter().any(|seen| seen == trimmed) {
            found.push(trimmed.to_string());
        }
    }
    found.truncate(12);
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_built_in_report_is_accepted_and_an_external_one_is_not() {
        // The regression: an external agent's prose was reported as done
        // without anything checking it.
        assert_eq!(trust("aish"), Trust::Accepted);
        assert_eq!(trust("aish-exec"), Trust::Accepted);
        assert_eq!(trust("claude"), Trust::Verify);
        assert_eq!(trust("omp"), Trust::Verify);
    }

    #[test]
    fn nothing_to_check_when_no_worker_has_run() {
        assert_eq!(trust(""), Trust::Accepted);
    }

    #[test]
    fn a_confirmation_is_read_from_the_first_line() {
        assert_eq!(parse_verdict("VERIFIED"), Verdict::Confirmed);
        assert_eq!(
            parse_verdict("VERIFIED\nI listed the directory and found the file."),
            Verdict::Confirmed
        );
    }

    #[test]
    fn a_refutation_carries_its_reason() {
        let verdict = parse_verdict("NOT VERIFIED\nsrc/api/refresh.ts does not exist");
        match verdict {
            Verdict::Refuted(why) => assert!(why.contains("refresh.ts"), "{why}"),
            other => panic!("expected Refuted, got {other:?}"),
        }
    }

    #[test]
    fn not_verified_is_not_mistaken_for_verified() {
        // `VERIFIED` is a substring of `NOT VERIFIED`; checking the positive
        // first would call every refutation a pass.
        assert!(!parse_verdict("NOT VERIFIED").is_confirmed());
    }

    #[test]
    fn a_rambling_answer_that_mentions_verified_is_not_a_pass() {
        // Only the first line counts, so a checker that says "I could not
        // decide whether this is VERIFIED" is not scored as confirming.
        let verdict = parse_verdict("I could not decide whether this is VERIFIED.");
        assert!(matches!(verdict, Verdict::Unreadable(_)), "{verdict:?}");
        assert!(!verdict.is_confirmed());
    }

    #[test]
    fn an_empty_check_is_not_a_pass() {
        let verdict = parse_verdict("   \n\n");
        assert!(matches!(verdict, Verdict::Unreadable(_)), "{verdict:?}");
        assert!(!verdict.is_confirmed());
        assert!(verdict.reason().is_some());
    }

    #[test]
    fn the_prompt_names_the_directory_the_claim_and_the_two_words() {
        let text = prompt("I created refresh.ts", &PathBuf::from("/work/tk-1"));
        assert!(text.contains("/work/tk-1"), "{text}");
        assert!(text.contains("I created refresh.ts"), "{text}");
        assert!(text.contains(CONFIRMED), "{text}");
        assert!(text.contains(REFUTED), "{text}");
        assert!(
            text.contains("Resolve relative paths against that directory"),
            "{text}"
        );
        assert!(text.contains("run_check"), "{text}");
        // The checker must not "fix" what it is checking: a repair would make
        // the check meaningless.
        assert!(text.contains("Do not change"), "{text}");
    }

    #[test]
    fn only_a_confirmation_has_no_reason_to_show() {
        assert!(Verdict::Confirmed.reason().is_none());
        assert!(Verdict::Refuted("missing".into()).reason().is_some());
    }

    #[test]
    fn the_check_is_pointed_at_the_paths_the_claim_names() {
        // Observed live: omp created `/tmp/sv-b/greet.sh` and the
        // checker was told to look only at the ticket's work dir, where nothing
        // about the claim exists. It burned its whole turn and answered nothing,
        // which escalated into two more agents redoing the work.
        let claim = "did: created and ran /tmp/sv-b/greet.sh; stdout `hello`";
        let text = prompt(claim, &PathBuf::from("/work/tk-1"));
        assert!(
            text.contains("/tmp/sv-b/greet.sh"),
            "the claim's own path must be quoted at the checker: {text}"
        );
        assert!(
            text.contains("outside"),
            "a path outside the work dir must be stated as normal: {text}"
        );
    }

    #[test]
    fn a_claim_without_paths_keeps_the_prompt_free_of_a_path_list() {
        let text = prompt("rotated the token", &PathBuf::from("/work/tk-2"));
        assert!(text.contains("/work/tk-2"), "{text}");
        assert!(!text.contains("The report names these paths"), "{text}");
    }

    #[test]
    fn named_paths_are_deduplicated_and_bounded() {
        let claim = "/a/b /a/b /c/d /e/f";
        assert_eq!(paths_in(claim), vec!["/a/b", "/c/d", "/e/f"]);
        // Relative names are not paths the checker could stand on.
        assert!(paths_in("greet.sh report.md").is_empty());
        let many: String = (0..30).map(|n| format!("/p/{n} ")).collect();
        assert_eq!(paths_in(&many).len(), 12, "the list is bounded");
    }
}
