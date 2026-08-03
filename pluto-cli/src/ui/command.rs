//! Slash-command registry and resolution (UI_FRAMEWORK_PLAN.md, Phase 3).
//!
//! All slash-command parsing—palette selection, raw input resolution, and the
//! `expand` no-op semantics—lives here, never in `main.rs`. The palette
//! candidates (for display) and the parser share this single registry, so a
//! command can never be added without its effect and both entry points resolve
//! identically.

use crate::ui::model::{CommandEffect, Screen, UiLayout};

/// A command the palette offers and the Enter handler executes. Display-first:
/// `name` is the leading-segment exact match, `summary` is one line of help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub summary: &'static str,
    pub effect: CommandEffect,
}

/// The palette-visible command registry (theme + layout). `expand`/`quit` are
/// recognized as slash commands but are not palette rows.
pub const COMMAND_REGISTRY: &[CommandSpec] = &[
    CommandSpec {
        name: "theme kanagawa-wave",
        summary: "Kanagawa Wave",
        effect: CommandEffect::SetTheme("kanagawa-wave"),
    },
    CommandSpec {
        name: "theme kanagawa-lotus",
        summary: "Kanagawa Lotus",
        effect: CommandEffect::SetTheme("kanagawa-lotus"),
    },
    CommandSpec {
        name: "theme catppuccin-mocha",
        summary: "Catppuccin Mocha",
        effect: CommandEffect::SetTheme("catppuccin-mocha"),
    },
    CommandSpec {
        name: "theme catppuccin-latte",
        summary: "Catppuccin Latte",
        effect: CommandEffect::SetTheme("catppuccin-latte"),
    },
    CommandSpec {
        name: "theme tokyo-night",
        summary: "Tokyo Night",
        effect: CommandEffect::SetTheme("tokyo-night"),
    },
    CommandSpec {
        name: "theme nord",
        summary: "Nord",
        effect: CommandEffect::SetTheme("nord"),
    },
    CommandSpec {
        name: "theme gruvbox-dark",
        summary: "Gruvbox Dark",
        effect: CommandEffect::SetTheme("gruvbox-dark"),
    },
    CommandSpec {
        name: "theme rose-pine",
        summary: "Rosé Pine",
        effect: CommandEffect::SetTheme("rose-pine"),
    },
    CommandSpec {
        name: "theme solarized-dark",
        summary: "Solarized Dark",
        effect: CommandEffect::SetTheme("solarized-dark"),
    },
    CommandSpec {
        name: "theme one-dark",
        summary: "One Dark",
        effect: CommandEffect::SetTheme("one-dark"),
    },
    CommandSpec {
        name: "theme dracula",
        summary: "Dracula",
        effect: CommandEffect::SetTheme("dracula"),
    },
    CommandSpec {
        name: "theme everforest",
        summary: "Everforest",
        effect: CommandEffect::SetTheme("everforest"),
    },
    CommandSpec {
        name: "theme ayu-mirage",
        summary: "Ayu Mirage",
        effect: CommandEffect::SetTheme("ayu-mirage"),
    },
    CommandSpec {
        name: "layout zen",
        summary: "distraction-free mode",
        effect: CommandEffect::SetLayout(UiLayout::Zen),
    },
    CommandSpec {
        name: "layout transcript",
        summary: "full terminal chrome",
        effect: CommandEffect::SetLayout(UiLayout::Transcript),
    },
];

/// The resolution of an Enter with the current screen: either a normal prompt
/// submission, or a command to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandResolution {
    /// Input is not a recognized command — submit it to the agent normally.
    Prompt,
    /// Apply `effect` and clear the input.
    Effect(CommandEffect),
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
        return CommandResolution::Effect(command.effect);
    }
    if !screen.input.trim_start().starts_with('/') {
        return CommandResolution::Prompt;
    }
    let trimmed = screen.input.trim();
    let name = trimmed.strip_prefix('/').map(str::trim);
    if let Some(spec) = COMMAND_REGISTRY.iter().find(|spec| name == Some(spec.name)) {
        return CommandResolution::Effect(spec.effect);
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
    use super::{COMMAND_REGISTRY, CommandEffect, CommandResolution, resolve_enter};
    use crate::ui::model::{Screen, UiLayout};

    fn fill(screen: &mut Screen, text: &str) {
        for c in text.chars() {
            screen.push_char(c);
        }
    }

    #[test]
    fn registry_is_exhaustive_for_palette() {
        assert_eq!(COMMAND_REGISTRY.len(), 15);
        assert!(
            COMMAND_REGISTRY
                .iter()
                .all(|spec| spec.name.starts_with("theme") || spec.name.starts_with("layout"))
        );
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
