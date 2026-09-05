//! Final-plan parsing and the handoff modal's transient state.

use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};

use crate::ui::contract::PlanArtifact;

/// Why a response carried no handoff-ready plan.
///
/// `NoPlanSection` is the ordinary case, not a fault: the plan agent is also a
/// conversational agent, so most responses have no plan heading and must stay
/// silent. The other two mean the model *tried* to end on a plan and the
/// artifact was rejected — those are reported, because a plan sitting in the
/// transcript with no handoff modal and no explanation is indistinguishable
/// from a broken build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanExtractError {
    /// No `## Implementation Plan` heading — an ordinary discussion response.
    NoPlanSection,
    /// A differently-titled H2 follows the plan, so the plan is not final and
    /// handing off would ship a truncated artifact.
    TrailingContentAfterPlan,
    /// The heading is present but the section holds nothing but headings.
    EmptyPlanBody,
}

impl std::fmt::Display for PlanExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPlanSection => f.write_str("no \"## Implementation Plan\" section"),
            Self::TrailingContentAfterPlan => {
                f.write_str("the response continued past \"## Implementation Plan\"")
            }
            Self::EmptyPlanBody => f.write_str("the \"## Implementation Plan\" section is empty"),
        }
    }
}

const PLAN_HEADING: &str = "Implementation Plan";

/// Titles and source offsets of every top-level H2, in document order.
///
/// Collecting first and deciding second is what fixes the original defect: the
/// previous single-pass state machine reused one title buffer across headings,
/// so a plan preceded by any other H2 compared the concatenation of every
/// title seen so far and never matched.
fn h2_headings(response: &str) -> Vec<(String, usize)> {
    let mut headings = Vec::new();
    // Headings cannot nest, so `current` is `Some` only between an H2's start
    // and its end, and no depth counter is needed to know which one we are in.
    let mut current: Option<(String, usize)> = None;

    for (event, range) in Parser::new(response).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H2,
                ..
            }) => current = Some((String::new(), range.start)),
            Event::End(TagEnd::Heading(HeadingLevel::H2)) => {
                if let Some(heading) = current.take() {
                    headings.push(heading);
                }
            }
            Event::Text(text) | Event::Code(text) => {
                if let Some((title, _)) = current.as_mut() {
                    title.push_str(text.as_ref());
                }
            }
            _ => {}
        }
    }

    headings
}

/// Whether a section holds anything besides its own headings.
fn has_body(section: &str) -> bool {
    let mut in_heading = false;
    let mut body = false;

    for event in Parser::new(section) {
        match event {
            Event::Start(Tag::Heading { .. }) => in_heading = true,
            Event::End(TagEnd::Heading(_)) => in_heading = false,
            Event::Text(text) | Event::Code(text) | Event::Html(text) if !in_heading => {
                body |= !text.trim().is_empty();
            }
            _ => {}
        }
    }

    body
}

