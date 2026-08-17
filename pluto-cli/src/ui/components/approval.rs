//! Palette-style approval prompt for tool calls that need a human decision.

use serde_json::Value;

use crate::ui::components::{RegionView, ViewContext};
use crate::ui::model::{ApprovalAction, ApprovalState};
use pluto_tui::render::{Attributes, Region, RenderLine, Span};
use pluto_tui::text::{styled, wrap_styled};

#[derive(Debug)]
pub struct ApprovalView;

impl RegionView for ApprovalView {
    fn render(&self, ctx: &mut ViewContext) {
        let Some(approval) = ctx.env.screen.approval() else {
            return;
        };
        render_approval(approval, ctx);
    }
}

fn render_approval(approval: &ApprovalState, ctx: &mut ViewContext) {
    let width = ctx.width.max(1);
    if matches!(ctx.lines.last(), Some(line) if line.region == Region::Cement) {
        ctx.push_plain(Region::Palette, "", None);
    }
    ctx.push_line(rule(width, ctx.theme.status));
    ctx.push_plain(Region::Palette, "", None);

    let heading = if approval.calls().len() == 1 {
        "Run this command?"
    } else {
        "Run these commands?"
    };
    ctx.push(
        Region::Palette,
        vec![styled(&format!("▸ {heading}"), ctx.theme.tool_call)],
        None,
    );
    ctx.push_plain(Region::Palette, "", None);

    for (index, call) in approval.calls().iter().enumerate() {
        let details = command_details(call.name.as_str(), call.args.as_str());
        if let Some(cwd) = details.cwd.as_deref() {
            push_wrapped(
                ctx,
                vec![
                    styled("cwd: ", ctx.theme.muted),
                    styled(cwd, ctx.theme.muted),
                ],
            );
        }
        push_wrapped(
            ctx,
            vec![
                styled("$ ", ctx.theme.status),
                styled(&details.command, ctx.theme.user),
            ],
        );
        push_wrapped(
            ctx,
            vec![styled(
                &format!("{}: {}", call.name, call.reason),
                ctx.theme.muted,
            )],
        );
        if index + 1 < approval.calls().len() {
            ctx.push_plain(Region::Palette, "", None);
        }
    }

    ctx.push_plain(Region::Palette, "", None);
    for (index, action) in ApprovalAction::ALL.into_iter().enumerate() {
        let selected = index == approval.selected();
        let marker = if selected { "▸" } else { " " };
        let row = format!("{marker} {}. {}", index + 1, action.label());
        ctx.push_line(RenderLine {
            region: Region::Palette,
            spans: vec![styled(
                &row,
                if selected {
                    ctx.theme.status
                } else {
                    ctx.theme.user
                },
            )],
            cement_id: None,
            attributes: if selected {
                Attributes {
                    reverse: true,
                    ..Default::default()
                }
            } else {
                Attributes::default()
            },
        });
    }

    ctx.push_plain(Region::Palette, "", None);
    // Built from the action list rather than written out, so the digits the
    // hint offers cannot come to disagree with the rows above it. It said
    // "1/2/3/4" while five rows were on screen the moment a variant was added.
    let digits = (1..=ApprovalAction::COUNT)
        .map(|number| number.to_string())
        .collect::<Vec<_>>()
        .join("/");
    ctx.push_plain(
        Region::Palette,
        format!("↑/↓ select · {digits} choose · ↵ confirm"),
        None,
    );
    ctx.push_line(rule(width, ctx.theme.status));
}

fn push_wrapped(ctx: &mut ViewContext, spans: Vec<Span>) {
    for row in wrap_styled(&spans, ctx.width.max(1)) {
        ctx.push(Region::Palette, row, None);
    }
}

fn rule(width: u16, color: crossterm::style::Color) -> RenderLine {
    RenderLine {
        region: Region::Palette,
        spans: vec![styled(&"─".repeat(width as usize), color)],
        cement_id: None,
        attributes: Attributes::default(),
    }
}

struct CommandDetails {
    command: String,
    cwd: Option<String>,
}

fn command_details(name: &str, args: &str) -> CommandDetails {
    let parsed = serde_json::from_str::<Value>(args).ok();
    let command = parsed
        .as_ref()
        .and_then(|value| value.get("command"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| args.to_owned());
    let cwd = parsed.as_ref().and_then(|value| {
        ["cwd", "working_directory", "directory"]
            .into_iter()
            .find_map(|key| value.get(key).and_then(Value::as_str))
            .map(ToOwned::to_owned)
    });
    let command = if command.is_empty() {
        name.to_owned()
    } else {
        command
    };
    CommandDetails { command, cwd }
}

#[cfg(test)]
mod tests {
    use super::command_details;

    #[test]
    fn command_details_extracts_shell_command_and_working_directory() {
        let details = command_details("bash", r#"{"command":"ls -la","cwd":"/tmp/work"}"#);
        assert_eq!(details.command, "ls -la");
        assert_eq!(details.cwd.as_deref(), Some("/tmp/work"));
    }

    #[test]
    fn command_details_keeps_raw_arguments_when_payload_is_not_json() {
        let details = command_details("bash", "cargo test");
        assert_eq!(details.command, "cargo test");
        assert_eq!(details.cwd, None);
    }
}
