use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::{Color, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};

use crate::app::{App, AppStatus, OutputLine};

pub fn render(frame: &mut Frame, app: &mut App) {
    let chunks = Layout::default()
        .direction(ratatui::layout::Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(3),
        ])
        .split(frame.area());

    let status_str = match &app.status() {
        AppStatus::Idle => ("Idle", Color::Green),
        AppStatus::Thinking => ("Thinking...", Color::Yellow),
        AppStatus::ToolRunning(name) => (name.as_str(), Color::Cyan),
        AppStatus::Error(_) => ("Error", Color::Red),
    };

    let theme = app.theme().clone();

    let title = Paragraph::new(Line::from(vec![
        Span::styled("▸ pluto  ", theme.status_bar),
        Span::styled(
            format!(
                "session: {}  ",
                &app.session_id().get(..8).unwrap_or(app.session_id())
            ),
            Style::new().fg(Color::LightGreen),
        ),
        Span::styled(format!("[{}]", status_str.0), Style::new().fg(status_str.1)),
    ]));

    frame.render_widget(title, chunks[0]);

    let tick = app.tick();

    // Build a styled Line for each OutputLine variant.
    // Use owned strings (clone) so styled_lines has no borrow on app,
    // allowing us to call app.update_scroll_bounds() below.
    let styled_lines: Vec<Line> = app
        .output_lines()
        .iter()
        .map(|l| match l {
            OutputLine::User(s) => Line::from(s.clone()).style(theme.user),
            OutputLine::Assistant(s) => Line::from(s.clone()).style(theme.assistant),
            OutputLine::Reasoning(s) => Line::from(format!("💭 {s}")).style(theme.reasoning),
            OutputLine::Thinking => {
                const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let frame = FRAMES[tick % FRAMES.len()];
                Line::from(format!("{frame} Thinking...")).style(theme.reasoning)
            }
            OutputLine::ToolCall {
                name, args, output, ..
            } => {
                let label = match output {
                    Some(out) => format!("⚙ {name}({args})  ↳ {out}"),
                    None => format!("⚙ {name}({args})"),
                };
                Line::from(label).style(theme.tool_call)
            }
            OutputLine::Error(s) => Line::from(s.clone()).style(theme.error),
            OutputLine::System(s) => Line::from(s.clone()),
        })
        .collect();

    // Compute the total visual row count after wrapping.
    let viewport_width = chunks[1].width.max(1) as usize;
    let viewport_height = chunks[1].height as usize;
    let total_rows: usize = styled_lines
        .iter()
        .map(|l| {
            let w = l.width();
            if w == 0 {
                1
            } else {
                w.div_ceil(viewport_width)
            }
        })
        .sum::<usize>()
        .max(1);

    // Feed real row counts back to App so scroll_up/scroll_down are accurate.
    app.update_scroll_bounds(total_rows, viewport_height);

    let scroll_offset = app.scroll_position() as u16;

    let output = Paragraph::new(Text::from(styled_lines))
        .wrap(Wrap { trim: false })
        .scroll((scroll_offset, 0));

    frame.render_widget(output, chunks[1]);

    let input_text = format!(">> {}█", app.input());

    let input = Paragraph::new(input_text).style(theme.input).block(
        Block::new()
            .borders(Borders::TOP)
            .border_style(theme.border),
    );

    frame.render_widget(input, chunks[2]);
}
