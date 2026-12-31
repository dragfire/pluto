//! Palette-style approval prompt for tool calls that need a human decision.

use serde_json::Value;

use crate::ui::components::ViewContext;
use crate::ui::components::external_approval::render_external_approval;
use crate::ui::modal::approval::{ApprovalAction, ApprovalState};
use crate::ui::screen::subagents::clean_display;
use pluto_tui::render::{Attributes, Region, RenderLine, Span};
use pluto_tui::text::{styled, truncate_plain, wrap_styled};
use pluto_tui::theme::Theme;

#[derive(Debug)]
pub struct ApprovalView;

impl ApprovalView {
    /// `rows` is the room for the prompt, without the blank row that separates
    /// it from the transcript.
    pub(crate) fn render_limited(ctx: &mut ViewContext, cement_before_approval: bool, rows: usize) {
        let Some(approval) = ctx.env.screen.modals().approval() else {
            return;
        };
        if cement_before_approval {
            ctx.push_plain(Region::Palette, "", None);
        }
        if approval
            .calls()
            .iter()
            .any(|call| call.external_files().is_some() || call.mcp_tool().is_some())
        {
            render_external_approval(approval, ctx, rows);
        } else {
            render_approval(approval, ctx);
        }
    }
}

/// Which child asked, or `None` for the root agent.
pub(super) fn requester_line(
    approval: &ApprovalState,
    ctx: &ViewContext,
    width: u16,
) -> Option<RenderLine> {
    let id = approval.subagent_id()?;
    let requester = ctx
        .env
        .screen
        .child(id)
        .map(|child| clean_display(&child.snapshot.agent, 48))
        .unwrap_or_else(|| "child".to_string());
    let text = format!("Approval requested by {requester} · {id}");
    Some(palette_line(vec![styled(
        &truncate_plain(&text, width as usize),
        ctx.theme.muted,
    )]))
}

/// Goes after a heading. Empty if the request is answered at once.
pub(super) fn step_count(approval: &ApprovalState) -> String {
    match approval.step() {
        (_, 1) => String::new(),
        (step, steps) => format!(" ({step} of {steps})"),
    }
}

