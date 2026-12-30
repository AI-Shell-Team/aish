use super::*;

/// Refuse an acceptance the criteria do not support.
///
/// The model's `accept` is one bit about a whole report, while the ticket's
/// contract may be a list. This is the join between them, and it is the only
/// place that decides a ticket may end:
///
/// * no criteria listed → the round's verdict stands, judged against the goal;
/// * criteria listed and none of them marked → the verdict cannot be checked,
///   so it does not end the ticket;
/// * criteria listed and any one unmet, unaccounted for, or marking a different
///   text than the ticket stated → not accepted, whatever `accept` said.
///
/// The criterion text is compared against the ticket's own, so a reviewer cannot
/// pass by answering a question it invented. A mismatch is reported rather than
/// silently repaired: the person reading CHAT should see that the check itself
/// was unsound.
pub fn enforce_acceptance(event: &ReviewEvent, reply: &ReviewReply) -> AcceptanceCheck {
    let budget_exhausted = event.card_is_budget_notice();
    // A turn-budget notice carries no result: the worker stopped mid-task, so
    // every criterion is unevidenced by construction. Judging it item by item
    // would refuse all of them and hand the identical task back, which is the
    // loop this branch breaks — the verdict is "not accepted" whatever the
    // model said, and the handback is the narrowed list of what remains (see
    // [`AcceptanceCheck::brief`]). Criteria are quoted verbatim so the worker
    // is asked for exactly the ticket's own words; a ticket that listed none
    // is narrowed to its goal.
    //
    // This runs before the `acceptance.is_empty()` short-circuit on purpose:
    // accepting a report that only says "ran out of budget" would end work
    // nobody did, and a ticket without criteria is exactly where that mistake
    // would otherwise pass unchecked.
    if budget_exhausted {
        let gaps = if event.acceptance.is_empty() {
            vec![format!("完成工单目标：{}", event.goal.trim())]
        } else {
            event
                .acceptance
                .iter()
                .enumerate()
                .map(|(index, item)| format!("第 {} 项：{}", index + 1, item.trim()))
                .collect()
        };
        return AcceptanceCheck {
            accept: false,
            gaps,
            budget_exhausted,
        };
    }
    if event.acceptance.is_empty() {
        let gaps = if reply.accept {
            Vec::new()
        } else {
            vec![format!(
                "完成工单目标：{}",
                if event.goal.trim().is_empty() {
                    event.title.trim()
                } else {
                    event.goal.trim()
                }
            )]
        };
        return AcceptanceCheck {
            accept: reply.accept,
            gaps,
            budget_exhausted,
        };
    }
    // The reviewer AI owns the acceptance decision. Per-criterion verdicts are
    // advisory evidence for CHAT and the handback instruction, never a
    // mechanical veto that can override an AI's accept=true.
    if reply.accept {
        return AcceptanceCheck {
            accept: true,
            gaps: Vec::new(),
            budget_exhausted,
        };
    }
    let mut gaps = Vec::new();
    for (index, expected) in event.acceptance.iter().enumerate() {
        match reply.criteria.get(index) {
            None => gaps.push(format!("第 {} 项未核对：{}", index + 1, expected.trim())),
            Some(judged) if !judged.met => {
                let evidence = judged.evidence.trim();
                if wants_full_text(expected) {
                    match saved_report_evidence(&event.card) {
                        SavedReport::PathAndLines => continue,
                        SavedReport::PathOnly => {
                            gaps.push(format!(
                                "第 {} 项要求完整原文：报告给了落盘路径但没给关键行（在路径旁写出决定性的那几行即可）：{}",
                                index + 1,
                                expected.trim()
                            ));
                            continue;
                        }
                        SavedReport::None => {
                            gaps.push(format!(
                                "第 {} 项要求完整原文：报告被截断，且未给出落盘路径（work 目录内 report.md 或 report.txt）与关键行：{}",
                                index + 1,
                                expected.trim()
                            ));
                            continue;
                        }
                    }
                }
                gaps.push(if evidence.is_empty() {
                    format!("第 {} 项未通过：{}", index + 1, expected.trim())
                } else {
                    format!(
                        "第 {} 项未通过：{}（{evidence}）",
                        index + 1,
                        expected.trim()
                    )
                });
            }
            Some(judged) => {
                let stated = judged.criterion.trim();
                if !stated.is_empty() && !same_criterion(stated, expected) {
                    // Wording different from the ticket is advisory only; the
                    // AI's accept decision above is authoritative.
                    gaps.push(format!("第 {} 项：{}", index + 1, expected.trim()));
                }
            }
        }
    }
    if gaps.is_empty() {
        gaps.push(format!(
            "完成工单目标：{}",
            if event.goal.trim().is_empty() {
                event.title.trim()
            } else {
                event.goal.trim()
            }
        ));
    }
    AcceptanceCheck {
        accept: false,
        gaps,
        budget_exhausted,
    }
}

