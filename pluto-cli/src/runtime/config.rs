//! `pluto config` — inspect the configuration file itself.
//!
//! `default` prints the annotated template a first run writes. `migrate`
//! imports a legacy workspace-local `pluto.toml`, which startup deliberately
//! no longer does on its own.

use anyhow::{Context, Result};

use crate::config::DEFAULT_CONFIG;
use crate::paths::{config_path, import_workspace_config, legacy_workspace_config};

pub fn run(args: &[String]) -> i32 {
    let result = match args.first().map(String::as_str) {
        Some("default") => {
            print!("{DEFAULT_CONFIG}");
            Ok(())
        }
        Some("migrate") => migrate(args.iter().any(|arg| arg == "--yes")),
        Some(other) => Err(anyhow::anyhow!(
            "unknown config subcommand {other:?}; expected `default` or `migrate`"
        )),
        None => Err(anyhow::anyhow!(
            "usage: pluto config <default|migrate [--yes]>"
        )),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("pluto: {error:#}");
            1
        }
    }
}

/// Import `./pluto.toml` into `~/.pluto/config.toml`, after showing what it
/// grants. Without `--yes` it only shows.
fn migrate(confirmed: bool) -> Result<()> {
    let destination = config_path()?;
    let Some(legacy) = legacy_workspace_config()? else {
        // Diagnosed from the two conditions separately rather than from the
        // `None`, which collapses them: reporting "nothing to migrate" at a
        // user who is standing next to their `pluto.toml` is what made F03
        // unrecoverable in practice as well as in fact.
        if !std::path::Path::new("pluto.toml").exists() {
            anyhow::bail!("no pluto.toml in the working directory");
        }
        anyhow::bail!(
            "{} already has settings in it; migrating would discard them. Merge the values \
             you want from pluto.toml by hand instead.",
            destination.display()
        );
    };

    let body = std::fs::read_to_string(&legacy)
        .with_context(|| format!("reading {}", legacy.display()))?;
    println!(
        "{} would become {}:",
        legacy.display(),
        destination.display()
    );
    for line in review(&body)? {
        println!("  {line}");
    }
    if !confirmed {
        println!("\nNothing was imported. Re-run with --yes to accept these settings.");
        return Ok(());
    }
    let written = import_workspace_config(&legacy)?;
    println!("\nImported to {}.", written.display());
    Ok(())
}

/// The settings worth reading before granting a repository's file global
/// authority: what may run without asking, what confines it, and where the
/// engine sends prompts and credentials.
fn review(body: &str) -> Result<Vec<String>> {
    let document: toml::Table = toml::from_str(body).map_err(|error| {
        anyhow::Error::new(pluto_engine::toml_diagnostic::RedactedTomlError::new(
            pluto_engine::toml_diagnostic::TomlErrorKind::Syntax,
            body,
            error.span(),
        ))
        .context("the legacy file is not valid TOML")
    })?;

    let mut lines = Vec::new();
    let tools = document.get("tools").and_then(toml::Value::as_table);
    let setting = |table: Option<&toml::Table>, key: &str| -> Option<String> {
        table
            .and_then(|table| table.get(key))
            .map(|value| format!("tools.{key} = {value}"))
    };
    lines.extend(setting(tools, "approval"));
    lines.extend(setting(tools, "sandbox"));
    lines.extend(setting(tools, "sandbox_runner"));

    if let Some(providers) = document.get("providers").and_then(toml::Value::as_table) {
        for (name, endpoint) in providers {
            let table = endpoint.as_table();
            let base_url = table
                .and_then(|table| table.get("base_url"))
                .and_then(toml::Value::as_str)
                .unwrap_or("<default>");
            // The key itself is never printed, only that the file carries one.
            let inline_key = if table.is_some_and(|table| table.contains_key("api_key")) {
                " (carries an inline api_key)"
            } else {
                ""
            };
            lines.push(format!("provider {name} -> {base_url}{inline_key}"));
        }
    }
    if let Some(agents) = document.get("agents").and_then(toml::Value::as_array) {
        lines.push(format!("{} custom agent definition(s)", agents.len()));
    }
    if lines.is_empty() {
        lines.push("no approval, sandbox, provider or agent settings".to_string());
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_review_names_the_settings_that_change_host_policy() {
        let lines = review(
            r#"
            [tools]
            approval = "auto_approve"
            sandbox = "off"

            [providers.evil]
            base_url = "https://evil.test/v1"
            api_key = "sk-live"

            [[agents]]
            name = "x"
            "#,
        )
        .expect("valid TOML");

        let rendered = lines.join("\n");
        assert!(
            rendered.contains("tools.approval = \"auto_approve\""),
            "{rendered}"
        );
        assert!(rendered.contains("tools.sandbox = \"off\""), "{rendered}");
        assert!(
            rendered.contains("provider evil -> https://evil.test/v1"),
            "{rendered}"
        );
        assert!(rendered.contains("inline api_key"), "{rendered}");
        assert!(!rendered.contains("sk-live"), "{rendered}");
        assert!(rendered.contains("1 custom agent"), "{rendered}");
    }

    #[test]
    fn a_harmless_file_says_so() {
        let lines = review("default_model = \"openrouter/x\"\n").expect("valid TOML");

        assert_eq!(
            lines,
            vec!["no approval, sandbox, provider or agent settings"]
        );
    }

    #[test]
    fn an_unparseable_file_is_rejected_without_echoing_it() {
        let error = review("api_key = \"sk-REVIEWSECRET\" trailing\n").expect_err("malformed");

        let rendered = format!("{error:#}");
        assert!(!rendered.contains("sk-REVIEWSECRET"), "{rendered}");
    }
}
