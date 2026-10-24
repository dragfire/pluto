//! Palette-style approval prompt for tool calls that need a human decision.

use serde_json::Value;

use crate::ui::components::{RegionView, ViewContext};
use crate::ui::modal::approval::{ApprovalAction, ApprovalState};
use crate::ui::screen::subagents::clean_display;
use pluto_tui::render::{Attributes, Region, RenderLine, Span};
use pluto_tui::text::{styled, truncate_plain, wrap_styled};

#[derive(Debug)]
pub struct ApprovalView;

impl RegionView for ApprovalView {
    fn render(&self, ctx: &mut ViewContext) {
        let cement_before_approval =
            matches!(ctx.lines.last(), Some(line) if line.region == Region::Cement);
        Self::render_with_cement_boundary(ctx, cement_before_approval);
    }
}

impl ApprovalView {
    pub(crate) fn render_with_cement_boundary(ctx: &mut ViewContext, cement_before_approval: bool) {
        let Some(approval) = ctx.env.screen.modals().approval() else {
            return;
        };
        render_approval(approval, ctx, cement_before_approval);
    }
}

fn render_approval(approval: &ApprovalState, ctx: &mut ViewContext, cement_before_approval: bool) {
    let width = ctx.width.max(1);
    if cement_before_approval {
        ctx.push_plain(Region::Palette, "", None);
    }
    ctx.push_line(rule(width, ctx.theme.status));
    ctx.push_plain(Region::Palette, "", None);

    if let Some(id) = approval.subagent_id() {
        let child = ctx.env.screen.child(id);
        let requester = child
            .map(|child| clean_display(&child.snapshot.agent, 48))
            .unwrap_or_else(|| "child".to_string());
        ctx.push(
            Region::Palette,
            vec![styled(
                &truncate_plain(
                    &format!("Approval requested by {requester} · {id}"),
                    width as usize,
                ),
                ctx.theme.muted,
            )],
            None,
        );
    }

    let heading = if approval.calls().len() == 1 {
        "Run this command?"
    } else {
        "Run these commands?"
    };
    // Truncated like every other row here. An unbounded heading reached the
    // terminal's final column on a narrow pane, which puts xterm-compatible
    // terminals into wrap-pending state — the state a later resize turns into
    // volatile rows reflowed down into native scrollback.
    ctx.push(
        Region::Palette,
        vec![styled(
            &truncate_plain(&format!("▸ {heading}"), width as usize),
            ctx.theme.tool_call,
        )],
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
                styled(&details.command, ctx.theme.foreground),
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
        let row = truncate_plain(
            &format!("{marker} {}. {}", index + 1, action.label()),
            width as usize,
        );
        ctx.push_line(RenderLine {
            region: Region::Palette,
            spans: vec![styled(
                &row,
                if selected {
                    ctx.theme.status
                } else {
                    ctx.theme.foreground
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
        // 41 columns at five actions, so every pane under 42 wide overflowed
        // before this was bounded.
        truncate_plain(
            &format!("↑/↓ select · {digits} choose · ↵ confirm"),
            width as usize,
        ),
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

    /// Three keys are accepted, and only `cwd` was covered. A provider that
    /// spells it either of the other two ways would have silently stopped
    /// showing the directory a command is about to run in.
    #[test]
    fn command_details_accepts_every_working_directory_spelling() {
        for key in ["cwd", "working_directory", "directory"] {
            let args = format!(r#"{{"command":"ls","{key}":"/tmp/work"}}"#);
            assert_eq!(
                command_details("bash", &args).cwd.as_deref(),
                Some("/tmp/work"),
                "{key} was not recognised as a working directory"
            );
        }
    }

    /// The tool name is the last resort, not the first.
    ///
    /// JSON without a `command` key shows the raw payload: the user is being
    /// asked to approve *something*, and what actually arrived is more use to
    /// them than the word "bash". The name is substituted only when there is
    /// nothing at all to show, so the prompt never renders a bare `$ ` and asks
    /// for approval of a blank line.
    #[test]
    fn the_tool_name_stands_in_only_when_there_is_nothing_to_show() {
        assert_eq!(
            command_details("bash", r#"{"cwd":"/tmp"}"#).command,
            r#"{"cwd":"/tmp"}"#,
            "a payload with no command must still be shown, not replaced"
        );
        assert_eq!(command_details("bash", r#"{"command":""}"#).command, "bash");
        assert_eq!(command_details("bash", "").command, "bash");
    }

    /// A non-string command is not a command. Left as the raw payload so the
    /// user sees what actually arrived instead of a plausible-looking lie.
    #[test]
    fn command_details_does_not_invent_a_command_from_a_non_string() {
        let details = command_details("bash", r#"{"command":["ls","-la"]}"#);
        assert_eq!(details.command, r#"{"command":["ls","-la"]}"#);
    }

    #[test]
    fn command_details_ignores_a_non_string_working_directory() {
        assert_eq!(
            command_details("bash", r#"{"command":"ls","cwd":7}"#).cwd,
            None
        );
    }
}