/// Whether a criterion asks for a report's full text rather than a result.
///
/// Three shapes occur in practice: an English criterion ("full command output
/// inline"), a Chinese one ("完整原文"), and a paraphrase of either. Matching
/// on the words the request is made of keeps the rule declarative — a report
/// that names a saved file is only excused when the criterion really did ask
/// for text nobody could fit in a bounded card.
pub(crate) fn wants_full_text(criterion: &str) -> bool {
    let lowered = criterion.to_lowercase();
    // Deliberately not a bare "inline": a criterion about an inline comment or
    // an inline constant is a code property, not a request for a whole report,
    // and excusing it would accept work nobody evidenced.
    const MARKERS: [&str; 12] = [
        "full output",
        "full text",
        "full command output",
        "entire output",
        "complete output",
        "output inline",
        "text inline",
        "verbatim",
        "完整原文",
        "完整输出",
        "完整日志",
        "全文",
    ];
    MARKERS.iter().any(|marker| lowered.contains(marker))
}

/// What a report says about the file it saved its full output to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SavedReport {
    /// The report names the file and quotes the decisive lines beside it.
    PathAndLines,
    /// The report names the file but quotes nothing from it.
    PathOnly,
    /// The report names no saved file at all.
    None,
}

/// Byte offset of `needle` in `haystack`, compared after lowercasing, without
/// ever indexing the original with an offset taken from a lowered copy.
///
/// `to_lowercase` can change a character's UTF-8 length (U+212A KELVIN SIGN is
/// three bytes and lowercases to a one-byte `k`), so a byte offset found in the
/// lowered string is not a valid boundary in the original and slicing there
/// panics. This walks the original by characters instead and folds only a
/// needle-length window at a time; the returned offset is always a char
/// boundary of `haystack`.
pub(crate) fn find_folded(haystack: &str, needle: &str) -> Option<usize> {
    let width = needle.chars().count();
    haystack.char_indices().find_map(|(index, _)| {
        haystack[index..]
            .chars()
            .take(width)
            .flat_map(char::to_lowercase)
            .eq(needle.chars())
            .then_some(index)
    })
}

/// Read the saved-report evidence out of a card.
///
/// The convention is `report.md` / `report.txt` under the ticket's own work
/// directory (`Supervisor::ticket_dir`), and the rework brief tells the worker
/// to write it there (`card::rework_input`). A review cannot stat the file — a
/// round has no tools — so the *declaration* is what is checked here, and the
/// card's own text is searched: a report that names the path in prose but files
/// it under a different criterion has still produced it.
///
/// "Decisive lines" are the report's own words next to the path: any non-empty
/// content after the name on the same line or on the following lines. A bare
/// path with nothing after it is [`SavedReport::PathOnly`] — the file exists,
/// but the card still does not say what it proves.
pub(crate) fn saved_report_evidence(card: &str) -> SavedReport {
    const NAMES: [&str; 2] = ["report.md", "report.txt"];
    let Some((start, name)) = NAMES
        .iter()
        .filter_map(|name| find_folded(card, name).map(|at| (at, *name)))
        .min_by_key(|(at, _)| *at)
    else {
        return SavedReport::None;
    };
    let after = &card[start + name.len()..];
    let decisive = after.lines().any(|line| {
        !line
            .trim_matches(|ch: char| {
                ch.is_whitespace() || ch.is_ascii_punctuation() || "：:，,。".contains(ch)
            })
            .is_empty()
    });
    if decisive {
        SavedReport::PathAndLines
    } else {
        SavedReport::PathOnly
    }
}

