//! Adding a `[providers.*]` section to `config.toml` without rewriting it.
//!
//! The preference writer (`CliConfig::persist_ui_with_statusline_ordered`)
//! round-trips the whole document through `toml::Value`, which drops every
//! comment and reorders every key. That is tolerable for values it owns and
//! rewrites constantly; it is not tolerable here, where the user's own
//! provider configuration lives beside notes they wrote.
//!
//! So this appends text. A new section goes at the end of the file, byte for
//! byte after what was already there, and nothing above it is touched.
//! Appending is not elegant, but it is the only edit that provably cannot
//! damage a hand-authored file — and this module exists precisely because
//! damaging one is the failure being designed out.

use std::path::Path;

use anyhow::{Context, Result, bail};

/// The `[providers.<name>]` section to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSection {
    pub name: String,
    pub base_url: Option<String>,
    /// Written only for a custom provider. The built-in kinds already know
    /// their own default, and restating it in config is a value that goes
    /// stale the moment the default moves.
    pub api_key_env: Option<String>,
}

/// Render the section. Public for the tests and for showing the user exactly
/// what is about to be written before it is written.
pub fn render(section: &ProviderSection) -> String {
    let mut body = String::new();
    // Two leading newlines: the file may or may not end in one, and a section
    // header that lands on the tail of an existing line is a parse error.
    // Normalized by `append` against the actual file contents.
    body.push_str(&format!("[providers.{}]\n", section.name));
    // `model = ""` rather than omitted: a bare provider with a non-empty model
    // registers itself as a selectable entry under its own name, which would
    // put a duplicate beside the synced catalog. Empty means "the catalog
    // supplies the models", which is what a synced provider wants.
    body.push_str("model = \"\"\n");
    if let Some(base_url) = &section.base_url {
        body.push_str(&format!("base_url = {}\n", toml_string(base_url)));
    }
    if let Some(api_key_env) = &section.api_key_env {
        body.push_str(&format!("api_key_env = {}\n", toml_string(api_key_env)));
    }
    // No `api_key`. The key lives in `credentials.toml`; writing it here is
    // the exact leak this whole flow exists to avoid.
    body
}

/// Serialize user-provided values as TOML basic strings. Interpolating them
/// between quotes would let a quote or newline in `--base-url`/`--api-key-env`
/// corrupt the whole config document.
fn toml_string(value: &str) -> String {
    toml::Value::String(value.to_string()).to_string()
}

/// Provider names are TOML bare keys and become part of a model id, so they
/// are restricted rather than quoted. A name needing quotes would work in the
/// file and then read badly everywhere it is shown.
pub fn validate_name(name: &str) -> Result<()> {
    let valid = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        });
    if valid {
        Ok(())
    } else {
        bail!(
            "{name:?} is not a usable provider name; use letters, digits, `-` and `_`, \
             starting with a letter"
        )
    }
}

/// Append the section to `path`, refusing if the provider is already there.
///
/// Refusing rather than replacing: an existing section may carry settings this
/// flow knows nothing about, and silently superseding it with a second section
/// of the same name is also a TOML duplicate-key error the user would meet
/// later, at load, with no idea what caused it.
pub fn append(path: impl AsRef<Path>, section: &ProviderSection) -> Result<()> {
    let path = path.as_ref();
    validate_name(&section.name)?;
    // Under the same lock as every other `config.toml` writer, and re-reading
    // inside it: this appends to the file the preference writers also rewrite,
    // and a duplicate-section check made against a copy read before the lock
    // is a check against a file that may already have gained the section.
    let _guard =
        pluto_engine::persist::lock(path).with_context(|| format!("locking {}", path.display()))?;
    let existing = match std::fs::read_to_string(path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!("reading {}", path.display())));
        }
    };
    if configures(&existing, &section.name) {
        bail!(
            "`{}` is already configured; edit ~/.pluto/config.toml to change it",
            section.name
        );
    }

    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    if !next.is_empty() {
        next.push('\n');
    }
    next.push_str(&render(section));

    pluto_engine::persist::write_atomic(path, next.as_bytes(), None)
        .with_context(|| format!("updating {}", path.display()))
}

