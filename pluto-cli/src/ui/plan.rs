//! Final-plan parsing and the handoff modal's transient state.

use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};

use crate::ui::contract::PlanArtifact;

/// Extract the final H2 implementation-plan section from the exact assistant
/// response. Parser source offsets preserve the authored markdown, including
/// lists, code, links, and formatting, instead of reconstructing rendered UI.
pub fn extract_plan_artifact(response: &str) -> Option<PlanArtifact> {
    let mut section_start = None;
    let mut section_end = None;
    let mut in_target_heading = false;
    let mut in_target_section = false;
    let mut heading_text = String::new();
    let mut has_body = false;
    let mut target_depth = 0usize;

    for (event, range) in Parser::new(response).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H2,
                ..
            }) => {
                if in_target_section {
                    return None;
                }
                if section_start.is_none() {
                    section_start = Some(range.start);
                    in_target_heading = true;
                    target_depth = 1;
                }
            }
            Event::Start(Tag::Heading { .. }) if in_target_heading => {
                target_depth = target_depth.saturating_add(1);
            }
            Event::End(TagEnd::Heading(HeadingLevel::H2)) if in_target_heading => {
                if target_depth == 1 {
                    if heading_text.trim() == "Implementation Plan" {
                        in_target_section = true;
                    } else {
                        section_start = None;
                    }
                    in_target_heading = false;
                } else {
                    target_depth = target_depth.saturating_sub(1);
                }
            }
            Event::Text(text) | Event::Code(text) if in_target_heading => {
                heading_text.push_str(text.as_ref());
            }
            Event::Text(text) | Event::Code(text) if section_start.is_some() => {
                has_body |= !text.trim().is_empty();
                if in_target_section {
                    section_end = Some(range.end);
                }
            }
            Event::Html(text) if section_start.is_some() => {
                has_body |= !text.trim().is_empty();
                if in_target_section {
                    section_end = Some(range.end);
                }
            }
            _ if in_target_section => section_end = Some(range.end),
            _ => {}
        }
    }

    let (start, end) = (section_start?, section_end?);
    if !has_body || !response.get(end..)?.trim().is_empty() {
        return None;
    }
    PlanArtifact::new(response.get(start..end)?.trim().to_string())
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
        self.selected = (self.selected as i32 + delta).rem_euclid(3) as usize;
    }

    pub fn select(&mut self, index: usize) {
        self.selected = index.min(2);
    }
}

#[cfg(test)]
mod tests {
    use super::extract_plan_artifact;

    #[test]
    fn extracts_the_authored_final_h2_section_without_reconstructing_markdown() {
        let response = "Notes first.\n\n## Implementation Plan\n\n1. **Edit** src/lib.rs.\n\n- Verify the change.\n";
        let artifact = extract_plan_artifact(response).expect("final plan");
        assert_eq!(
            artifact.markdown(),
            "## Implementation Plan\n\n1. **Edit** src/lib.rs.\n\n- Verify the change."
        );
    }

    #[test]
    fn missing_or_empty_or_nonfinal_sections_do_not_open_handoff() {
        assert!(extract_plan_artifact("## Summary\n\nanswer").is_none());
        assert!(extract_plan_artifact("## Implementation Plan\n\n").is_none());
        assert!(
            extract_plan_artifact("## Implementation Plan\n\nplan\n\n## Notes\n\nmore").is_none()
        );
    }
}
