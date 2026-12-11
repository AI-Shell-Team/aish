//! Turning a planner's answer into tickets.
//!
//! A large request is first run through a planning turn, whose answer is a
//! dependency graph of small steps. That answer is model output, so it is
//! parsed defensively: anything ambiguous is refused outright rather than
//! half-accepted, because a partially applied plan is work nobody asked for and
//! a wrong edge silently reorders a person's day.
//!
//! The accepted shape is one of:
//!
//! ```text
//! {"tickets": [{"id": "a", "title": "...", "prompt": "...",
//!               "depends_on": [], "priority": 1, "acceptance": ["..."]}]}
//! ```
//!
//! or the same array without the wrapping object (fenced or bare). Unknown keys
//! are ignored so a chatty model adding `"notes"` is not a rejection.

use std::collections::{HashMap, HashSet};

/// One step of a plan, as the parser hands it to the supervisor.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanStep {
    /// The planner's name for the step, unique within the plan.
    pub id: String,
    /// One line the panel shows.
    pub title: String,
    /// The text handed to the step's worker.
    pub prompt: String,
    /// Ids of steps that must finish first.
    pub depends_on: Vec<String>,
    /// Dispatch order among ready steps: higher runs first.
    pub priority: u8,
    /// Criteria the result must meet.
    pub acceptance: Vec<String>,
}

/// Why an answer is not a usable plan.
///
/// Each variant is a different defect, so a caller that logs why it fell back to
/// a single ticket names the actual problem instead of "bad plan". No variant is
/// recoverable in part: a plan is applied whole or not at all.
///
/// The variants are not `Copy`: `UnknownDependency` carries the offending edge
/// so the person (and the model reading the error line back) can see *which*
/// reference failed. A message that only said "an unknown step" left a planner
/// with no way to correct itself, and one bad reference refused the whole plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// No JSON value, or one that is not a plan's shape (a string, a scalar).
    NotJson,
    /// A well-formed plan with no steps: there is nothing to do, which is not
    /// an empty shopping list but a failed planning turn.
    Empty,
    /// A step without a name: the graph has no node to point at.
    MissingId,
    /// Two steps share a name, so `depends_on` would be ambiguous.
    DuplicateId,
    /// A step depends on a name no step declares.
    ///
    /// `dep` may legitimately name an Agenda ticket, which this crate cannot
    /// see: the plan parser only knows the steps in front of it. A caller that
    /// holds the board (the shell's planner round) filters those references
    /// before parsing; one that does not gets this reason naming the edge.
    UnknownDependency {
        /// The step whose `depends_on` carries the bad reference.
        step: String,
        /// The reference that resolves to nothing.
        dep: String,
    },
    /// The edges form a cycle, including a step depending on itself: nothing
    /// in the loop could ever start.
    Cycle,
}

impl PlanError {
    /// One line for a log or a panel.
    ///
    /// The `UnknownDependency` line names both ends of the edge and states the
    /// two id spaces a reference may use, so a model that reads it back can
    /// repair the plan instead of repeating the same mistake.
    pub fn reason(&self) -> String {
        match self {
            PlanError::NotJson => "the answer was not a JSON plan".to_string(),
            PlanError::Empty => "the plan has no steps".to_string(),
            PlanError::MissingId => "a step has no id".to_string(),
            PlanError::DuplicateId => "two steps share an id".to_string(),
            PlanError::UnknownDependency { step, dep } => format!(
                "step \"{step}\" depends on \"{dep}\"; depends_on may only reference ids defined in this same plan or tickets on the Agenda"
            ),
            PlanError::Cycle => "the dependencies form a cycle".to_string(),
        }
    }
}

/// Read a planner's answer, or nothing when it is not a usable plan.
///
/// Every rejection is total: an empty plan, a repeated id, an edge to a step
/// that does not exist, and a cycle all return `None`, never a repaired plan.
/// Use [`parse_plan_detailed`] when the reason matters.
pub fn parse_plan(text: &str) -> Option<Vec<PlanStep>> {
    parse_plan_detailed(text).ok()
}

/// [`parse_plan`], with the defect named.
///
/// Dependency references are resolved against this plan's own step ids only.
/// Use [`parse_plan_with_known`] when the caller also holds board ids a
/// reference may legitimately name.
pub fn parse_plan_detailed(text: &str) -> Result<Vec<PlanStep>, PlanError> {
    parse_plan_with_known(text, &[] as &[String])
}

