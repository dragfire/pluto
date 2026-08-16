//! `pluto models` — inspect and refresh the synced model catalog.
//!
//! The catalog used to be hand-maintained in `config.toml`, which meant every
//! context size, output limit and capability flag was a value someone typed
//! once and never checked again. These subcommands are how it stops being
//! hand-maintained: `sync` asks the provider, `list` shows the merged result
//! and says which entries a config override is holding.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use pluto_engine::config::{EngineConfig, ModelDescriptor};
use pluto_engine::credentials::SecretString;
use pluto_engine::models::{ModelSource, ModelsFile, SyncSummary, apply_sync, source_for};

use crate::config::ensure_config_file;
use crate::paths::{config_path, models_path};

/// How old a cache may be before the TUI refreshes it in the background.
///
/// A week, not a day: provider catalogs move slowly, and the cost of being
/// stale is a missing new model, while the cost of refreshing eagerly is a
/// network request on someone's every launch.
pub const STALE_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub async fn run(args: &[String]) -> i32 {
    let result = match args.first().map(String::as_str) {
        Some("sync") => sync_command(&args[1..]).await,
        Some("list") => list_command(&args[1..]),
        Some(other) => Err(anyhow::anyhow!(
            "unknown models subcommand {other:?}; expected `sync` or `list`"
        )),
        None => Err(anyhow::anyhow!(
            "usage: pluto models <sync|list> [--provider <name>]"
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

fn provider_arg(args: &[String]) -> Result<Option<String>> {
    match args {
        [] => Ok(None),
        [flag, value] if flag == "--provider" => Ok(Some(value.clone())),
        _ => bail!("expected at most `--provider <name>`"),
    }
}

async fn sync_command(args: &[String]) -> Result<()> {
    let requested = provider_arg(args)?;
    let config = load_config()?;
    let path = models_path()?;
    let mut cache = pluto_engine::models::load(&path);

    let sources = sources(&config, requested.as_deref())?;
    let mut synced = 0usize;
    for source in &sources {
        let fetched = source
            .fetch()
            .await
            .with_context(|| format!("syncing {}", source.provider()))?;
        let summary = apply_sync(&mut cache, source.provider(), fetched);
        report(source.provider(), &summary);
        synced += 1;
    }
    if synced == 0 {
        // Not an error: an install with no configured provider has nothing to
        // sync, and saying so beats writing an empty file in silence.
        println!("no providers configured to sync; add a [providers.*] section to your config");
        return Ok(());
    }

    pluto_engine::models::store(&path, &cache)
        .with_context(|| format!("writing {}", path.display()))?;
    println!("wrote {}", path.display());
    Ok(())
}

fn report(provider: &str, summary: &SyncSummary) {
    println!(
        "{provider}: {} models ({} added, {} updated, {} removed)",
        summary.total(),
        summary.added,
        summary.updated,
        summary.removed
    );
}

fn list_command(args: &[String]) -> Result<()> {
    let requested = provider_arg(args)?;
    let config = load_config()?;
    let cache = pluto_engine::models::load(models_path()?);
    let descriptors = config.model_descriptors_with(&cache);

    if let Some(age) = cache.age() {
        println!("catalog synced {} ago", humanize(age));
    } else {
        println!("catalog has never been synced; run `pluto models sync`");
    }

    let mut shown = 0usize;
    for (id, descriptor) in &descriptors {
        if requested
            .as_deref()
            .is_some_and(|provider| descriptor.provider != provider)
        {
            continue;
        }
        println!("{}", describe(id, descriptor, &config.models));
        shown += 1;
    }
    if shown == 0 {
        println!("(no models)");
    }
    Ok(())
}

/// One catalog line. The `*` marks an id a `[models.*]` entry overrides, so a
/// value that looks wrong can be traced to the config that pinned it rather
/// than blamed on the sync.
fn describe(
    id: &str,
    descriptor: &ModelDescriptor,
    overrides: &BTreeMap<String, impl Sized>,
) -> String {
    let pinned = if overrides.contains_key(id) { "*" } else { " " };
    let context = descriptor
        .max_context_size
        .map_or_else(|| "?".to_string(), |size| format!("{}k", size / 1000));
    let reasoning = if descriptor.supports_reasoning() {
        "thinking"
    } else {
        "--------"
    };
    format!("{pinned} {id:<52} {context:>7}  {reasoning}")
}

fn humanize(age: Duration) -> String {
    let seconds = age.as_secs();
    match seconds {
        0..=3_599 => format!("{} minutes", seconds / 60),
        3_600..=86_399 => format!("{} hours", seconds / 3_600),
        _ => format!("{} days", seconds / 86_400),
    }
}

fn load_config() -> Result<EngineConfig> {
    let path = config_path()?;
    ensure_config_file(&path)?;
    EngineConfig::load(&path).with_context(|| format!("loading {}", path.display()))
}

/// Every configured provider with a supported remote catalog.
///
/// Only endpoints the config actually declares: the cache is keyed by provider
/// and a model is only selectable once its endpoint exists, so syncing one the
/// user has not configured would write entries nothing can dial.
fn sources(config: &EngineConfig, requested: Option<&str>) -> Result<Vec<Box<dyn ModelSource>>> {
    let client = reqwest::Client::new();
    let mut sources: Vec<Box<dyn ModelSource>> = Vec::new();

    // OpenRouter and OpenCode expose model catalogs. LM Studio remains
    // hand-configured because its local model list does not carry the
    // capability metadata an agent needs.
    for (name, endpoint) in config.providers.iter() {
        if requested.is_some_and(|requested| requested != name)
            || (requested.is_none() && !matches!(name, "openrouter" | "opencode"))
        {
            continue;
        }
        let base_url = endpoint.base_url.clone().or_else(|| match name {
            "openrouter" => Some("https://openrouter.ai/api/v1".to_string()),
            "opencode" => Some("https://opencode.ai/zen/v1".to_string()),
            _ => None,
        });
        let Some(base_url) = base_url else {
            continue;
        };
        let api_key = endpoint.api_key.clone().or_else(|| {
            let environment = match name {
                "openrouter" => Some("OPENROUTER_API_KEY"),
                "opencode" => Some("OPENCODE_API_KEY"),
                _ => endpoint.api_key_env.as_deref(),
            }?;
            std::env::var(environment).ok().map(SecretString::from)
        });
        sources.push(source_for(client.clone(), name, base_url, api_key));
    }

    if let Some(name) = requested
        && sources.is_empty()
    {
        bail!(
            "cannot sync {name:?}: no model source is implemented for it, or it is not configured"
        );
    }
    Ok(sources)
}

/// Refresh a stale cache without blocking anything.
///
/// Returns the models file when it actually changed, so the caller can swap
/// the catalog in. Every failure is a warning: a model list that is a week old
/// is not a reason to interrupt a session, and the user has `pluto models
/// sync` for the case where they want the error.
pub async fn refresh_if_stale(config: &EngineConfig) -> Option<ModelsFile> {
    let path = models_path().ok()?;
    let mut cache = pluto_engine::models::load(&path);
    if !cache.is_stale(STALE_AFTER) {
        return None;
    }
    let sources = sources(config, None).ok()?;
    let mut changed = false;
    for source in &sources {
        match source.fetch().await {
            Ok(fetched) => {
                apply_sync(&mut cache, source.provider(), fetched);
                changed = true;
            }
            Err(error) => {
                tracing::warn!(provider = source.provider(), %error, "model catalog refresh failed")
            }
        }
    }
    if !changed {
        return None;
    }
    if let Err(error) = pluto_engine::models::store(&path, &cache) {
        tracing::warn!(path = %path.display(), %error, "could not write the refreshed model cache");
        return None;
    }
    Some(cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_provider_flag_is_the_only_argument_accepted() {
        assert_eq!(provider_arg(&[]).unwrap(), None);
        assert_eq!(
            provider_arg(&["--provider".into(), "openrouter".into()]).unwrap(),
            Some("openrouter".to_string())
        );
        assert!(provider_arg(&["openrouter".into()]).is_err());
        assert!(provider_arg(&["--provider".into()]).is_err());
    }

    /// The pin marker is the whole point of `list`: it says whether a value
    /// came from the provider or from the user's own override.
    #[test]
    fn overridden_entries_are_marked() {
        let overrides = BTreeMap::from([("openrouter/pinned".to_string(), ())]);
        let descriptor = ModelDescriptor {
            max_context_size: Some(200_000),
            ..Default::default()
        };

        let pinned = describe("openrouter/pinned", &descriptor, &overrides);
        let plain = describe("openrouter/plain", &descriptor, &overrides);

        assert!(pinned.starts_with('*'), "{pinned}");
        assert!(plain.starts_with(' '), "{plain}");
        assert!(pinned.contains("200k"), "{pinned}");
    }

    #[test]
    fn an_unknown_context_size_is_not_rendered_as_zero() {
        let line = describe(
            "openrouter/unknown",
            &ModelDescriptor::default(),
            &BTreeMap::<String, ()>::new(),
        );

        assert!(line.contains('?'), "{line}");
    }

    #[test]
    fn ages_are_rendered_in_the_largest_useful_unit() {
        assert_eq!(humanize(Duration::from_secs(600)), "10 minutes");
        assert_eq!(humanize(Duration::from_secs(7_200)), "2 hours");
        assert_eq!(humanize(Duration::from_secs(3 * 86_400)), "3 days");
    }
}
