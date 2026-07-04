use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};

use crate::app::{App, AppStatus};

pub fn render(frame: &mut Frame, app: &App) {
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

    let title = Paragraph::new(Line::from(vec![
        Span::styled(
            "▸ pluto  ",
            Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD),
        ),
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

    let items: Vec<ListItem> = app
        .output_lines()
        .iter()
        .map(|l| ListItem::new(l.as_str()))
        .collect();

    let list = List::new(items).block(Block::new().borders(Borders::NONE));

    // Pin to the last item so new output auto-scrolls to bottom
    let mut state = ListState::default();
    if !app.output_lines().is_empty() {
        state.select(Some(app.output_lines().len() - 1));
    }

    frame.render_stateful_widget(list, chunks[1], &mut state);

    let input_text = format!(">> {}█", app.input());

    let input = Paragraph::new(input_text)
        .style(Style::new().fg(Color::White))
        .block(
            Block::new()
                .borders(Borders::TOP)
                .border_style(Style::new().fg(Color::DarkGray)),
        );

    frame.render_widget(input, chunks[2]);
}
