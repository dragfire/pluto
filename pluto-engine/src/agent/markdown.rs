//! Markdown-with-frontmatter agent files.
//!
//! A system prompt is prose. Forcing it into a TOML string (`[[agents]]`) meant
//! escaping, indentation guesswork, and no way to keep the prompt under version
//! control next to the notes that explain it. The file format here puts the
//! settings in a `+++` TOML block and the prompt in the body, where prose
//! belongs.

use std::path::Path;

use serde::Deserialize;

use super::budget::PromptTurnBudget;
use super::catalog::{AgentCatalogError, AgentDefinition, AgentSource};
use super::spec::{AgentSpec, ToolFilter};

/// The fence that opens and closes the frontmatter block. `+++` rather than
/// `---`: the block is TOML, and `---` is the YAML convention. Using the wrong
/// fence invites YAML in a TOML parser and an error message that blames the
/// wrong thing.
const FENCE: &str = "+++";

/// The settings half of an agent file.
///
/// `deny_unknown_fields` because the failure it prevents is silent: a
/// `max_tokens = 40` typo for `max_history_bytes` would otherwise parse cleanly
/// and the agent would run with a limit the author never set. It is also what
/// rejects the removed `max_turns` key here without a dedicated check.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frontmatter {
    /// Defaults to the file stem, so the common case needs no key at all.
    #[serde(default)]
    name: Option<String>,
    /// `None` means "follow whatever model is active", which is what a custom
    /// agent almost always wants. A value here pins the agent to one provider
    /// and survives model switches.
    #[serde(default)]
    provider: Option<String>,
    /// One line, shown beside the name in `/agent` and the picker.
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    tools: ToolFilter,
    #[serde(default)]
    budget: PromptTurnBudget,
    #[serde(default)]
    max_history_bytes: Option<usize>,
}

/// Parse one agent file. `source` is what the definition will report as its
/// origin — the caller knows whether this came from the agents directory or
/// from `--agent-file`, and the parser does not.
pub(super) fn parse(
    path: &Path,
    contents: &str,
    source: AgentSource,
) -> Result<AgentDefinition, AgentCatalogError> {
    let (frontmatter, body) = split(path, contents)?;

    let frontmatter: Frontmatter =
        toml::from_str(frontmatter).map_err(|error| AgentCatalogError::Frontmatter {
            path: path.to_path_buf(),
            source: error,
        })?;

    let body = body.trim();
    if body.is_empty() {
        return Err(AgentCatalogError::EmptyBody {
            path: path.to_path_buf(),
        });
    }

    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let name = match frontmatter.name {
        Some(name) => {
            // Not an error: `--agent-file /tmp/x.md` has no meaningful stem, and
            // a rename should not be a hard failure. But a disagreement is
            // nearly always a half-finished rename, and silence there costs an
            // afternoon.
            if !stem.is_empty() && stem != name {
                tracing::warn!(
                    path = %path.display(),
                    file_stem = stem,
                    declared = %name,
                    "agent file name disagrees with its file stem; the declared name wins"
                );
            }
            name
        }
        None => stem.to_string(),
    };
    if name.trim().is_empty() {
        return Err(AgentCatalogError::MissingName {
            path: path.to_path_buf(),
        });
    }

    Ok(AgentDefinition::new(
        AgentSpec {
            name,
            // Empty means unpinned. `AgentCatalog::resolve` substitutes the
            // active model, which is what keeps agent choice and model choice
            // independent axes.
            provider: frontmatter.provider.unwrap_or_default(),
            system_prompt: body.to_string(),
            tools: frontmatter.tools,
            budget: frontmatter.budget,
            max_history_bytes: frontmatter.max_history_bytes,
        },
        source,
        frontmatter.description,
    ))
}