fn render_approval(approval: &ApprovalState, ctx: &mut ViewContext) {
    let width = ctx.width.max(1);
    ctx.push_line(rule(width, ctx.theme.status));
    ctx.push_plain(Region::Palette, "", None);

    if let Some(line) = requester_line(approval, ctx, width) {
        ctx.push_line(line);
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
            &truncate_plain(
                &format!("▸ {heading}{}", step_count(approval)),
                width as usize,
            ),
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
        if details.background {
            push_wrapped(ctx, vec![styled(BACKGROUND_NOTICE, ctx.theme.status)]);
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
    for (index, action) in approval.actions().iter().enumerate() {
        let selected = index == approval.selected();
        ctx.push_line(action_row(index, *action, selected, width, ctx.theme));
    }

    ctx.push_plain(Region::Palette, "", None);
    ctx.push_line(key_hint(approval, width));
    ctx.push_line(rule(width, ctx.theme.status));
}

pub(super) fn action_row(
    index: usize,
    action: ApprovalAction,
    selected: bool,
    width: u16,
    theme: &Theme,
) -> RenderLine {
    let marker = if selected { "▸" } else { " " };
    let row = truncate_plain(
        &format!("{marker} {}. {}", index + 1, action.label()),
        width as usize,
    );
    let color = if selected {
        theme.status
    } else {
        theme.foreground
    };
    RenderLine {
        attributes: Attributes {
            reverse: selected,
            ..Default::default()
        },
        ..palette_line(vec![styled(&row, color)])
    }
}

pub(super) fn key_hint(approval: &ApprovalState, width: u16) -> RenderLine {
    // Built from the action list rather than written out, so the digits the
    // hint offers cannot come to disagree with the rows above it.
    let digits = (1..=approval.actions().len())
        .map(|number| number.to_string())
        .collect::<Vec<_>>()
        .join("/");
    // 41 columns at five actions, so it must be bounded on narrow panes.
    palette_line(vec![Span::plain(truncate_plain(
        &format!("↑/↓ select · {digits} choose · ↵ confirm"),
        width as usize,
    ))])
}

fn push_wrapped(ctx: &mut ViewContext, spans: Vec<Span>) {
    for row in wrap_styled(&spans, ctx.width.max(1)) {
        ctx.push(Region::Palette, row, None);
    }
}

pub(super) fn rule(width: u16, color: crossterm::style::Color) -> RenderLine {
    palette_line(vec![styled(&"─".repeat(width as usize), color)])
}

pub(super) fn palette_line(spans: Vec<Span>) -> RenderLine {
    RenderLine {
        region: Region::Palette,
        spans,
        cement_id: None,
        attributes: Attributes::default(),
    }
}

pub(super) const BACKGROUND_NOTICE: &str =
    "Runs in background: survives turn completion and Esc; stopped when this Pluto session closes.";

pub(super) struct CommandDetails {
    pub(super) command: String,
    pub(super) cwd: Option<String>,
    pub(super) background: bool,
}

pub(super) fn command_details(name: &str, args: &str) -> CommandDetails {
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
    let background = parsed
        .as_ref()
        .and_then(|value| value.get("run_in_background"))
        .and_then(Value::as_bool)
        == Some(true);
    CommandDetails {
        command,
        cwd,
        background,
    }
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

    /// Three keys are accepted. Dropping one would silently stop showing the
    /// directory a command is about to run in for a provider that spells it so.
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

    #[test]
    fn command_details_reads_only_boolean_true_run_in_background() {
        for (args, expected) in [
            (r#"{"command":"cargo run","run_in_background":true}"#, true),
            (
                r#"{"command":"cargo run","run_in_background":false}"#,
                false,
            ),
            (r#"{"command":"cargo run"}"#, false),
            (
                r#"{"command":"cargo run","run_in_background":"true"}"#,
                false,
            ),
            (r#"{"command":"cargo run","run_in_background":1}"#, false),
            ("cargo run", false),
        ] {
            assert_eq!(
                command_details("bash", args).background,
                expected,
                "{args} parsed run_in_background wrong"
            );
        }
    }

    #[test]
    fn background_warning_wraps_within_a_narrow_approval_width() {
        use crate::ui::contract::Reducer;
        let mut state = crate::ui::state::UiState::new(crate::ui::command::test_registry());
        let background_notice = "Runs in background: survives turn completion and Esc; stopped when this Pluto session closes.";
        state.reduce(crate::ui::contract::UiEvent::App(
            crate::ui::contract::PlutoEvent::Agent(
                pluto_engine::agent::AgentEvent::ApprovalRequested {
                    issuing_message_id: pluto_engine::history::MessageId::from(1),
                    request_id: "req-bg".to_string(),
                    calls: vec![pluto_engine::agent::ApprovalCall::new(
                        "call-bg",
                        "bash",
                        r#"{"command":"cargo run --server","run_in_background":true}"#,
                        pluto_engine::tools::ApprovalReason::ExplicitHostRequest,
                    )],
                },
            ),
        ));
        let frame =
            crate::ui::view::layout(state.screen(), 32, 40, &pluto_tui::theme::Theme::dark());
        let rows: Vec<String> = frame.lines.iter().map(|line| line.plain_text()).collect();
        for line in &frame.lines {
            if line.region == pluto_tui::render::Region::Palette {
                assert!(
                    line.plain_text().chars().count() <= 32,
                    "overflowing row: {:?}",
                    line.plain_text()
                );
            }
        }
        let joined = rows.join("\n").replace('\n', " ");
        let compact = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            compact(&joined).contains(background_notice),
            "background warning missing or broken in narrow render:\n{joined}"
        );
    }
}