/// Whether a reviewer's restatement means the ticket's own criterion.
///
/// Compared after collapsing whitespace and ignoring a trailing full stop: a
/// model that copies a criterion usually adds nothing, and refusing an acceptance
/// over a period would train the person to ignore the refusal. Anything looser
/// (a paraphrase, a prefix) would let a reviewer pass itself.
pub(crate) fn same_criterion(stated: &str, expected: &str) -> bool {
    fn normalise(text: &str) -> String {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end_matches(['.', '。', ';', '；'])
            .to_lowercase()
    }
    normalise(stated) == normalise(expected)
}

/// The outcome of checking a verdict against the ticket's criteria.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptanceCheck {
    /// Whether the verdict may end the ticket.
    pub accept: bool,
    /// Why it may not, one sentence per criterion, in the ticket's order.
    pub gaps: Vec<String>,
    /// Whether the card being judged was a turn-budget notice rather than a
    /// result.
    ///
    /// A budget-exhausted card has no evidence for any criterion, so the
    /// handback must narrow the task instead of re-sending it: see
    /// [`Self::brief`].
    pub budget_exhausted: bool,
}

impl AcceptanceCheck {
    /// The instruction a worker gets when its report does not evidence the
    /// ticket's criteria.
    ///
    /// Plain text, no CHAT glyph: it becomes a `say` input, and the next turn
    /// carries the previous report (`card::rework_input`), so the cheapest fix
    /// — quoting the evidence that already exists — is available without
    /// re-running anything. It names the criteria by their own words, so the
    /// worker is asked for exactly what the ticket asked for.
    ///
    /// A **budget-exhausted** card is the one case where "re-run it" is the
    /// wrong instruction: the worker stopped because it had no turns left, not
    /// because the work was wrong, so the brief narrows the task to the
    /// criteria that remain and forbids replaying the whole ticket.
    pub fn brief(&self) -> String {
        if self.budget_exhausted {
            return format!(
                "上一轮用尽了轮次预算，任务未完成。不要从头重做，也不要重跑已完成的部分：只补下面这些尚未满足的验收标准，产出最小证据即可（引用已有结果，必要时只跑一次缺失的检查）：\n{}",
                self.gaps
                    .iter()
                    .map(|gap| format!("- {gap}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        format!(
            "复核未通过，报告缺以下证据。证据已在报告或已触及文件里时，只补报告；只有结果缺失、可能过期或被要求重验时才重新执行：\n{}",
            self.gaps
                .iter()
                .map(|gap| format!("- {gap}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    }

    /// One bounded CHAT line naming what is missing.
    ///
    /// The first few gaps are shown and the rest counted: a card with sixteen
    /// unmet criteria would otherwise push everything else out of CHAT, and the
    /// person only needs to know it failed and on what to start.
    pub fn gap_line(&self) -> Option<String> {
        if self.gaps.is_empty() {
            return None;
        }
        const SHOWN: usize = 3;
        let mut text = self
            .gaps
            .iter()
            .take(SHOWN)
            .cloned()
            .collect::<Vec<_>>()
            .join("；");
        if self.gaps.len() > SHOWN {
            text.push_str(&format!("；另 {} 项", self.gaps.len() - SHOWN));
        }
        Some(format!("▲ 验收未逐条通过：{}", bounded(&text, 500)))
    }
}