/// Extract the final H2 implementation-plan section from the exact assistant
/// response. Parser source offsets preserve the authored markdown, including
/// lists, code, links, and formatting, instead of reconstructing rendered UI.
///
/// A repeated `## Implementation Plan` continues the same section rather than
/// ending it: a model that restates the heading is still ending on the plan,
/// and the artifact should span to the end of the response.
pub fn extract_plan_artifact(response: &str) -> Result<PlanArtifact, PlanExtractError> {
    let headings = h2_headings(response);
    let plan = headings
        .iter()
        .position(|(title, _)| title.trim() == PLAN_HEADING)
        .ok_or(PlanExtractError::NoPlanSection)?;

    if headings[plan + 1..]
        .iter()
        .any(|(title, _)| title.trim() != PLAN_HEADING)
    {
        return Err(PlanExtractError::TrailingContentAfterPlan);
    }

    // The plan runs to the end of the response: every later heading repeats the
    // plan heading, so there is no other section to stop at.
    let section = response
        .get(headings[plan].1..)
        .ok_or(PlanExtractError::NoPlanSection)?
        .trim();

    if !has_body(section) {
        return Err(PlanExtractError::EmptyPlanBody);
    }

    PlanArtifact::new(section.to_string()).ok_or(PlanExtractError::EmptyPlanBody)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanHandoffState {
    artifact: PlanArtifact,
    selected: usize,
}

impl PlanHandoffState {
    pub fn new(artifact: PlanArtifact) -> Self {
        Self {
            artifact,
            selected: 0,
        }
    }

    pub fn artifact(&self) -> &PlanArtifact {
        &self.artifact
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn move_selection(&mut self, delta: i32) {
        #[allow(clippy::cast_possible_truncation)] // remainder is in 0..3
        let step = delta.rem_euclid(3) as usize;
        self.selected = (self.selected + step) % 3;
    }

    pub fn select(&mut self, index: usize) {
        self.selected = index.min(2);
    }
}

#[cfg(test)]
mod tests {
    use super::{PlanExtractError, extract_plan_artifact};

    /// The response that shipped the defect: four H2s, the plan preceded by two
    /// other sections and its own heading repeated at the end. Kept verbatim
    /// because both failure modes it exercises were invisible to hand-written
    /// cases — every earlier test either had no preceding H2 or placed the
    /// extra heading after the plan.
    const REAL_PLAN: &str = include_str!("fixtures/plan_with_repeated_heading.md");

    #[test]
    fn extracts_the_authored_final_h2_section_without_reconstructing_markdown() {
        let response = "Notes first.\n\n## Implementation Plan\n\n1. **Edit** src/lib.rs.\n\n- Verify the change.\n";
        let artifact = extract_plan_artifact(response).expect("final plan");
        assert_eq!(
            artifact.markdown(),
            "## Implementation Plan\n\n1. **Edit** src/lib.rs.\n\n- Verify the change."
        );
    }

    /// The buffer defect: titles accumulated across headings, so a plan behind
    /// any other section compared "DecisionsImplementation Plan" and never
    /// matched. Handoff was silently unavailable for every such response.
    #[test]
    fn a_plan_preceded_by_other_sections_still_extracts() {
        let response =
            "## Decisions\n\nowned by the engine\n\n## Implementation Plan\n\nstep one\n";
        let artifact = extract_plan_artifact(response).expect("plan behind other sections");
        assert_eq!(artifact.markdown(), "## Implementation Plan\n\nstep one");
    }

    /// A restated heading is still ending on the plan, so the artifact spans to
    /// the end rather than aborting extraction.
    #[test]
    fn a_repeated_plan_heading_continues_the_same_section() {
        let response = "## Implementation Plan\n\nfirst\n\n## Implementation Plan\n\nsecond\n";
        let artifact = extract_plan_artifact(response).expect("continued plan");
        assert!(artifact.markdown().contains("first"));
        assert!(artifact.markdown().ends_with("second"));
    }

    #[test]
    fn the_captured_response_that_lost_its_handoff_now_extracts() {
        let artifact = extract_plan_artifact(REAL_PLAN).expect("real plan extracts");
        assert!(artifact.markdown().starts_with("## Implementation Plan"));
        // Spans past the repeated heading to the end of the response.
        assert!(artifact.markdown().contains("Directed modules (new)"));
    }

    #[test]
    fn rejections_are_typed_so_the_caller_can_tell_silence_from_failure() {
        assert_eq!(
            extract_plan_artifact("## Summary\n\nanswer"),
            Err(PlanExtractError::NoPlanSection)
        );
        assert_eq!(
            extract_plan_artifact("## Implementation Plan\n\n"),
            Err(PlanExtractError::EmptyPlanBody)
        );
        assert_eq!(
            extract_plan_artifact("## Implementation Plan\n\nplan\n\n## Notes\n\nmore"),
            Err(PlanExtractError::TrailingContentAfterPlan)
        );
    }
}
