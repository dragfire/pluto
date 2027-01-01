//! Approval prompt for calls on files outside the workspace and for calls of MCP
//! tools.
//!
//! The model chose the paths and the arguments, and a server chose the name of
//! its tool, so all of them go through `pluto_engine::visible` first. A prompt
//! that is taller than its room drops its least important parts and says what is
//! missing. The choices stay.

use crate::ui::components::ViewContext;
use crate::ui::components::approval::{
    BACKGROUND_NOTICE, action_row, command_details, key_hint, palette_line, requester_line, rule,
    step_count,
};
use crate::ui::modal::approval::{ApprovalAction, ApprovalState};
use crossterm::style::Color;
use pluto_engine::agent::{ApprovalCall, ArgumentPreview, ExternalFilesView, McpToolView};
use pluto_engine::tools::{ExternalOperation, ExternalReadGrant};
use pluto_engine::visible::visible_text;
use pluto_tui::render::{RenderLine, Span};
use pluto_tui::text::{split_at_width, styled};
use pluto_tui::theme::Theme;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// A path or command keeps this many rows for as long as anything else can go.
const ITEM_ROWS: usize = 3;
/// The arguments of a call keep this many rows for as long as blank rows can
/// go.
const ARGUMENT_ROWS: usize = 4;
/// A longer list of what is missing gives way to its short form.
const MISSING_ROWS: usize = 3;

/// The narrowest prompt that still indents its rows.
const INDENTED_WIDTH: usize = 16;

const DETAIL_INDENT: &str = "  ";
const NOTE_INDENT: &str = "    ";
const CHOICE_INDENT: &str = "     ";
/// No path, note, or choice starts like this, so the content of a file cannot
/// pass for one.
const ARGUMENT_GUTTER: &str = "  │ ";

pub(super) fn render_external_approval(
    approval: &ApprovalState,
    ctx: &mut ViewContext,
    rows: usize,
) {
    let mut prompt = Prompt::new(approval, ctx);
    prompt.fit(rows);
    ctx.lines.extend(prompt.into_lines(rows));
}

/// What a block of rows is for, which decides when it has to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Decoration,
    Arguments,
    /// The path as the model wrote it, or the directory of a command.
    Asked,
    Requester,
    Note,
    /// The path, command, server, or tool that is to be approved.
    Item,
    Coverage,
    Summary,
    /// What a choice covers.
    Scope,
    Heading,
    Choice,
}

#[derive(Debug, Clone)]
struct Block {
    part: Part,
    rows: Vec<RenderLine>,
    short: Short,
}

/// How a block gets shorter without going altogether.
#[derive(Debug, Clone)]
enum Short {
    None,
    /// Other words for the same.
    Rows(Vec<RenderLine>),
    Item(Item),
    /// How many bytes of the arguments the last row stands for.
    Bytes(usize),
}

#[derive(Debug, Clone)]
struct Item {
    kind: ItemKind,
    text: String,
    hidden_characters: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    File,
    Command,
    /// Of a server or a tool, with its label.
    Name,
}

impl ItemKind {
    const fn prefix(self) -> &'static str {
        match self {
            Self::File => DETAIL_INDENT,
            Self::Command => "  $ ",
            Self::Name => "",
        }
    }
}

/// What the prompt has no room for.
#[derive(Debug, Default)]
struct Missing {
    scopes: bool,
    files: usize,
    commands: usize,
    names: usize,
    details: usize,
    argument_rows: usize,
    argument_bytes: usize,
}

/// How many characters the shortened items leave out.
#[derive(Debug, Default)]
struct HiddenCharacters {
    /// Of paths and commands.
    items: usize,
    names: usize,
}

impl Missing {
    fn sentence(&self, hidden_characters: &HiddenCharacters) -> Option<String> {
        let mut parts = Vec::new();
        if self.scopes {
            parts.push("what the choices cover".to_string());
        }
        for (count, one, many) in [
            (self.files, "file", "files"),
            (self.commands, "command", "commands"),
            (self.names, "name", "names"),
            (
                hidden_characters.items,
                "character of a path or command",
                "characters of paths or commands",
            ),
            (
                hidden_characters.names,
                "character of a name",
                "characters of names",
            ),
            (self.details, "line of details", "lines of details"),
            (
                self.argument_rows,
                "line of the arguments",
                "lines of the arguments",
            ),
            (
                self.argument_bytes,
                "more byte of the arguments",
                "more bytes of the arguments",
            ),
        ] {
            match count {
                0 => {}
                1 => parts.push(format!("1 {one}")),
                _ => parts.push(format!("{count} {many}")),
            }
        }
        (!parts.is_empty()).then(|| format!("Not shown for lack of room: {}.", parts.join(", ")))
    }

