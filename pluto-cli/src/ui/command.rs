//! Slash-command tree and resolution (UI_FRAMEWORK_PLAN.md, Phase 3).
//!
//! All slash-command parsing—palette selection, raw input resolution, and the
//! `expand` no-op semantics—lives here, never in `main.rs`. Raw parsing keeps
//! one canonical recursive tree; compatibility aliases are kept separately.

use crate::ui::model::{CommandEffect, Screen, UiLayout};

/// One node in the canonical command tree. Groups only describe navigation;
/// executable effects exist only on leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandNode {
    Group {
        name: &'static str,
        summary: &'static str,
        children: &'static [CommandNode],
    },
    Leaf {
        name: &'static str,
        summary: &'static str,
        effect: CommandEffect,
    },
}

impl CommandNode {
    pub const fn group(
        name: &'static str,
        summary: &'static str,
        children: &'static [CommandNode],
    ) -> Self {
        Self::Group {
            name,
            summary,
            children,
        }
    }

    pub const fn leaf(name: &'static str, summary: &'static str, effect: CommandEffect) -> Self {
        Self::Leaf {
            name,
            summary,
            effect,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Group { name, .. } | Self::Leaf { name, .. } => name,
        }
    }

    pub const fn summary(self) -> &'static str {
        match self {
            Self::Group { summary, .. } | Self::Leaf { summary, .. } => summary,
        }
    }

    pub const fn children(self) -> &'static [CommandNode] {
        match self {
            Self::Group { children, .. } => children,
            Self::Leaf { .. } => &[],
        }
    }

    pub const fn is_group(self) -> bool {
        matches!(self, Self::Group { .. })
    }

    pub const fn effect(self) -> Option<CommandEffect> {
        match self {
            Self::Leaf { effect, .. } => Some(effect),
            Self::Group { .. } => None,
        }
    }
}

/// The single source of truth for palette entries and canonical raw commands.
pub static COMMAND_TREE: &[CommandNode] = &[
    CommandNode::group(
        "theme",
        "choose a theme",
        &[
            CommandNode::leaf(
                "kanagawa-wave",
                "Kanagawa Wave",
                CommandEffect::SetTheme("kanagawa-wave"),
            ),
            CommandNode::leaf(
                "kanagawa-lotus",
                "Kanagawa Lotus",
                CommandEffect::SetTheme("kanagawa-lotus"),
            ),
            CommandNode::leaf(
                "catppuccin-mocha",
                "Catppuccin Mocha",
                CommandEffect::SetTheme("catppuccin-mocha"),
            ),
            CommandNode::leaf(
                "catppuccin-latte",
                "Catppuccin Latte",
                CommandEffect::SetTheme("catppuccin-latte"),
            ),
            CommandNode::leaf(
                "tokyo-night",
                "Tokyo Night",
                CommandEffect::SetTheme("tokyo-night"),
            ),
            CommandNode::leaf("nord", "Nord", CommandEffect::SetTheme("nord")),
            CommandNode::leaf(
                "gruvbox-dark",
                "Gruvbox Dark",
                CommandEffect::SetTheme("gruvbox-dark"),
            ),
            CommandNode::leaf(
                "rose-pine",
                "Rosé Pine",
                CommandEffect::SetTheme("rose-pine"),
            ),
            CommandNode::leaf(
                "solarized-dark",
                "Solarized Dark",
                CommandEffect::SetTheme("solarized-dark"),
            ),
            CommandNode::leaf("one-dark", "One Dark", CommandEffect::SetTheme("one-dark")),
            CommandNode::leaf("dracula", "Dracula", CommandEffect::SetTheme("dracula")),
            CommandNode::leaf(
                "everforest",
                "Everforest",
                CommandEffect::SetTheme("everforest"),
            ),
            CommandNode::leaf(
                "ayu-mirage",
                "Ayu Mirage",
                CommandEffect::SetTheme("ayu-mirage"),
            ),
        ],
    ),
    CommandNode::group(
        "layout",
        "choose a layout",
        &[
            CommandNode::leaf(
                "zen",
                "distraction-free mode",
                CommandEffect::SetLayout(UiLayout::Zen),
            ),
            CommandNode::leaf(
                "transcript",
                "full terminal chrome",
                CommandEffect::SetLayout(UiLayout::Transcript),
            ),
        ],
    ),
    CommandNode::leaf("expand", "expand tool output", CommandEffect::Expand(None)),
    CommandNode::leaf("quit", "exit pluto", CommandEffect::Quit),
];

pub fn node_at_path(path: &[&str]) -> Option<&'static CommandNode> {
    let mut children = COMMAND_TREE;
    let mut current = None;
    for segment in path {
        let node = children.iter().find(|node| node.name() == *segment)?;
        current = Some(node);
        children = node.children();
    }
    current
}

pub fn canonical_command(path: &[&str]) -> Option<CommandEffect> {
    node_at_path(path).and_then(|node| node.effect())
}

/// The resolution of an Enter with the current screen: either a normal prompt
/// submission, or a command to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandResolution {
    /// Input is not a recognized command — submit it to the agent normally.
    Prompt,
    /// Apply `effect` and clear the input.
    Effect(CommandEffect),
    OpenGroup,
}

