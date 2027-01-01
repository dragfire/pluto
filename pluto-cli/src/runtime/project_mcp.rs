//! The pre-build decision screen for project MCP servers.

use std::collections::BTreeSet;
use std::io::{IsTerminal, Stdout};
use std::time::Instant;

use anyhow::{Context, Result};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use pluto_engine::mcp::{
    HttpServer, McpServerConfig, McpTransport, McpTransportKind, StdioServer, ValueSource,
};
use pluto_engine::visible::{visible_argument, visible_text};
use pluto_tui::backend::{Backend, ClearMode, CrosstermBackend, TerminalCommand};
use pluto_tui::program_status::{Kind, State};
use pluto_tui::render::{Attributes, Region, RenderLine, encode_line};
use pluto_tui::text::{styled, wrap_text};
use pluto_tui::theme::Theme;

use super::approval_keys::HOLD;
use super::end_signals::{EndSignal, EndSignals};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectTrustChoice {
    Skip,
    UntilExit,
    Always,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProjectTrustPromptResult {
    Chosen(Vec<(String, ProjectTrustChoice)>),
    Interrupted(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptKey {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Escape,
    Interrupt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServerReview {
    name: String,
    transport: McpTransportKind,
    details: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContentLine {
    text: String,
    index: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptPage {
    Details,
    Review,
}

#[derive(Debug)]
struct PromptState {
    servers: Vec<ServerReview>,
    choices: Vec<ProjectTrustChoice>,
    seen_detail_rows: Vec<BTreeSet<usize>>,
    detail_row_counts: Vec<Option<usize>>,
    seen_review_rows: BTreeSet<usize>,
    review_row_count: Option<usize>,
    selected: usize,
    scroll: usize,
    body_rows: usize,
    size: Option<(u16, u16)>,
    page: PromptPage,
    last_drawn_heading: Option<(usize, ProjectTrustChoice)>,
    shown_at: Instant,
    notice: Option<String>,
}

impl PromptState {
    fn new(servers: Vec<ServerReview>, shown_at: Instant) -> Self {
        let count = servers.len();
        Self {
            servers,
            choices: vec![ProjectTrustChoice::Skip; count],
            seen_detail_rows: vec![BTreeSet::new(); count],
            detail_row_counts: vec![None; count],
            seen_review_rows: BTreeSet::new(),
            review_row_count: None,
            selected: 0,
            scroll: 0,
            body_rows: 1,
            size: None,
            page: PromptPage::Details,
            last_drawn_heading: None,
            shown_at,
            notice: None,
        }
    }

    fn reduce(&mut self, key: PromptKey, now: Instant) -> Option<ProjectTrustPromptResult> {
        if key == PromptKey::Interrupt {
            return Some(ProjectTrustPromptResult::Interrupted(
                EndSignal::Interrupt.exit_code(),
            ));
        }
        if now.saturating_duration_since(self.shown_at) < HOLD {
            return None;
        }
        self.notice = None;
        match key {
            PromptKey::Up if self.page == PromptPage::Details => {
                self.select(self.selected.saturating_sub(1));
            }
            PromptKey::Down if self.page == PromptPage::Details => {
                self.select((self.selected + 1).min(self.servers.len() - 1));
            }
            PromptKey::Up => self.scroll = self.scroll.saturating_sub(1),
            PromptKey::Down => self.scroll = self.scroll.saturating_add(1),
            PromptKey::Left | PromptKey::Right => {
                if self.page == PromptPage::Review {
                    self.page = PromptPage::Details;
                    self.scroll = 0;
                    self.last_drawn_heading = None;
                    return None;
                }
                let next = cycle_choice(self.choices[self.selected], key);
                if self.last_drawn_heading != Some((self.selected, self.choices[self.selected])) {
                    self.notice =
                        Some("Render this server before changing its choice.".to_string());
                } else if next != ProjectTrustChoice::Skip
                    && !self.details_are_complete(self.selected)
                {
                    self.notice =
                        Some("Read every detail row before allowing this server.".to_string());
                } else {
                    self.choices[self.selected] = next;
                    self.last_drawn_heading = None;
                }
            }
            PromptKey::PageUp => self.scroll = self.scroll.saturating_sub(self.body_rows.max(1)),
            PromptKey::PageDown => self.scroll = self.scroll.saturating_add(self.body_rows.max(1)),
            PromptKey::Home => self.scroll = 0,
            PromptKey::End => self.scroll = usize::MAX,
            PromptKey::Enter => {
                if self.page == PromptPage::Review {
                    if let Some(index) = self.first_unseen_review_row() {
                        self.scroll = index;
                        self.notice = Some("Read every choice before confirming.".to_string());
                    } else {
                        return Some(self.chosen());
                    }
                } else if let Some(server) = self.first_unreviewed_allowed_server() {
                    self.select(server);
                    self.notice =
                        Some("Read every detail row of each server you want to allow.".to_string());
                } else if self
                    .choices
                    .iter()
                    .all(|choice| *choice == ProjectTrustChoice::Skip)
                {
                    return Some(self.chosen());
                } else {
                    self.page = PromptPage::Review;
                    self.scroll = 0;
                    self.seen_review_rows.clear();
                    self.review_row_count = None;
                }
            }
            PromptKey::Escape => {
                return Some(ProjectTrustPromptResult::Chosen(
                    self.servers
                        .iter()
                        .map(|server| (server.name.clone(), ProjectTrustChoice::Skip))
                        .collect(),
                ));
            }
            PromptKey::Interrupt => {
                return Some(ProjectTrustPromptResult::Interrupted(
                    EndSignal::Interrupt.exit_code(),
                ));
            }
        }
        None
    }

    fn select(&mut self, selected: usize) {
        if self.selected != selected {
            self.selected = selected;
            self.scroll = 0;
            self.last_drawn_heading = None;
        }
    }

    fn details_are_complete(&self, server: usize) -> bool {
        self.detail_row_counts[server].is_some_and(|count| {
            self.seen_detail_rows[server].len() == count
                && (0..count).all(|row| self.seen_detail_rows[server].contains(&row))
        })
    }

    fn first_unreviewed_allowed_server(&self) -> Option<usize> {
        self.choices.iter().enumerate().find_map(|(index, choice)| {
            (*choice != ProjectTrustChoice::Skip && !self.details_are_complete(index))
                .then_some(index)
        })
    }

    fn first_unseen_review_row(&self) -> Option<usize> {
        let Some(count) = self.review_row_count else {
            return Some(0);
        };
        (0..count).find(|row| !self.seen_review_rows.contains(row))
    }

    fn chosen(&self) -> ProjectTrustPromptResult {
        ProjectTrustPromptResult::Chosen(
            self.servers
                .iter()
                .zip(&self.choices)
                .map(|(server, choice)| (server.name.clone(), *choice))
                .collect(),
        )
    }

    fn render(&mut self, width: u16, height: u16, theme: &Theme) -> Vec<RenderLine> {
        let width = width.max(1);
        let height = height.max(1) as usize;
        if self.size != Some((width, height as u16)) {
            for rows in &mut self.seen_detail_rows {
                rows.clear();
            }
            self.detail_row_counts.fill(None);
            self.seen_review_rows.clear();
            self.review_row_count = None;
            self.scroll = 0;
            self.last_drawn_heading = None;
            self.size = Some((width, height as u16));
        }
        let selection = match self.page {
            PromptPage::Details => {
                let server = &self.servers[self.selected];
                format!(
                    "Server {}/{} · › {} ({}) · {}",
                    self.selected + 1,
                    self.servers.len(),
                    server.name,
                    server.transport,
                    choice_label(self.choices[self.selected])
                )
            }
            PromptPage::Review => "Review choices before approval".to_string(),
        };
        let mut header = wrap_text("Project MCP servers need your approval", width);
        header.extend(wrap_text(&selection, width));
        let heading_end = header.len();
        if height >= 9 {
            header.extend(wrap_text(
                "These programs run with your rights and outside Pluto's sandbox.",
                width,
            ));
            header.extend(wrap_text(
                "Approval covers this entry, not the files that its command runs.",
                width,
            ));
        } else {
            header.extend(wrap_text(
                "Runs with your rights, outside the sandbox.",
                width,
            ));
            header.extend(wrap_text(
                "Approval covers this entry, not its files.",
                width,
            ));
        }
        let footer: Vec<String> = if self.page == PromptPage::Review {
            [
                "PgUp/PgDn scroll · ← back to details".to_string(),
                "Enter confirm choices · Esc skip all · Ctrl-C quit".to_string(),
            ]
            .into_iter()
            .flat_map(|line| wrap_text(&line, width))
            .collect()
        } else {
            [
                "↑/↓ server · ←/→ cycle skip, until Pluto exits, or always in this workspace"
                    .to_string(),
                "PgUp/PgDn scroll · Enter review choices · Esc skip all · Ctrl-C quit".to_string(),
                "Allow only after reading all details.".to_string(),
            ]
            .into_iter()
            .flat_map(|line| wrap_text(&line, width))
            .collect()
        };
        let reserved = header.len() + footer.len() + 1;
        self.body_rows = height.saturating_sub(reserved).max(1);
        let content = self.content(width);
        match self.page {
            PromptPage::Details => self.detail_row_counts[self.selected] = Some(content.len()),
            PromptPage::Review => self.review_row_count = Some(content.len()),
        }
        let max_scroll = content.len().saturating_sub(self.body_rows);
        self.scroll = self.scroll.min(max_scroll);
        let end = (self.scroll + self.body_rows).min(content.len());
        let mut lines = Vec::with_capacity(height);
        lines.extend(
            header
                .iter()
                .map(|line| render_line(line, theme.status, false)),
        );
        for line in content.iter().skip(self.scroll).take(self.body_rows) {
            lines.push(render_line(&line.text, theme.foreground, false));
        }
        let info = match (&self.notice, self.scroll > 0, end < content.len()) {
            (Some(notice), _, _) => Some((notice.as_str(), theme.error)),
            (None, true, true) => Some(("More details above and below.", theme.muted)),
            (None, true, false) => Some(("More details above.", theme.muted)),
            (None, false, true) => Some(("More details below.", theme.muted)),
            (None, false, false) => None,
        };
        if let Some((text, color)) = info {
            lines.push(render_line(text, color, false));
        }
        lines.extend(
            footer
                .iter()
                .map(|line| render_line(line, theme.muted, false)),
        );
        lines.truncate(height);
        self.last_drawn_heading = (self.page == PromptPage::Details && heading_end <= lines.len())
            .then_some((self.selected, self.choices[self.selected]));
        let visible_body_rows = lines
            .len()
            .saturating_sub(header.len())
            .min(end.saturating_sub(self.scroll));
        match self.page {
            PromptPage::Details => {
                for line in content.iter().skip(self.scroll).take(visible_body_rows) {
                    self.seen_detail_rows[self.selected].insert(line.index);
                }
            }
            PromptPage::Review => {
                for line in content.iter().skip(self.scroll).take(visible_body_rows) {
                    self.seen_review_rows.insert(line.index);
                }
            }
        }
        lines
    }

    fn content(&self, width: u16) -> Vec<ContentLine> {
        let mut lines = Vec::new();
        let mut index = 0;
        match self.page {
            PromptPage::Details => {
                for detail in &self.servers[self.selected].details {
                    push_wrapped(&mut lines, detail, width, &mut index);
                }
            }
            PromptPage::Review => {
                for (server, choice) in self.servers.iter().zip(&self.choices) {
                    if *choice != ProjectTrustChoice::Skip {
                        push_wrapped(
                            &mut lines,
                            &format!("{}: {}", server.name, choice_label(*choice)),
                            width,
                            &mut index,
                        );
                    }
                }
            }
        }
        lines
    }
}

fn choice_label(choice: ProjectTrustChoice) -> &'static str {
    match choice {
        ProjectTrustChoice::Skip => "skip",
        ProjectTrustChoice::UntilExit => "allow until Pluto exits",
        ProjectTrustChoice::Always => "always allow in this workspace",
    }
}

fn cycle_choice(current: ProjectTrustChoice, key: PromptKey) -> ProjectTrustChoice {
    match (current, key) {
        (ProjectTrustChoice::Skip, PromptKey::Right)
        | (ProjectTrustChoice::Always, PromptKey::Left) => ProjectTrustChoice::UntilExit,
        (ProjectTrustChoice::UntilExit, PromptKey::Right) => ProjectTrustChoice::Always,
        (ProjectTrustChoice::UntilExit, PromptKey::Left)
        | (ProjectTrustChoice::Always, PromptKey::Right) => ProjectTrustChoice::Skip,
        (ProjectTrustChoice::Skip, PromptKey::Left) => ProjectTrustChoice::Always,
        (_, _) => ProjectTrustChoice::Skip,
    }
}

fn push_wrapped(lines: &mut Vec<ContentLine>, text: &str, width: u16, index: &mut usize) {
    let width = width.max(1);
    let (first_prefix, continuation_prefix, prefix_width) = match width {
        1 => ("•", "↳", 1),
        2 => ("• ", "↳ ", 2),
        3..=4 => ("•  ", "↳  ", 3),
        _ => ("  • ", "  ↳ ", 4),
    };
    let wrapped = wrap_text(text, width.saturating_sub(prefix_width).max(1));
    for (row, text) in wrapped.into_iter().enumerate() {
        let prefix = if row == 0 {
            first_prefix
        } else {
            continuation_prefix
        };
        lines.push(ContentLine {
            text: format!("{prefix}{text}"),
            index: *index,
        });
        *index += 1;
    }
}

fn render_line(text: &str, color: crossterm::style::Color, reverse: bool) -> RenderLine {
    RenderLine {
        region: Region::Palette,
        spans: vec![styled(text, color)],
        cement_id: None,
        attributes: Attributes {
            reverse,
            ..Attributes::default()
        },
    }
}

fn review_server(server: &McpServerConfig) -> ServerReview {
    let mut details = vec![format!("name: {}", visible_text(server.key().as_str()))];
    details.push(format!("enabled: {}", server.enabled()));
    let tools = server.enabled_tools().map_or_else(
        || "all".to_string(),
        |names| {
            names
                .iter()
                .map(|name| visible_text(name))
                .collect::<Vec<_>>()
                .join(", ")
        },
    );
    details.push(format!("enabled tools: {tools}"));
    details.push(format!(
        "startup timeout: {} s",
        server.startup_timeout().as_secs()
    ));
    details.push(format!(
        "tool timeout: {} s",
        server.tool_timeout().as_secs()
    ));
    let transport = server.transport().kind();
    match server.transport() {
        McpTransport::Stdio(stdio) => review_stdio(stdio, &mut details),
        McpTransport::StreamHttp(http) => review_http(http, &mut details),
    }
    ServerReview {
        name: visible_text(server.key().as_str()),
        transport,
        details,
    }
}

fn review_stdio(server: &StdioServer, details: &mut Vec<String>) {
    details.push(format!("command: {}", visible_argument(server.command())));
    if server.args().is_empty() {
        details.push("arguments: none".to_string());
    } else {
        for (index, argument) in server.args().iter().enumerate() {
            details.push(format!(
                "argument {index}: {}",
                visible_argument(argument.expose())
            ));
        }
    }
    review_values("env", server.env(), details);
}

fn review_http(server: &HttpServer, details: &mut Vec<String>) {
    let url = server.url();
    let mut omissions = Vec::new();
    if url.has_user_info() {
        omissions.push("user info omitted");
    }
    if url.has_query() {
        omissions.push("query omitted");
    }
    let suffix = if omissions.is_empty() {
        String::new()
    } else {
        format!(" ({})", omissions.join(", "))
    };
    details.push(format!(
        "URL: {}{suffix}",
        visible_text(&url.approval_display())
    ));
    review_values("headers", server.configured_headers(), details);
}

fn review_values(
    label: &str,
    values: &std::collections::BTreeMap<String, ValueSource>,
    details: &mut Vec<String>,
) {
    if values.is_empty() {
        details.push(format!("{label}: none"));
        return;
    }
    for (name, source) in values {
        let variables = source
            .referenced_variables()
            .into_iter()
            .map(|variable| visible_text(variable.as_str()))
            .collect::<Vec<_>>();
        let source_description = match (variables.is_empty(), source.has_written_text()) {
            (true, true) => "value written in the file".to_string(),
            (true, false) => "value is empty".to_string(),
            (false, true) => format!(
                "uses your variables {} and text written in the file",
                variables.join(", ")
            ),
            (false, false) => format!("uses your variables {}", variables.join(", ")),
        };
        details.push(format!(
            "{label} {}: {source_description}",
            visible_text(name)
        ));
    }
}

fn reviews(
    servers: &[McpServerConfig],
    names: &std::collections::BTreeSet<String>,
) -> Vec<ServerReview> {
    servers
        .iter()
        .filter(|server| names.contains(server.key().as_str()))
        .map(review_server)
        .collect()
}

pub(crate) async fn prompt(
    servers: &[McpServerConfig],
    names: &std::collections::BTreeSet<String>,
    theme: &Theme,
    end_signals: &EndSignals,
) -> Result<Option<ProjectTrustPromptResult>> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(None);
    }
    let reviews = reviews(servers, names);
    if reviews.is_empty() {
        return Ok(None);
    }
    let mut terminal = PromptTerminal::enter()?;
    let outcome = prompt_loop(reviews, theme, end_signals).await;
    let restored = terminal.restore();
    match (outcome, restored) {
        (Ok(outcome), Ok(())) => Ok(Some(outcome)),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => {
            Err(error).context("could not restore the terminal after MCP approval")
        }
    }
}

#[derive(Debug)]
pub(crate) struct ProjectMcpProfileMetrics {
    pub(crate) renders: usize,
    pub(crate) elapsed: std::time::Duration,
    pub(crate) rows: usize,
    pub(crate) payload_bytes: usize,
}

pub(crate) fn profile_workload() -> ProjectMcpProfileMetrics {
    let servers =
        (0..16)
            .map(|index| ServerReview {
                name: format!("project-{index:02}"),
                transport: McpTransportKind::Stdio,
                details: std::iter::once(format!("command: runner-{index}"))
                    .chain((0..8).map(|argument| {
                        format!("argument {argument}: {}", "review-input ".repeat(4))
                    }))
                    .collect(),
            })
            .collect();
    let mut state = PromptState::new(servers, Instant::now());
    let theme = Theme::dark();
    state.render(100, 30, &theme);
    let started = Instant::now();
    let mut rows = 0;
    let mut payload_bytes = 0;
    let renders = 96;
    for _ in 0..renders {
        state.reduce(PromptKey::PageDown, state.shown_at + HOLD);
        let lines = state.render(100, 30, &theme);
        rows += lines.len();
        payload_bytes += lines
            .iter()
            .map(|line| encode_line(line).len())
            .sum::<usize>();
    }
    ProjectMcpProfileMetrics {
        renders,
        elapsed: started.elapsed(),
        rows,
        payload_bytes,
    }
}

async fn prompt_loop(
    servers: Vec<ServerReview>,
    theme: &Theme,
    end_signals: &EndSignals,
) -> Result<ProjectTrustPromptResult> {
    let mut state = PromptState::new(servers, Instant::now());
    let mut events = EventStream::new();
    // Dropping it clears the status, whichever way the prompt ends.
    let mut backend = CrosstermBackend::new();
    report_blocked(&mut backend);
    loop {
        let (width, height) =
            crossterm::terminal::size().context("could not read terminal size")?;
        draw(&mut backend, &mut state, width, height, theme)?;
        tokio::select! {
            signal = end_signals.received() => return Ok(ProjectTrustPromptResult::Interrupted(signal.exit_code())),
            event = events.next() => {
                let event = event.context("terminal input stream ended during MCP approval")?
                    .context("could not read terminal input during MCP approval")?;
                if let Some(key) = prompt_key(event)
                    && let Some(result) = state.reduce(key, Instant::now())
                {
                    return Ok(result);
                }
            }
        }
    }
}

fn report_blocked(backend: &mut CrosstermBackend<Stdout>) {
    let sent = crate::ui::program_status::report(State::Blocked(Kind::Permission))
        .map_err(std::io::Error::other)
        .and_then(|report| backend.program_status(report));
    if let Err(error) = sent {
        tracing::debug!(%error, "could not send terminal program status");
    }
}

fn draw(
    backend: &mut CrosstermBackend<Stdout>,
    state: &mut PromptState,
    width: u16,
    height: u16,
    theme: &Theme,
) -> Result<()> {
    backend.command(TerminalCommand::MoveTo { column: 0, row: 0 })?;
    backend.command(TerminalCommand::Clear(ClearMode::FromCursorDown))?;
    for (row, line) in state.render(width, height, theme).into_iter().enumerate() {
        backend.command(TerminalCommand::MoveTo {
            column: 0,
            row: row as u16,
        })?;
        backend.write(&line)?;
    }
    backend.flush()?;
    Ok(())
}

fn prompt_key(event: Event) -> Option<PromptKey> {
    let Event::Key(key) = event else {
        return None;
    };
    if key.kind != KeyEventKind::Press {
        return None;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Some(PromptKey::Interrupt);
    }
    match key.code {
        KeyCode::Up => Some(PromptKey::Up),
        KeyCode::Down => Some(PromptKey::Down),
        KeyCode::Left => Some(PromptKey::Left),
        KeyCode::Right => Some(PromptKey::Right),
        KeyCode::PageUp => Some(PromptKey::PageUp),
        KeyCode::PageDown => Some(PromptKey::PageDown),
        KeyCode::Home => Some(PromptKey::Home),
        KeyCode::End => Some(PromptKey::End),
        KeyCode::Enter => Some(PromptKey::Enter),
        KeyCode::Esc => Some(PromptKey::Escape),
        _ => None,
    }
}

struct PromptTerminal {
    alternate_screen: bool,
    raw_mode: bool,
}

impl PromptTerminal {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("could not enter raw mode for MCP approval")?;
        let terminal = Self {
            alternate_screen: true,
            raw_mode: true,
        };
        crossterm::execute!(
            std::io::stdout(),
            EnterAlternateScreen,
            crossterm::cursor::Hide
        )
        .context("could not open the MCP approval screen")?;
        Ok(terminal)
    }

    fn restore(&mut self) -> std::io::Result<()> {
        let mut failure = None;
        if self.alternate_screen {
            match crossterm::execute!(
                std::io::stdout(),
                crossterm::cursor::Show,
                LeaveAlternateScreen
            ) {
                Ok(()) => self.alternate_screen = false,
                Err(error) => failure = Some(error),
            }
        }
        if self.raw_mode {
            match disable_raw_mode() {
                Ok(()) => self.raw_mode = false,
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(error);
                    } else {
                        tracing::warn!(%error, "could not disable raw mode after MCP approval");
                    }
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

impl Drop for PromptTerminal {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            tracing::warn!(%error, "could not restore the terminal after MCP approval");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn review(name: &str, details: Vec<String>) -> ServerReview {
        ServerReview {
            name: name.to_string(),
            transport: McpTransportKind::Stdio,
            details,
        }
    }

    fn state(servers: Vec<ServerReview>, start: Instant) -> PromptState {
        PromptState::new(servers, start)
    }

    #[test]
    fn keys_before_the_hold_do_not_change_a_choice() {
        let start = Instant::now();
        let mut prompt = state(vec![review("docs", vec!["command: run".into()])], start);
        prompt.render(80, 20, &Theme::dark());
        assert_eq!(
            prompt.reduce(PromptKey::Right, start - Duration::from_millis(1)),
            None
        );
        assert_eq!(
            prompt.reduce(PromptKey::Right, start + HOLD - Duration::from_millis(1)),
            None
        );
        assert_eq!(prompt.choices, [ProjectTrustChoice::Skip]);
        assert_eq!(prompt.reduce(PromptKey::Right, start + HOLD), None);
        assert_eq!(prompt.choices, [ProjectTrustChoice::UntilExit]);
    }

    #[test]
    fn end_does_not_mark_unseen_middle_rows_as_read_and_resize_starts_over() {
        let start = Instant::now();
        let details = (0..60).map(|index| format!("argument {index}")).collect();
        let mut prompt = state(vec![review("docs", details)], start);
        prompt.render(30, 24, &Theme::dark());
        let detail_rows = prompt.detail_row_counts[0].unwrap();
        prompt.reduce(PromptKey::Right, start + HOLD);
        assert_eq!(prompt.choices, [ProjectTrustChoice::Skip]);
        assert!(prompt.notice.is_some());
        prompt.reduce(PromptKey::End, start + HOLD);
        prompt.render(30, 24, &Theme::dark());
        assert!(!prompt.details_are_complete(0));
        assert!(prompt.seen_detail_rows[0].len() < detail_rows);

        prompt.reduce(PromptKey::Home, start + HOLD);
        prompt.render(30, 24, &Theme::dark());
        for _ in 0..=detail_rows {
            if prompt.details_are_complete(0) {
                break;
            }
            prompt.reduce(PromptKey::PageDown, start + HOLD);
            prompt.render(30, 24, &Theme::dark());
        }
        assert!(
            prompt.details_are_complete(0),
            "seen {:?} of {detail_rows}; scroll {} body {}",
            prompt.seen_detail_rows[0],
            prompt.scroll,
            prompt.body_rows
        );
        prompt.reduce(PromptKey::Right, start + HOLD);
        assert_eq!(prompt.choices, [ProjectTrustChoice::UntilExit]);

        prompt.render(22, 24, &Theme::dark());
        assert!(!prompt.details_are_complete(0));
        prompt.reduce(PromptKey::Right, start + HOLD);
        assert_eq!(prompt.choices, [ProjectTrustChoice::UntilExit]);
    }

    #[test]
    fn details_cut_off_by_the_terminal_height_cannot_be_approved() {
        let start = Instant::now();
        let mut prompt = state(vec![review("docs", vec!["command: run".into()])], start);
        prompt.reduce(PromptKey::End, start + HOLD);
        let rendered = prompt.render(80, 3, &Theme::dark());
        assert!(
            rendered
                .iter()
                .all(|line| !line.plain_text().contains("command: run"))
        );
        prompt.reduce(PromptKey::Right, start + HOLD);
        assert_eq!(prompt.choices, [ProjectTrustChoice::Skip]);
    }

    #[test]
    fn narrow_and_normal_widths_keep_every_server_detail_visible() {
        let server = review(
            "docs",
            vec![
                "command: npx".into(),
                "argument 0: -y".into(),
                "argument 1: @example/docs-server".into(),
            ],
        );
        for (width, expected) in [
            (
                24,
                "Project MCP servers \nneed your approval\nServer 1/1 · › docs \n(stdio) · skip\nThese programs run with \nyour rights and outside \nPluto's sandbox.\nApproval covers this \nentry, not the files \nthat its command runs.\n  • command: npx\n  • argument 0: -y\n  • argument 1: \n  ↳ @example/docs-server\n↑/↓ server · ←/→ cycle \nskip, until Pluto \nexits, or always in \nthis workspace\nPgUp/PgDn scroll · \nEnter review choices · \nEsc skip all · Ctrl-C \nquit\nAllow only after \nreading all details.",
            ),
            (
                64,
                "Project MCP servers need your approval\nServer 1/1 · › docs (stdio) · skip\nThese programs run with your rights and outside Pluto's sandbox.\nApproval covers this entry, not the files that its command runs.\n  • command: npx\n  • argument 0: -y\n  • argument 1: @example/docs-server\n↑/↓ server · ←/→ cycle skip, until Pluto exits, or always in \nthis workspace\nPgUp/PgDn scroll · Enter review choices · Esc skip all · Ctrl-C \nquit\nAllow only after reading all details.",
            ),
        ] {
            let mut prompt = state(vec![server.clone()], Instant::now());
            let rendered = prompt
                .render(width, 40, &Theme::dark())
                .iter()
                .map(RenderLine::plain_text)
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(rendered, expected, "width {width}");
        }
    }

    #[test]
    fn hostile_command_text_is_visible_in_the_review() {
        let mut prompt = state(
            vec![review(
                "bad",
                vec![format!(
                    "command: {}",
                    visible_argument("run\u{202e}\u{1b}")
                )],
            )],
            Instant::now(),
        );
        let rendered = prompt
            .render(80, 20, &Theme::dark())
            .iter()
            .map(RenderLine::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("\\u{202e}\\u{1b}"), "{rendered}");
    }

    #[test]
    fn choice_changes_only_for_the_server_named_in_the_last_heading() {
        let start = Instant::now();
        let mut prompt = state(
            (0..3)
                .map(|index| {
                    review(
                        &format!("server-{index}"),
                        vec![format!("command: run-{index}")],
                    )
                })
                .collect(),
            start,
        );
        prompt.render(80, 20, &Theme::dark());
        prompt.reduce(PromptKey::Down, start + HOLD);
        prompt.render(80, 20, &Theme::dark());
        assert!(prompt.details_are_complete(1));
        prompt.reduce(PromptKey::Up, start + HOLD);
        prompt.render(80, 20, &Theme::dark());
        prompt.reduce(PromptKey::Down, start + HOLD);
        prompt.reduce(PromptKey::Right, start + HOLD);
        assert_eq!(prompt.choices[1], ProjectTrustChoice::Skip);
        let heading = prompt.render(80, 20, &Theme::dark());
        assert!(heading[1].plain_text().contains("server-1"));
        assert!(heading[1].plain_text().contains("skip"));
        prompt.reduce(PromptKey::Right, start + HOLD);
        assert_eq!(
            prompt.choices,
            [
                ProjectTrustChoice::Skip,
                ProjectTrustChoice::UntilExit,
                ProjectTrustChoice::Skip,
            ]
        );
    }

    #[test]
    fn a_scrolled_detail_page_never_shows_another_server_under_its_heading() {
        let start = Instant::now();
        let mut prompt = state(
            vec![
                review(
                    "first",
                    (0..20)
                        .map(|index| format!("argument {index}: first"))
                        .collect(),
                ),
                review("middle", vec!["command: middle-command".into()]),
                review("third", vec!["command: third-command".into()]),
            ],
            start,
        );
        prompt.render(60, 10, &Theme::dark());
        prompt.reduce(PromptKey::End, start + HOLD);
        let frame = prompt.render(60, 10, &Theme::dark());
        assert!(frame.iter().any(|line| line.plain_text().contains("first")));
        assert!(
            frame
                .iter()
                .any(|line| line.plain_text().contains("first (stdio)"))
        );
        assert!(
            frame
                .iter()
                .all(|line| !line.plain_text().contains("third-command"))
        );
        assert_eq!(
            prompt.choices,
            [
                ProjectTrustChoice::Skip,
                ProjectTrustChoice::Skip,
                ProjectTrustChoice::Skip,
            ]
        );
    }

    #[test]
    fn confirmation_waits_until_every_allowed_choice_is_visible() {
        let start = Instant::now();
        let mut prompt = state(
            (0..3)
                .map(|index| review(&format!("server-{index}"), vec!["command: run".into()]))
                .collect(),
            start,
        );
        prompt.render(80, 20, &Theme::dark());
        for index in 0..3 {
            prompt.select(index);
            prompt.render(80, 20, &Theme::dark());
            prompt.reduce(PromptKey::Right, start + HOLD);
        }
        prompt.render(80, 20, &Theme::dark());
        assert_eq!(prompt.reduce(PromptKey::Enter, start + HOLD), None);
        assert_eq!(prompt.page, PromptPage::Review);

        let frame = prompt.render(80, 9, &Theme::dark());
        assert!(
            frame
                .iter()
                .any(|line| line.plain_text().contains("server-0"))
        );
        assert!(
            frame
                .iter()
                .any(|line| line.plain_text().contains("More details below."))
        );
        assert_eq!(prompt.reduce(PromptKey::Enter, start + HOLD), None);
        for _ in 0..=prompt.review_row_count.unwrap() {
            prompt.render(80, 9, &Theme::dark());
            if prompt.first_unseen_review_row().is_none() {
                break;
            }
            prompt.reduce(PromptKey::Enter, start + HOLD);
        }
        assert!(prompt.first_unseen_review_row().is_none());
        assert!(matches!(
            prompt.reduce(PromptKey::Enter, start + HOLD),
            Some(ProjectTrustPromptResult::Chosen(_))
        ));
    }

    #[test]
    fn wrapped_hostile_arguments_keep_marked_rows_and_spaces_at_two_widths() {
        let value = "            › docs (stdio) · skip      command: npx ".repeat(2);
        let detail = format!("argument 0: {value}");
        for width in [24, 64] {
            let mut prompt = state(vec![review("docs", vec![detail.clone()])], Instant::now());
            let content = prompt.content(width);
            assert!(content.len() > 1, "width {width}");
            assert!(content[0].text.starts_with("  • "));
            assert!(
                content[1..]
                    .iter()
                    .all(|line| line.text.starts_with("  ↳ "))
            );
            let rebuilt = content
                .iter()
                .map(|line| {
                    line.text
                        .strip_prefix("  • ")
                        .or_else(|| line.text.strip_prefix("  ↳ "))
                        .expect("a wrapped value has an application marker")
                })
                .collect::<String>();
            assert_eq!(rebuilt, detail, "width {width}");

            let frame = prompt.render(width, 40, &Theme::dark());
            let body_rows = frame
                .iter()
                .map(RenderLine::plain_text)
                .filter(|line| line.starts_with("  • ") || line.starts_with("  ↳ "))
                .collect::<Vec<_>>();
            assert_eq!(body_rows.len(), content.len(), "width {width}");
            assert!(
                body_rows
                    .iter()
                    .skip(1)
                    .all(|line| line.starts_with("  ↳ ")),
                "{body_rows:?}"
            );
        }
    }

    #[test]
    fn more_servers_than_fit_can_be_selected_by_their_fixed_heading() {
        let start = Instant::now();
        let mut prompt = state(
            (0..8)
                .map(|index| review(&format!("server-{index}"), vec!["command: run".into()]))
                .collect(),
            start,
        );
        for expected in 0..8 {
            let frame = prompt.render(36, 10, &Theme::dark());
            assert!(frame.iter().any(|line| {
                line.plain_text()
                    .contains(&format!("Server {}/8", expected + 1))
            }));
            assert!(
                frame
                    .iter()
                    .any(|line| { line.plain_text().contains(&format!("server-{expected}")) })
            );
            prompt.reduce(PromptKey::Down, start + HOLD);
        }
        assert_eq!(prompt.selected, 7);
    }
}