    fn short_sentence(&self) -> String {
        let lines = self.details + self.argument_rows + usize::from(self.argument_bytes > 0);
        match self.files + self.commands + self.names {
            0 => format!("{lines} lines not shown"),
            items => format!("{items} items, {lines} lines not shown"),
        }
    }
}

struct Prompt<'a> {
    blocks: Vec<Block>,
    missing: Missing,
    width: usize,
    theme: &'a Theme,
}

impl<'a> Prompt<'a> {
    fn new(approval: &ApprovalState, ctx: &ViewContext<'a, '_>) -> Self {
        let mut prompt = Self {
            blocks: Vec::new(),
            missing: Missing::default(),
            width: usize::from(ctx.width.max(1)),
            theme: ctx.theme,
        };
        prompt.decoration(rule(ctx.width.max(1), ctx.theme.status));
        prompt.blank();
        if let Some(line) = requester_line(approval, ctx, ctx.width.max(1)) {
            prompt.push(Part::Requester, vec![line]);
        }
        let heading = prompt.prose(
            "▸ ",
            "  ",
            &format!("{}{}", heading(approval.calls()), step_count(approval)),
            prompt.theme.tool_call,
        );
        prompt.push(Part::Heading, heading);
        for call in approval.calls() {
            prompt.blank();
            match (call.external_files(), call.mcp_tool()) {
                (Some(files), _) => prompt.external_call(call, files),
                (None, Some(tool)) => prompt.mcp_call(tool),
                (None, None) => prompt.other_call(call),
            }
        }
        for (call, preview) in approval.previews() {
            prompt.blank();
            let title = match approval.calls() {
                [_] => "Arguments:".to_string(),
                _ => format!("Arguments of {}:", visible_text(&call.name)),
            };
            prompt.arguments(&title, preview);
        }
        prompt.blank();
        for (index, action) in approval.actions().iter().enumerate() {
            let selected = index == approval.selected();
            let row = action_row(index, *action, selected, ctx.width.max(1), ctx.theme);
            prompt.push(Part::Choice, vec![row]);
            prompt.scope(*action, approval.calls());
        }
        prompt.blank();
        prompt.decoration(key_hint(approval, ctx.width.max(1)));
        prompt.decoration(rule(ctx.width.max(1), ctx.theme.status));
        prompt
    }

    fn external_call(&mut self, call: &ApprovalCall, files: &ExternalFilesView) {
        let summary = format!("{}: {}", visible_text(&call.name), files.summary());
        let rows = self.prose("", DETAIL_INDENT, &summary, self.theme.foreground);
        self.push(Part::Summary, rows);
        for file in &files.targets {
            self.item(ItemKind::File, file.shown_path());
            if let Some(argument) = file.shown_argument() {
                let rows = self.exact(
                    NOTE_INDENT,
                    &format!("asked for: {argument}"),
                    self.theme.muted,
                );
                self.push(Part::Asked, rows);
            }
            for note in file.notes(files.action) {
                let rows = self.prose(NOTE_INDENT, NOTE_INDENT, &note, self.theme.status);
                self.push(Part::Note, rows);
            }
        }
        if let Some(coverage) = files.coverage() {
            let rows = self.prose(
                DETAIL_INDENT,
                DETAIL_INDENT,
                coverage,
                self.theme.foreground,
            );
            self.push(Part::Coverage, rows);
        }
    }

    fn mcp_call(&mut self, tool: &McpToolView) {
        self.item(ItemKind::Name, format!("Server: {}", tool.shown_server()));
        self.item(ItemKind::Name, format!("Tool: {}", tool.shown_tool()));
        for note in tool.notes() {
            let rows = self.prose(DETAIL_INDENT, DETAIL_INDENT, &note, self.theme.status);
            self.push(Part::Note, rows);
        }
    }