/// Split a file into its frontmatter block and its body.
///
/// The opening fence must be the first non-empty line and must be alone on that
/// line; a `+++` appearing inside the prompt body is therefore not a terminator
/// candidate, because the search stops at the first closing fence.
fn split<'a>(path: &Path, contents: &'a str) -> Result<(&'a str, &'a str), AgentCatalogError> {
    let text = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    // `split_inclusive`, not `lines`: `lines` drops the terminator, so a
    // cursor advanced by `line.len() + 1` is one byte short for every CRLF
    // line and the closing fence is then located in the wrong place. Keeping
    // the terminator on each piece makes the arithmetic exact for both
    // endings, and `trim` still recognizes a fence followed by `\r`.
    let mut pieces = text.split_inclusive('\n');

    let Some(open) = pieces.next().filter(|line| line.trim() == FENCE) else {
        return Err(AgentCatalogError::MissingFrontmatter {
            path: path.to_path_buf(),
        });
    };

    // Offsets rather than a re-join: the body must survive byte-for-byte,
    // including its blank lines, because it is a prompt and whitespace in a
    // prompt is authored.
    let after_open = open.len();
    let mut cursor = after_open;
    for piece in pieces {
        if piece.trim() == FENCE {
            // `piece` carries its own terminator, so this is already the first
            // byte of the body.
            let body_start = cursor + piece.len();
            return Ok((&text[after_open..cursor], &text[body_start..]));
        }
        cursor += piece.len();
    }

    Err(AgentCatalogError::UnterminatedFrontmatter {
        path: path.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use super::*;
    use crate::agent::budget::DEFAULT_MAX_ACTIVE_SECS;
    use std::path::PathBuf;

    fn parse_str(name: &str, contents: &str) -> Result<AgentDefinition, AgentCatalogError> {
        let path = PathBuf::from(format!("/agents/{name}.md"));
        parse(&path, contents, AgentSource::Markdown(path.clone()))
    }

    /// R19. `str::lines` drops a CRLF terminator entirely, so a cursor
    /// advanced by `line.len() + 1` fell a byte behind per line and the
    /// closing fence was located in the wrong place — a file saved by a
    /// Windows editor could not be loaded at all, on any platform.
    #[test]
    fn line_endings_do_not_change_what_is_parsed() {
        let unix = "+++\nname = \"agent\"\ndescription = \"d\"\n+++\nReview prompt.\n";
        let windows = unix.replace('\n', "\r\n");
        let mixed = "+++\r\nname = \"agent\"\ndescription = \"d\"\r\n+++\nReview prompt.\n";

        for (label, contents) in [("lf", unix), ("crlf", windows.as_str()), ("mixed", mixed)] {
            let parsed =
                parse_str("agent", contents).unwrap_or_else(|error| panic!("{label}: {error}"));
            assert_eq!(parsed.spec().name, "agent", "{label}");
            assert_eq!(
                parsed.spec().system_prompt.trim_end(),
                "Review prompt.",
                "{label}"
            );
        }
    }

    /// `split` returns the body bytes exactly, for either line ending — the
    /// closing fence's own terminator is consumed and nothing else is. (What
    /// `parse` then does is trim the ends; the interior is guarded by
    /// `the_body_keeps_its_interior_blank_lines`.)
    #[test]
    fn split_returns_the_body_after_the_fence_for_either_line_ending() {
        let path = PathBuf::from("/agents/a.md");
        let cases = [
            (
                "lf",
                "+++\nname = \"a\"\n+++\nbody\n\nmore\n",
                "name = \"a\"\n",
                "body\n\nmore\n",
            ),
            (
                "crlf",
                "+++\r\nname = \"a\"\r\n+++\r\nbody\r\n\r\nmore\r\n",
                "name = \"a\"\r\n",
                "body\r\n\r\nmore\r\n",
            ),
            (
                "no trailing newline",
                "+++\nname = \"a\"\n+++\nbody",
                "name = \"a\"\n",
                "body",
            ),
            (
                "empty body",
                "+++\nname = \"a\"\n+++\n",
                "name = \"a\"\n",
                "",
            ),
        ];

        for (label, contents, frontmatter, body) in cases {
            let split = split(&path, contents).unwrap_or_else(|error| panic!("{label}: {error}"));
            assert_eq!(split, (frontmatter, body), "{label}");
        }
    }

    #[test]
    fn a_full_file_round_trips_into_a_spec() {
        let definition = parse_str(
            "reviewer",
            "+++\nname = \"reviewer\"\nprovider = \"openrouter\"\ndescription = \"Reviews\"\ntools = [\"read_file\"]\nmax_history_bytes = 2048\n\n[budget]\nmax_model_requests = 40\nmax_total_tokens = 1000\n+++\n\nYou review code.\n",
        )
        .expect("valid agent file");

        assert_eq!(definition.name(), "reviewer");
        assert_eq!(definition.description(), Some("Reviews"));
        let spec = definition.spec();
        assert_eq!(spec.provider, "openrouter");
        assert_eq!(spec.system_prompt, "You review code.");
        assert_eq!(
            spec.tools,
            ToolFilter::Subset(vec!["read_file".to_string()])
        );
        assert_eq!(spec.budget.max_model_requests.get(), 40);
        assert_eq!(
            spec.budget.max_total_tokens.map(NonZeroU64::get),
            Some(1000)
        );
        // Unnamed dimensions keep their defaults rather than resetting to zero.
        assert_eq!(spec.budget.max_active_secs, DEFAULT_MAX_ACTIVE_SECS);
        assert_eq!(spec.max_history_bytes, Some(2048));
    }

    #[test]
    fn an_empty_frontmatter_takes_the_name_from_the_file_stem_and_pins_no_provider() {
        let definition = parse_str("reviewer", "+++\n+++\nYou review code.\n").expect("valid");
        assert_eq!(definition.name(), "reviewer");
        assert_eq!(definition.spec().provider, "");
        assert_eq!(definition.spec().budget, PromptTurnBudget::default());
        assert_eq!(definition.spec().tools, ToolFilter::All);
    }

    /// Blank lines inside a prompt are authored, and a parser that normalizes
    /// them changes what the model reads.
    #[test]
    fn the_body_keeps_its_interior_blank_lines() {
        let definition = parse_str("a", "+++\n+++\nFirst.\n\nSecond.\n").expect("valid");
        assert_eq!(definition.spec().system_prompt, "First.\n\nSecond.");
    }

    #[test]
    fn a_fence_inside_the_body_is_not_a_terminator() {
        let definition = parse_str(
            "a",
            "+++\n[budget]\nmax_model_requests = 3\n+++\nUse +++ carefully.\n",
        )
        .expect("valid");
        assert_eq!(definition.spec().system_prompt, "Use +++ carefully.");
        assert_eq!(definition.spec().budget.max_model_requests.get(), 3);
    }

    #[test]
    fn a_file_without_an_opening_fence_is_rejected() {
        assert!(matches!(
            parse_str("a", "You review code.\n"),
            Err(AgentCatalogError::MissingFrontmatter { .. })
        ));
    }

    #[test]
    fn an_unterminated_fence_is_rejected() {
        assert!(matches!(
            parse_str(
                "a",
                "+++\n[budget]\nmax_model_requests = 3\nYou review code.\n"
            ),
            Err(AgentCatalogError::UnterminatedFrontmatter { .. })
        ));
    }

    #[test]
    fn an_empty_body_is_rejected_because_the_body_is_the_system_prompt() {
        assert!(matches!(
            parse_str("a", "+++\n[budget]\nmax_model_requests = 3\n+++\n\n   \n"),
            Err(AgentCatalogError::EmptyBody { .. })
        ));
    }

    /// The whole point of `deny_unknown_fields`: a near-miss key must not be
    /// silently ignored.
    #[test]
    fn a_misspelled_key_is_an_error_rather_than_a_setting_that_does_nothing() {
        assert!(matches!(
            parse_str("a", "+++\nmax_tokens = 3\n+++\nPrompt.\n"),
            Err(AgentCatalogError::Frontmatter { .. })
        ));
    }

    /// `max_turns` was removed, not renamed. `deny_unknown_fields` is what
    /// makes an unmigrated agent file fail loudly here instead of silently
    /// running on the default budget.
    #[test]
    fn the_removed_max_turns_key_is_rejected() {
        let error = parse_str("a", "+++\nmax_turns = 40\n+++\nPrompt.\n")
            .expect_err("max_turns no longer exists");
        let AgentCatalogError::Frontmatter { source, .. } = &error else {
            panic!("expected a frontmatter parse error, got: {error}");
        };
        // The key lives in the parse error, not the wrapper: the wrapper names
        // the file so the chain reads "which file" then "which key", and a
        // caller printing only the top line would otherwise send the user
        // hunting through a file for an unnamed problem.
        assert!(
            source.to_string().contains("max_turns"),
            "the error must name the offending key: {source}"
        );
    }

    /// A zero limit would mean "this agent may not do anything". `NonZero`
    /// rejects it at parse time rather than at the first provider call.
    #[test]
    fn a_zero_budget_limit_is_rejected() {
        assert!(matches!(
            parse_str("a", "+++\n[budget]\nmax_model_requests = 0\n+++\nPrompt.\n"),
            Err(AgentCatalogError::Frontmatter { .. })
        ));
    }

    #[test]
    fn a_leading_byte_order_mark_does_not_hide_the_opening_fence() {
        let definition = parse_str("a", "\u{feff}+++\n+++\nPrompt.\n").expect("valid");
        assert_eq!(definition.spec().system_prompt, "Prompt.");
    }
}
