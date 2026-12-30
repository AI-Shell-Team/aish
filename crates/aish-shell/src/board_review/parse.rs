use super::*;

/// Validate one review reply.
///
/// The body is [`parse_reply`](crate::board_brain::parse_reply)'s job — one
/// validator, one set of limits, shared with the conversational path — and this
/// function only adds the one field a review has and a chat turn does not:
/// `accept`. It is read leniently (absent means "not accepted"), because the
/// safe direction for finished work is to leave the card on the board.
///
/// `accept = true` is what lets a terse verdict through: a round that decides
/// the work is done and says nothing else has still answered the question it was
/// asked, while a round with no verdict, no words and no steps has answered
/// nothing and stays an error.
///
/// Unlike a conversational turn, a review may **not** answer in prose: its
/// answer is a decision (`accept`), and prose carries none. Accepting on a
/// sentence would end a ticket nobody judged, and handing back on one would
/// invent an instruction the model never gave, so a body-less reply is refused
/// here rather than read as "not accepted".
pub fn parse_review(raw: &str) -> Result<ReviewReply, String> {
    let Some(body) = crate::board_brain::response_json_body(raw)? else {
        // No object at all. Unlike a conversational turn, a review may not
        // answer in prose — its answer is a decision, and a sentence carries
        // none — but a sentence that *wraps* an action is a different defect
        // and gets the conversational path's diagnostic: the model promised
        // structure and buried it, so the fix is the same one the chat path
        // names ("as the whole reply or inside one ```json block").
        if crate::board_brain::embeds_action(raw) {
            return Err(
                "supervisor response embeds a JSON action outside a json fence; return it as the whole reply or inside one ```json block, or send words only"
                    .into(),
            );
        }
        return Err("supervisor review reply has no JSON object".into());
    };
    #[derive(serde::Deserialize)]
    struct Verdict {
        #[serde(default)]
        accept: bool,
        /// One entry per acceptance criterion, in the ticket's order.
        ///
        /// Read leniently: an older model that does not send it produces an
        /// empty list, and [`enforce_acceptance`] then refuses to accept a
        /// ticket that listed criteria. Refusing loudly beats accepting on a
        /// guess, and it is the same direction the `accept` field defaults to.
        #[serde(default)]
        acceptance: Vec<serde_json::Value>,
    }
    // A body that was found (a bare object or a `json` fence) has promised to be
    // JSON, so a malformed one is an error here rather than something the
    // conversational path could accept as prose: "not accepted, and here is the
    // instruction" would hand a sentence the model never judged to the worker.
    // An *absent* `accept` is still the lenient read (`false`), which is what
    // keeps a card on the board.
    let verdict: Verdict = serde_json::from_str(body).map_err(|err| {
        format!(
            "invalid supervisor review object at line {}, column {}",
            err.line(),
            err.column()
        )
    })?;
    let accept = verdict.accept;
    let criteria = read_criteria(&verdict.acceptance)?;
    let reply = crate::board_brain::parse_reply_allowing(body, accept)?;
    Ok(ReviewReply {
        accept,
        reply,
        criteria,
    })
}

/// Read the per-criterion verdicts of a review reply.
///
/// The accepted shapes are one object per entry
/// (`{"criterion":"…","met":true,"evidence":"…"}`) or a bare `true`/`false`
/// paired with the ticket's own order (a model that only had to answer yes/no).
/// Anything else is a review that cannot be checked, which the caller treats as
/// a refusal to accept rather than as a pass.
pub(crate) fn read_criteria(values: &[serde_json::Value]) -> Result<Vec<CriterionVerdict>, String> {
    let mut out = Vec::with_capacity(values.len());
    for value in values.iter().take(MAX_CRITERIA) {
        match value {
            serde_json::Value::Bool(met) => out.push(CriterionVerdict {
                criterion: String::new(),
                met: *met,
                evidence: String::new(),
            }),
            serde_json::Value::Object(map) => {
                let text = |key: &str| {
                    map.get(key)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                };
                out.push(CriterionVerdict {
                    criterion: bounded(text("criterion"), 500).to_string(),
                    met: map
                        .get("met")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    evidence: bounded(text("evidence"), 400).to_string(),
                });
            }
            other => {
                return Err(format!(
                    "supervisor review criterion is neither an object nor a boolean: {other}"
                ))
            }
        }
    }
    Ok(out)
}