    /// A call that waits in the same request for another reason.
    fn other_call(&mut self, call: &ApprovalCall) {
        let details = command_details(&call.name, &call.args);
        let summary = format!("{}: {}", visible_text(&call.name), call.reason);
        let rows = self.prose("", DETAIL_INDENT, &summary, self.theme.foreground);
        self.push(Part::Summary, rows);
        self.item(ItemKind::Command, visible_text(&details.command));
        if let Some(cwd) = details.cwd {
            let rows = self.exact(
                NOTE_INDENT,
                &format!("cwd: {}", visible_text(&cwd)),
                self.theme.muted,
            );
            self.push(Part::Asked, rows);
        }
        if details.background {
            let rows = self.prose(
                NOTE_INDENT,
                NOTE_INDENT,
                BACKGROUND_NOTICE,
                self.theme.status,
            );
            self.push(Part::Note, rows);
        }
    }

    fn arguments(&mut self, title: &str, preview: &ArgumentPreview) {
        let mut rows = self.prose("", "", title, self.theme.muted);
        for line in preview.text.lines() {
            rows.extend(self.exact(ARGUMENT_GUTTER, line, self.theme.muted));
        }
        if preview.missing_bytes > 0 {
            let marker = format!("[truncated] {} more bytes", preview.missing_bytes);
            // One row, so that leaving it out cannot leave half of it.
            let (marker, _) = split_at_width(&marker, self.width);
            rows.push(palette_line(vec![styled(&marker, self.theme.status)]));
        }
        self.blocks.push(Block {
            part: Part::Arguments,
            rows,
            short: Short::Bytes(preview.missing_bytes),
        });
    }

    fn scope(&mut self, action: ApprovalAction, calls: &[ApprovalCall]) {
        match action {
            ApprovalAction::AllowOnce => {
                let text = match calls {
                    [_] => "This call only.".to_string(),
                    _ => format!("These {} calls only.", calls.len()),
                };
                let rows = self.prose(CHOICE_INDENT, CHOICE_INDENT, &text, self.theme.muted);
                self.push(Part::Scope, rows);
            }
            ApprovalAction::AllowSession => self.session_scope(calls),
            // No call shown here offers the first one, and the others allow
            // nothing.
            ApprovalAction::AllowWorkspace
            | ApprovalAction::Reject
            | ApprovalAction::RejectWithFeedback => {}
        }
    }