/// [`parse_plan_detailed`], told which ids outside the plan are legal edges.
///
/// A planner may name a ticket that is already on the Agenda as a prerequisite
/// of new work. That ticket is not a step of the reply, so this crate cannot
/// see it — the caller with the board passes the ids it knows. Everything else
/// is still strict: an empty plan, a repeated id, a cycle and a reference that
/// resolves to neither space are refused whole.
///
/// The known set is compared by exact string equality, so a caller must pass
/// ticket ids (`tk-…`), never session ids — a session is not work a new step
/// can wait on.
pub fn parse_plan_with_known<S: AsRef<str>>(
    text: &str,
    known: &[S],
) -> Result<Vec<PlanStep>, PlanError> {
    let body = json_body(text).ok_or(PlanError::NotJson)?;
    let raw = read_steps(body).ok_or(PlanError::NotJson)?;
    let steps: Vec<PlanStep> = raw
        .into_iter()
        .map(|step| PlanStep {
            id: step.id.trim().to_string(),
            title: step.title.trim().to_string(),
            prompt: step.prompt.trim().to_string(),
            depends_on: step
                .depends_on
                .into_iter()
                .map(|dep| dep.trim().to_string())
                .collect(),
            priority: step.priority.clamp(0, i64::from(u8::MAX)) as u8,
            acceptance: step
                .acceptance
                .into_iter()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect(),
        })
        .collect();
    validate_with_known(&steps, known)?;
    Ok(steps)
}

/// Validate a plan whose edges may also name ids `known` holds.
///
/// `known` is an external id space (Agenda tickets): its entries are legal
/// edge targets but never nodes of this plan, so they contribute no cycle.
pub(crate) fn validate_with_known<S: AsRef<str>>(
    steps: &[PlanStep],
    known: &[S],
) -> Result<(), PlanError> {
    if steps.is_empty() {
        return Err(PlanError::Empty);
    }
    let mut ids: HashSet<&str> = HashSet::new();
    for step in steps {
        if step.id.is_empty() {
            return Err(PlanError::MissingId);
        }
        if !ids.insert(step.id.as_str()) {
            return Err(PlanError::DuplicateId);
        }
    }
    let known: HashSet<&str> = known.iter().map(AsRef::as_ref).collect();
    for step in steps {
        for dep in &step.depends_on {
            if !ids.contains(dep.as_str()) && !known.contains(dep.as_str()) {
                // Name the first offending edge: one message is enough to
                // repair the plan, and naming every edge would turn a schema
                // error into a wall of text in CHAT.
                return Err(PlanError::UnknownDependency {
                    step: step.id.clone(),
                    dep: dep.clone(),
                });
            }
        }
    }
    if has_cycle(steps) {
        return Err(PlanError::Cycle);
    }
    Ok(())
}

/// Whether the declared edges contain a cycle (including a self-edge).
fn has_cycle(steps: &[PlanStep]) -> bool {
    // 0 = unvisited, 1 = on the current path, 2 = finished.
    let mut marks: HashMap<&str, u8> = HashMap::new();
    fn visit<'a>(
        id: &'a str,
        by_id: &HashMap<&'a str, &'a PlanStep>,
        marks: &mut HashMap<&'a str, u8>,
    ) -> bool {
        match marks.get(id) {
            Some(1) => return true,
            Some(2) => return false,
            _ => {}
        }
        marks.insert(id, 1);
        if let Some(step) = by_id.get(id) {
            for dep in &step.depends_on {
                if visit(dep.as_str(), by_id, marks) {
                    return true;
                }
            }
        }
        marks.insert(id, 2);
        false
    }
    let by_id: HashMap<&str, &PlanStep> =
        steps.iter().map(|step| (step.id.as_str(), step)).collect();
    steps
        .iter()
        .any(|step| visit(step.id.as_str(), &by_id, &mut marks))
}

/// The first JSON value inside `text`, fenced or bare.
///
/// The fence is optional and its language tag is ignored; prose around the
/// value is dropped by reading exactly one value and ignoring the rest. Only
/// the first value is considered: a model that writes two plans gets neither.
fn json_body(text: &str) -> Option<serde_json::Value> {
    let inner = match text.find("```") {
        Some(fence_start) => {
            let after = &text[fence_start + 3..];
            let fence_end = after.find("```")?;
            let block = &after[..fence_end];
            // Drop the language tag on the fence's own line.
            match block.find('\n') {
                Some(newline) if !block[..newline].contains(['{', '[']) => &block[newline + 1..],
                _ => block,
            }
        }
        None => text,
    };
    let start = inner.find(['{', '['])?;
    let mut de = serde_json::Deserializer::from_str(&inner[start..]);
    serde::Deserialize::deserialize(&mut de).ok()
}