/// Resolve what Enter should do, using identical logic for a palette selection
/// and a raw typed command:
///
/// 1. An open palette with a matched selection wins over raw text.
/// 2. A raw input that is an exact registry command (`/theme dark`) executes.
/// 3. `/expand` (no-op or with a numeric ordinal) executes; it always clears
///    the input, even when nothing is expandable.
/// 4. `/quit` requests shutdown.
/// 5. Anything else (including unknown `/...`, and non-`/` input) is `Prompt`.
pub fn resolve_enter(screen: &Screen) -> CommandResolution {
    if let Some(command) = screen.palette_selected_command() {
        if command.is_group() {
            return CommandResolution::OpenGroup;
        }
        return CommandResolution::Effect(command.effect().expect("leaf has an effect"));
    }
    if !screen.input.trim_start().starts_with('/') {
        return CommandResolution::Prompt;
    }
    let trimmed = screen.input.trim();
    let name = trimmed.strip_prefix('/').map(str::trim);
    if let Some(parts) = name.map(|command| command.split_whitespace().collect::<Vec<_>>())
        && let Some(effect) = canonical_command(&parts)
    {
        return CommandResolution::Effect(effect);
    }
    if matches!(name, Some("theme dark" | "theme light")) {
        return CommandResolution::Effect(CommandEffect::SetTheme(if name == Some("theme dark") {
            "kanagawa-wave"
        } else {
            "kanagawa-lotus"
        }));
    }
    if trimmed == "/expand" {
        return CommandResolution::Effect(CommandEffect::Expand(None));
    }
    if let Some(ordinal) = trimmed
        .strip_prefix("/expand ")
        .and_then(|rest| rest.trim().parse::<usize>().ok())
    {
        return CommandResolution::Effect(CommandEffect::Expand(Some(ordinal)));
    }
    if trimmed == "/quit" {
        return CommandResolution::Effect(CommandEffect::Quit);
    }
    CommandResolution::Prompt
}

#[cfg(test)]
mod tests {
    use super::{COMMAND_TREE, CommandEffect, CommandResolution, canonical_command, resolve_enter};
    use crate::ui::model::{Screen, UiLayout};

    fn fill(screen: &mut Screen, text: &str) {
        for c in text.chars() {
            screen.push_char(c);
        }
    }

    #[test]
    fn tree_contains_root_and_recursive_commands() {
        assert_eq!(COMMAND_TREE.len(), 4);
        assert_eq!(
            canonical_command(&["theme", "kanagawa-wave"]),
            Some(CommandEffect::SetTheme("kanagawa-wave"))
        );
        assert_eq!(
            canonical_command(&["layout", "transcript"]),
            Some(CommandEffect::SetLayout(UiLayout::Transcript))
        );
        assert_eq!(canonical_command(&["theme"]), None);
    }

    #[test]
    fn non_command_input_is_prompt() {
        let mut screen = Screen::new();
        assert_eq!(resolve_enter(&screen), CommandResolution::Prompt);
        fill(&mut screen, "theme dark"); // no `/` — never a command
        assert_eq!(resolve_enter(&screen), CommandResolution::Prompt);
    }

    #[test]
    fn raw_theme_command_resolves() {
        let mut screen = Screen::new();
        fill(&mut screen, "/theme dark");
        assert_eq!(
            resolve_enter(&screen),
            CommandResolution::Effect(CommandEffect::SetTheme("kanagawa-wave"))
        );
    }

    #[test]
    fn raw_layout_command_resolves() {
        let mut screen = Screen::new();
        fill(&mut screen, "/layout zen");
        assert_eq!(
            resolve_enter(&screen),
            CommandResolution::Effect(CommandEffect::SetLayout(UiLayout::Zen))
        );
    }

    #[test]
    fn expand_resolves_in_both_forms() {
        let mut screen = Screen::new();
        fill(&mut screen, "/expand");
        assert_eq!(
            resolve_enter(&screen),
            CommandResolution::Effect(CommandEffect::Expand(None))
        );
        let mut screen = Screen::new();
        fill(&mut screen, "/expand 2");
        assert_eq!(
            resolve_enter(&screen),
            CommandResolution::Effect(CommandEffect::Expand(Some(2)))
        );
    }

    #[test]
    fn unknown_slash_falls_through_to_prompt() {
        let mut screen = Screen::new();
        fill(&mut screen, "/abcdef");
        assert_eq!(resolve_enter(&screen), CommandResolution::Prompt);
        // Non-numeric /expand arg falls through, matching the old behaviour.
        let mut screen = Screen::new();
        fill(&mut screen, "/expand many");
        assert_eq!(resolve_enter(&screen), CommandResolution::Prompt);
    }

    #[test]
    fn palette_selection_wins_over_raw_text() {
        let mut screen = Screen::new();
        fill(&mut screen, "/layout ");
        assert_eq!(screen.palette_candidates().len(), 2);
        screen.palette_down(); // layout transcript
        assert_eq!(
            resolve_enter(&screen),
            CommandResolution::Effect(CommandEffect::SetLayout(UiLayout::Transcript))
        );
    }
}