    fn session_scope(&mut self, calls: &[ApprovalCall]) {
        let mut scopes: Vec<&ExternalReadGrant> = Vec::new();
        for scope in calls
            .iter()
            .filter_map(|call| call.external_files()?.session_scope.as_ref())
        {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
        let mut rows = Vec::new();
        for scope in &scopes {
            let path = pluto_engine::visible::visible_path(scope.path());
            let text = scope.session_coverage(&path);
            rows.extend(self.prose_around(&text, &path));
        }
        let mut short = self.prose(
            CHOICE_INDENT,
            CHOICE_INDENT,
            &coverage_above(&scopes),
            self.theme.muted,
        );
        let mut others: Vec<&str> = Vec::new();
        for call in calls.iter().filter(|call| call.external_files().is_none()) {
            if !others.contains(&call.name.as_str()) {
                others.push(&call.name);
            }
        }
        for name in others {
            let text = format!(
                "{}: the same call again, also with more arguments, until the session closes.",
                visible_text(name)
            );
            let other = self.prose(CHOICE_INDENT, CHOICE_INDENT, &text, self.theme.muted);
            rows.extend(other.iter().cloned());
            short.extend(other);
        }
        self.blocks.push(Block {
            part: Part::Scope,
            rows,
            short: Short::Rows(short),
        });
    }

    fn item(&mut self, kind: ItemKind, text: String) {
        let rows = self.item_rows(kind, &text);
        self.blocks.push(Block {
            part: Part::Item,
            rows,
            short: Short::Item(Item {
                kind,
                text,
                hidden_characters: 0,
            }),
        });
    }

    fn item_rows(&self, kind: ItemKind, text: &str) -> Vec<RenderLine> {
        let rows = hard_wrap(text, self.room(NOTE_INDENT));
        self.indented(kind.prefix(), NOTE_INDENT, rows, self.theme.foreground)
    }

    fn push(&mut self, part: Part, rows: Vec<RenderLine>) {
        self.blocks.push(Block {
            part,
            rows,
            short: Short::None,
        });
    }

    fn decoration(&mut self, line: RenderLine) {
        self.push(Part::Decoration, vec![line]);
    }

    fn blank(&mut self) {
        self.decoration(palette_line(vec![Span::plain("")]));
    }

    /// `indent`, or nothing where it would take most of a row.
    fn indent<'i>(&self, indent: &'i str) -> &'i str {
        if self.width < INDENTED_WIDTH {
            ""
        } else {
            indent
        }
    }

    /// The columns to the right of `indent`.
    fn room(&self, indent: &str) -> usize {
        self.width - self.indent(indent).width()
    }

    fn indented(
        &self,
        first: &str,
        rest: &str,
        rows: Vec<String>,
        color: Color,
    ) -> Vec<RenderLine> {
        rows.iter()
            .enumerate()
            .map(|(index, row)| {
                let indent = self.indent(if index == 0 { first } else { rest });
                palette_line(vec![styled(&format!("{indent}{row}"), color)])
            })
            .collect()
    }

    /// Our own words, which break between words.
    fn prose(&self, first: &str, rest: &str, text: &str, color: Color) -> Vec<RenderLine> {
        let words: Vec<_> = text.split_whitespace().collect();
        let room = self.room(if first.width() > rest.width() {
            first
        } else {
            rest
        });
        self.indented(first, rest, flow(&words, room), color)
    }

    /// `text` with `path` in it, which only breaks where it must.
    fn prose_around(&self, text: &str, path: &str) -> Vec<RenderLine> {
        let Some((before, after)) = text.split_once(path) else {
            return self.prose(CHOICE_INDENT, CHOICE_INDENT, text, self.theme.muted);
        };
        let glued = after.find(' ').unwrap_or(after.len());
        let path = format!("{path}{}", &after[..glued]);
        let mut words: Vec<_> = before.split_whitespace().collect();
        words.push(&path);
        words.extend(after[glued..].split_whitespace());
        let rows = flow(&words, self.room(CHOICE_INDENT));
        self.indented(CHOICE_INDENT, CHOICE_INDENT, rows, self.theme.muted)
    }

    /// Text of which every character counts.
    fn exact(&self, indent: &str, text: &str, color: Color) -> Vec<RenderLine> {
        self.indented(indent, indent, hard_wrap(text, self.room(indent)), color)
    }

    fn missing_rows(&self) -> Vec<RenderLine> {
        let mut hidden_characters = HiddenCharacters::default();
        for block in &self.blocks {
            match &block.short {
                Short::Item(item) => match item.kind {
                    ItemKind::File | ItemKind::Command => {
                        hidden_characters.items += item.hidden_characters;
                    }
                    ItemKind::Name => hidden_characters.names += item.hidden_characters,
                },
                Short::None | Short::Rows(_) | Short::Bytes(_) => {}
            }
        }
        let Some(sentence) = self.missing.sentence(&hidden_characters) else {
            return Vec::new();
        };
        let rows = self.prose("", "", &sentence, self.theme.status);
        if rows.len() <= MISSING_ROWS {
            return rows;
        }
        self.prose("", "", &self.missing.short_sentence(), self.theme.status)
    }

    /// How many rows too many there are.
    fn excess(&self, rows: usize) -> usize {
        let height: usize = self.blocks.iter().map(|block| block.rows.len()).sum();
        (height + self.missing_rows().len()).saturating_sub(rows)
    }

    fn fit(&mut self, rows: usize) {
        if self.excess(rows) == 0 {
            return;
        }
        let whole = self.blocks.clone();
        self.trim_arguments(ARGUMENT_ROWS, rows);
        if self.excess(rows) == 0 {
            return;
        }
        self.missing = Missing::default();
        self.blocks = whole;
        self.blocks.retain(|block| block.part != Part::Decoration);
        self.trim_arguments(0, rows);
        for part in [Part::Asked, Part::Requester] {
            self.drop_last(part, 0, rows);
        }
        if self.excess(rows) > 0 {
            self.shorten_scopes();
        }
        self.drop_last(Part::Note, 0, rows);
        self.shorten_items(ITEM_ROWS, rows);
        self.drop_last(Part::Item, 1, rows);
        for part in [Part::Coverage, Part::Summary, Part::Scope] {
            self.drop_last(part, 0, rows);
        }
        self.shorten_items(1, rows);
        for part in [Part::Heading, Part::Item] {
            self.drop_last(part, 0, rows);
        }
    }

    /// Takes rows from the end of the arguments, from the last call on, down to
    /// `keep` for each call. Without any row their title goes too.
    fn trim_arguments(&mut self, keep: usize, rows: usize) {
        loop {
            let excess = self.excess(rows);
            if excess == 0 {
                return;
            }
            let Some(index) = self
                .blocks
                .iter()
                .rposition(|block| block.part == Part::Arguments && block.rows.len() > 1 + keep)
            else {
                return;
            };
            let block = &mut self.blocks[index];
            if let Short::Bytes(bytes @ 1..) = block.short {
                block.short = Short::Bytes(0);
                block.rows.pop();
                self.missing.argument_bytes += bytes;
                continue;
            }
            let left = (block.rows.len() - 1).saturating_sub(excess).max(keep);
            self.missing.argument_rows += block.rows.len() - 1 - left;
            if left == 0 {
                self.blocks.remove(index);
            } else {
                block.rows.truncate(1 + left);
            }
        }
    }

    /// Removes blocks of `part` from the last one on, down to `keep` of them.
    fn drop_last(&mut self, part: Part, keep: usize, rows: usize) {
        let mut left = self
            .blocks
            .iter()
            .filter(|block| block.part == part)
            .count();
        while left > keep && self.excess(rows) > 0 {
            let Some(index) = self.blocks.iter().rposition(|block| block.part == part) else {
                return;
            };
            let block = self.blocks.remove(index);
            left -= 1;
            match (part, block.short) {
                (_, Short::Item(item)) => match item.kind {
                    ItemKind::File => self.missing.files += 1,
                    ItemKind::Command => self.missing.commands += 1,
                    ItemKind::Name => self.missing.names += 1,
                },
                (Part::Scope, _) => self.missing.scopes = true,
                (_, Short::None | Short::Rows(_) | Short::Bytes(_)) => {
                    self.missing.details += block.rows.len();
                }
            }
        }
    }

    fn shorten_scopes(&mut self) {
        for block in &mut self.blocks {
            if let Short::Rows(short) = &mut block.short
                && short.len() < block.rows.len()
            {
                block.rows = std::mem::take(short);
                block.short = Short::None;
            }
        }
    }

    /// Cuts the middle out of items, from the last one on, down to `keep` rows.
    fn shorten_items(&mut self, keep: usize, rows: usize) {
        let room = self.room(NOTE_INDENT);
        for index in (0..self.blocks.len()).rev() {
            loop {
                let excess = self.excess(rows);
                if excess == 0 {
                    return;
                }
                let height = self.blocks[index].rows.len();
                let Short::Item(item) = &mut self.blocks[index].short else {
                    break;
                };
                let (short, hidden) =
                    shorten(&item.text, height.saturating_sub(excess).max(keep), room);
                // In a prompt a few columns wide the mark itself takes rows.
                if short.len() >= height {
                    break;
                }
                item.hidden_characters = hidden;
                let kind = item.kind;
                self.blocks[index].rows =
                    self.indented(kind.prefix(), NOTE_INDENT, short, self.theme.foreground);
            }
        }
    }

    fn into_lines(self, rows: usize) -> Vec<RenderLine> {
        let missing = if self.excess(rows) == 0 {
            self.missing_rows()
        } else {
            Vec::new()
        };
        let mut above = self.blocks;
        let choices = above
            .iter()
            .position(|block| block.part == Part::Choice)
            .unwrap_or(above.len());
        let mut below = above.split_off(choices);
        // The blank row between the details and the choices.
        if let Some(blank) = above.pop_if(|block| block.part == Part::Decoration) {
            below.insert(0, blank);
        }
        let rows = |blocks: Vec<Block>| blocks.into_iter().flat_map(|block| block.rows);
        rows(above).chain(missing).chain(rows(below)).collect()
    }
}