/// Whether the document already has a `[providers.<name>]` table.
///
/// Parsed rather than grepped: `# [providers.foo]` in a comment is not a
/// configured provider, and a text search would refuse to add one over it.
fn configures(document: &str, name: &str) -> bool {
    toml::from_str::<toml::Table>(document)
        .ok()
        .and_then(|table| {
            table
                .get("providers")?
                .as_table()
                .map(|providers| providers.contains_key(name))
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("config.toml");
        std::fs::write(&path, body).expect("write config");
        (directory, path)
    }

    const HAND_AUTHORED: &str = r#"# my notes about this install
default_model = "openrouter/anthropic/claude-sonnet-4.5"

[agent]
# the agent I actually use
active_provider = "openrouter"

[providers.openrouter]
model = ""
"#;

    /// The property the whole module exists for: everything already in the
    /// file is byte-identical afterwards, comments and ordering included.
    #[test]
    fn appending_leaves_every_existing_byte_alone() {
        let (_directory, path) = config_with(HAND_AUTHORED);

        append(
            &path,
            &ProviderSection {
                name: "opencode".into(),
                base_url: None,
                api_key_env: None,
            },
        )
        .expect("append");

        let updated = std::fs::read_to_string(&path).expect("read back");
        assert!(
            updated.starts_with(HAND_AUTHORED),
            "existing content was rewritten:\n{updated}"
        );
        assert!(updated.contains("# my notes about this install"));
        assert!(updated.contains("# the agent I actually use"));
    }

    #[test]
    fn the_appended_section_parses_and_is_reachable() {
        let (_directory, path) = config_with(HAND_AUTHORED);

        append(
            &path,
            &ProviderSection {
                name: "opencode".into(),
                base_url: None,
                api_key_env: None,
            },
        )
        .expect("append");

        let document = std::fs::read_to_string(&path).expect("read back");
        let parsed: toml::Table = toml::from_str(&document).expect("still valid TOML");
        assert!(
            parsed["providers"]
                .as_table()
                .expect("providers table")
                .contains_key("opencode")
        );
    }

    /// A file not ending in a newline would otherwise get a section header
    /// glued to the tail of its last line.
    #[test]
    fn a_file_without_a_trailing_newline_still_parses() {
        let (_directory, path) = config_with("default_model = \"a/b\"");

        append(
            &path,
            &ProviderSection {
                name: "openrouter".into(),
                base_url: None,
                api_key_env: None,
            },
        )
        .expect("append");

        let document = std::fs::read_to_string(&path).expect("read back");
        toml::from_str::<toml::Table>(&document).expect("still valid TOML");
    }

    #[test]
    fn an_absent_config_is_created_rather_than_failing() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("config.toml");

        append(
            &path,
            &ProviderSection {
                name: "openrouter".into(),
                base_url: None,
                api_key_env: None,
            },
        )
        .expect("append");

        let document = std::fs::read_to_string(&path).expect("read back");
        assert!(document.starts_with("[providers.openrouter]"), "{document}");
    }

    /// Two sections of the same name is a TOML duplicate-key error the user
    /// would only meet at the next launch, with nothing pointing at the cause.
    #[test]
    fn an_existing_provider_is_refused_rather_than_duplicated() {
        let (_directory, path) = config_with(HAND_AUTHORED);

        let error = append(
            &path,
            &ProviderSection {
                name: "openrouter".into(),
                base_url: None,
                api_key_env: None,
            },
        )
        .expect_err("openrouter is already configured");

        assert!(error.to_string().contains("already configured"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            HAND_AUTHORED,
            "a refused append still modified the file"
        );
    }

    /// A commented-out section is not a configured provider.
    #[test]
    fn a_commented_section_does_not_block_the_append() {
        let (_directory, path) = config_with("# [providers.openrouter]\n# model = \"\"\n");

        append(
            &path,
            &ProviderSection {
                name: "openrouter".into(),
                base_url: None,
                api_key_env: None,
            },
        )
        .expect("append over a comment");
    }

    #[test]
    fn a_custom_provider_carries_its_endpoint_and_credential_variable() {
        let rendered = render(&ProviderSection {
            name: "dragfire".into(),
            base_url: Some("https://example.test/v1".into()),
            api_key_env: Some("DRAGFIRE_API_KEY".into()),
        });

        assert!(rendered.contains("base_url = \"https://example.test/v1\""));
        assert!(rendered.contains("api_key_env = \"DRAGFIRE_API_KEY\""));
    }

    #[test]
    fn user_values_are_escaped_without_breaking_config_toml() {
        let rendered = render(&ProviderSection {
            name: "proxy".into(),
            base_url: Some("https://example.test/\"quoted\"\n/v1".into()),
            api_key_env: Some("KEY\"NAME".into()),
        });

        let parsed: toml::Table = toml::from_str(&rendered).expect("escaped TOML");
        let provider = parsed["providers"]["proxy"]
            .as_table()
            .expect("provider table");
        assert_eq!(
            provider["base_url"].as_str(),
            Some("https://example.test/\"quoted\"\n/v1")
        );
        assert_eq!(provider["api_key_env"].as_str(), Some("KEY\"NAME"));
    }

    /// The key belongs in `credentials.toml`. A section that carries one puts
    /// a live secret back into the file this flow exists to keep clean.
    #[test]
    fn a_rendered_section_never_carries_a_key() {
        let rendered = render(&ProviderSection {
            name: "openrouter".into(),
            base_url: None,
            api_key_env: None,
        });

        assert!(!rendered.contains("api_key ="), "{rendered}");
    }

    /// An empty `model` keeps the provider from registering a selectable entry
    /// under its own bare name beside the synced catalog.
    #[test]
    fn the_section_leaves_the_bare_model_empty() {
        let rendered = render(&ProviderSection {
            name: "openrouter".into(),
            base_url: None,
            api_key_env: None,
        });

        assert!(rendered.contains("model = \"\""), "{rendered}");
    }

    #[test]
    fn names_that_would_need_quoting_are_refused() {
        assert!(validate_name("openrouter").is_ok());
        assert!(validate_name("my-proxy_2").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("2fast").is_err());
        assert!(validate_name("has space").is_err());
        assert!(validate_name("has.dot").is_err());
        assert!(validate_name("has\"quote").is_err());
    }
}