#[derive(serde::Deserialize)]
struct RawPlan {
    #[serde(default)]
    tickets: Vec<RawStep>,
}

#[derive(serde::Deserialize)]
struct RawStep {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    prompt: String,
    // The planner prompt names the edges `prereqs`; the domain names them
    // `prereqs` too. `depends_on` is the documented shape, so both are read.
    #[serde(default, alias = "prereqs", alias = "dependsOn")]
    depends_on: Vec<String>,
    // Read wide and clamped: a model writing `priority: 300` is chatty, not
    // wrong, and refusing the whole plan over it would lose the graph.
    #[serde(default)]
    priority: i64,
    #[serde(default)]
    acceptance: Vec<String>,
}

fn read_steps(body: serde_json::Value) -> Option<Vec<RawStep>> {
    if body.is_array() {
        return serde_json::from_value::<Vec<RawStep>>(body).ok();
    }
    let plan: RawPlan = serde_json::from_value(body).ok()?;
    Some(plan.tickets)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "```json
{\"tickets\": [
  {\"id\": \"scan\", \"title\": \"Scan the tree\", \"prompt\": \"list every crate\",
   \"depends_on\": [], \"priority\": 2, \"acceptance\": [\"a list exists\"]},
  {\"id\": \"fix\", \"title\": \"Fix what broke\", \"prompt\": \"fix the failing crates\",
   \"depends_on\": [\"scan\"], \"priority\": 1, \"acceptance\": []}
]}
```";

    #[test]
    fn a_fenced_plan_is_read_with_its_graph_and_priority() {
        let steps = parse_plan(VALID).expect("valid plan");
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].id, "scan");
        assert_eq!(steps[0].priority, 2);
        assert_eq!(steps[0].acceptance, vec!["a list exists".to_string()]);
        assert!(steps[0].depends_on.is_empty());
        assert_eq!(steps[1].depends_on, vec!["scan".to_string()]);
    }

    #[test]
    fn a_bare_array_with_unknown_keys_is_accepted() {
        let text = r#"[{"id":"a","title":"t","prompt":"p","notes":"ignore me"},
                       {"id":"b","title":"u","prompt":"q","depends_on":["a"]}]"#;
        let steps = parse_plan(text).expect("bare array");
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1].depends_on, vec!["a".to_string()]);
    }

    #[test]
    fn prose_around_the_value_is_ignored() {
        let text = "Here is the plan:\n```json\n{\"tickets\":[{\"id\":\"a\",\"title\":\"t\",\
                    \"prompt\":\"p\"}]}\n```\nThat should do it.";
        assert_eq!(parse_plan(text).expect("plan").len(), 1);
    }

    #[test]
    fn nested_braces_and_trailing_prose_do_not_confuse_the_reader() {
        let text = "Plan follows.\n{\"meta\":{\"steps\":2},\"tickets\":[{\"id\":\"a\",\
                    \"title\":\"t\",\"prompt\":\"p\"}]}\nDone — 1 step.";
        let steps = parse_plan(text).expect("plan");
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].id, "a");
    }

    #[test]
    fn a_diamond_is_not_mistaken_for_a_cycle() {
        let text = r#"{"tickets":[
            {"id":"root","title":"r","prompt":"p"},
            {"id":"left","title":"l","prompt":"p","depends_on":["root"]},
            {"id":"right","title":"g","prompt":"p","depends_on":["root"]},
            {"id":"join","title":"j","prompt":"p","depends_on":["left","right"]}]}"#;
        let steps = parse_plan(text).expect("diamond is valid");
        assert_eq!(steps.len(), 4);
        assert_eq!(
            steps[3].depends_on,
            vec!["left".to_string(), "right".to_string()]
        );
    }

    #[test]
    fn prereqs_is_read_as_depends_on() {
        let text = r#"{"tickets":[{"id":"a","title":"t","prompt":"p"},
                                  {"id":"b","title":"u","prompt":"q","prereqs":["a"]}]}"#;
        let steps = parse_plan(text).expect("plan");
        assert_eq!(steps[1].depends_on, vec!["a".to_string()]);
    }

    #[test]
    fn an_empty_plan_is_rejected() {
        assert!(parse_plan(r#"{"tickets":[]}"#).is_none());
        assert!(parse_plan("[]").is_none());
        assert!(parse_plan("no json here").is_none());
    }

    #[test]
    fn a_repeated_id_is_rejected() {
        let text = r#"{"tickets":[{"id":"a","title":"t","prompt":"p"},
                                  {"id":"a","title":"u","prompt":"q"}]}"#;
        assert!(parse_plan(text).is_none());
    }

    #[test]
    fn an_edge_to_an_unknown_step_is_rejected() {
        let text = r#"{"tickets":[{"id":"a","title":"t","prompt":"p","depends_on":["ghost"]}]}"#;
        assert!(parse_plan(text).is_none());
    }

    #[test]
    fn a_cycle_is_rejected() {
        let text = r#"{"tickets":[{"id":"a","title":"t","prompt":"p","depends_on":["b"]},
                                  {"id":"b","title":"u","prompt":"q","depends_on":["a"]}]}"#;
        assert!(parse_plan(text).is_none());
        let self_edge = r#"{"tickets":[{"id":"a","title":"t","prompt":"p","depends_on":["a"]}]}"#;
        assert!(parse_plan(self_edge).is_none());
    }

    #[test]
    fn the_rejections_stay_distinct() {
        // Same shape, different defects: each must fail on its own reason, so
        // that a fix to one cannot mask another.
        let nothing = "no json here";
        let empty = r#"{"tickets":[]}"#;
        let missing_id = r#"{"tickets":[{"prompt":"p"}]}"#;
        let duplicates = r#"{"tickets":[{"id":"a"},{"id":"a"}]}"#;
        let unknown = r#"{"tickets":[{"id":"a","depends_on":["nope"]}]}"#;
        let cyclic = r#"{"tickets":[{"id":"a","depends_on":["b"]},{"id":"b","depends_on":["a"]}]}"#;
        for (text, expected) in [
            (nothing, PlanError::NotJson),
            (empty, PlanError::Empty),
            (missing_id, PlanError::MissingId),
            (duplicates, PlanError::DuplicateId),
            (
                unknown,
                PlanError::UnknownDependency {
                    step: "a".to_string(),
                    dep: "nope".to_string(),
                },
            ),
            (cyclic, PlanError::Cycle),
        ] {
            assert_eq!(parse_plan_detailed(text).unwrap_err(), expected, "{text}");
            assert!(parse_plan(text).is_none(), "{text}");
        }
        // The set of reasons is what makes the outcomes distinct, so no two
        // defects may share one.
        let reasons: HashSet<String> = [
            PlanError::NotJson,
            PlanError::Empty,
            PlanError::MissingId,
            PlanError::DuplicateId,
            PlanError::UnknownDependency {
                step: "a".to_string(),
                dep: "nope".to_string(),
            },
            PlanError::Cycle,
        ]
        .into_iter()
        .map(|error| error.reason())
        .collect();
        assert_eq!(reasons.len(), 6);
    }

    #[test]
    fn an_unknown_dependency_names_both_ends_and_the_allowed_id_spaces() {
        // A planner that only reads "unknown dependency" has no way to repair
        // the plan; the reason has to name the edge and the two id spaces a
        // reference may use (this reply's steps, or Agenda tickets).
        let text = r#"{"tickets":[{"id":"b","title":"t","prompt":"p","depends_on":["ghost"]}]}"#;
        let error = parse_plan_detailed(text).unwrap_err();
        let reason = error.reason();
        assert!(reason.contains("\"b\""), "{reason}");
        assert!(reason.contains("\"ghost\""), "{reason}");
        assert!(reason.contains("Agenda"), "{reason}");
        assert!(reason.contains("same plan"), "{reason}");
    }

    #[test]
    fn a_reference_to_a_board_ticket_is_legal_when_the_caller_names_it() {
        // The planner may wait on work already on the Agenda, which is not a
        // step of this reply; the caller with the board supplies that id space.
        let text = r#"{"tickets":[{"id":"b","title":"t","prompt":"p","depends_on":["tk-plan-abc","a"]},
                                   {"id":"a","title":"u","prompt":"q","depends_on":[]}]}"#;
        assert!(
            parse_plan_detailed(text).is_err(),
            "unknown without the board"
        );
        let known = vec!["tk-plan-abc".to_string()];
        let steps = parse_plan_with_known(text, &known).expect("the board id is legal");
        assert_eq!(steps[0].depends_on, vec!["tk-plan-abc", "a"]);
        // The external id is not a node of this plan, so it contributes no
        // cycle; the plan's own edges are still checked.
        let cyclic = r#"{"tickets":[{"id":"b","title":"t","prompt":"p","depends_on":["tk-plan-abc","a"]},
                                     {"id":"a","title":"u","prompt":"q","depends_on":["b"]}]}"#;
        assert_eq!(
            parse_plan_with_known(cyclic, &known).unwrap_err(),
            PlanError::Cycle
        );
    }
}