fn heading(calls: &[ApprovalCall]) -> String {
    if calls.iter().any(|call| call.mcp_tool().is_some()) {
        return "Call MCP tool?".to_string();
    }
    let any = |operation| {
        calls
            .iter()
            .filter_map(ApprovalCall::external_files)
            .any(|files| files.operation() == operation)
    };
    let others = calls.iter().any(|call| call.external_files().is_none());
    let kinds = match (
        any(ExternalOperation::Read),
        any(ExternalOperation::Write),
        others,
    ) {
        (true, false, false) => "external file read",
        (false, true, false) => "external file write",
        (true, true, false) => "external file read and write",
        (true, false, true) => "external file read and other calls",
        (false, true, true) => "external file write and other calls",
        (true, true, true) => "external file read, write, and other calls",
        (false, false, _) => "calls",
    };
    format!("Approve {kinds}?")
}

/// What a session answer covers, for a prompt that has just named the paths.
fn coverage_above(scopes: &[&ExternalReadGrant]) -> String {
    let is_folder = |scope: &ExternalReadGrant| match scope {
        ExternalReadGrant::File { .. } => false,
        ExternalReadGrant::DirSubtree { .. } => true,
    };
    if let [scope] = scopes {
        return scope.session_coverage(if is_folder(scope) {
            "the folder above"
        } else {
            "the file above"
        });
    }
    let inside = if scopes.iter().any(|scope| is_folder(scope)) {
        " and everything inside the folders, except credential files and Pluto's own data"
    } else {
        ""
    };
    format!(
        "Every read of the {} paths above{inside}. Includes child agents. Lasts until the \
         session closes.",
        scopes.len()
    )
}

/// Rows of at most `width` columns. A word breaks only if no row can hold it.
fn flow(words: &[&str], width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for word in words {
        match rows.last_mut() {
            Some(row) if row.width() + 1 + word.width() <= width => {
                row.push(' ');
                row.push_str(word);
            }
            Some(_) | None => rows.extend(hard_wrap(word, width)),
        }
    }
    rows
}

/// Rows of at most `width` columns, broken without regard to words.
///
/// A break moves back by a few characters if it would leave a space at the end
/// or the start of a row, where nobody sees it.
fn hard_wrap(text: &str, width: usize) -> Vec<String> {
    let columns = |row: &[char]| -> usize { row.iter().filter_map(|shown| shown.width()).sum() };
    let mut rows = Vec::new();
    let mut row: Vec<char> = Vec::new();
    let mut used = 0;
    for character in text.chars() {
        let needed = character.width().unwrap_or(0);
        if !row.is_empty() && used + needed > width {
            let carried = row.split_off(break_before(&row, character));
            rows.push(row.iter().collect());
            row = carried;
            used = columns(&row);
            // Only in a prompt a few columns wide.
            if !row.is_empty() && used + needed > width {
                rows.push(row.drain(..).collect());
                used = 0;
            }
        }
        row.push(character);
        used += needed;
    }
    rows.push(row.iter().collect());
    rows
}

/// How many characters of the full `row` stay on it when `next` does not fit.
fn break_before(row: &[char], next: char) -> usize {
    const LOOK_BACK: usize = 8;
    (1..=row.len())
        .rev()
        .take(LOOK_BACK)
        .find(|kept| row[kept - 1] != ' ' && *row.get(*kept).unwrap_or(&next) != ' ')
        .unwrap_or(row.len())
}

/// The start and the end of `text` in at most `rows` rows, with how many
/// characters are missing between them.
fn shorten(text: &str, rows: usize, width: usize) -> (Vec<String>, usize) {
    let characters: Vec<char> = text.chars().collect();
    let cut = |kept: usize| {
        let head = kept / 2;
        let hidden = characters.len() - kept;
        let short: String = characters[..head]
            .iter()
            .copied()
            .chain(format!("…{hidden} more…").chars())
            .chain(
                characters[characters.len() - (kept - head)..]
                    .iter()
                    .copied(),
            )
            .collect();
        (hard_wrap(&short, width), hidden)
    };
    let mut best = cut(0);
    let (mut low, mut high) = (0, (rows * width).min(characters.len().saturating_sub(1)));
    while low < high {
        let kept = (low + high).div_ceil(2);
        let candidate = cut(kept);
        if candidate.0.len() <= rows {
            best = candidate;
            low = kept;
        } else {
            high = kept - 1;
        }
    }
    best
}

#[cfg(test)]
mod tests;
