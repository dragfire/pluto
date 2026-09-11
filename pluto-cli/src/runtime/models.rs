//! Shared model-catalog commands and the CLI's refresh-service construction.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use pluto_engine::config::{EngineConfig, ModelDescriptor};
use pluto_engine::credentials::{self, Credentials};
use pluto_engine::models::{
    CacheWriteStatus, HOSTED_STALE_AFTER, MetadataStatus, ProviderFailureKind,
    ProviderRefreshStatus, RefreshReason, RefreshScope, RefreshService,
};

use crate::config::ensure_config_file;
use crate::paths::StateLayout;

/// Kept as the public hosted freshness name for callers and tests that used
/// the old runtime constant. LM Studio uses the engine's 60-second window.
pub const STALE_AFTER: Duration = HOSTED_STALE_AFTER;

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
    let layout = StateLayout::from_home()?;
    let config = load_config(&layout)?;
    let path = layout.models();
    let credentials = credentials::load(layout.credentials());
    let service = RefreshService::from_config(
        path.clone(),
        &config,
        &credentials,
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .context("building the model discovery client")?,
    );
    let scope = requested.as_deref().map_or(RefreshScope::All, |provider| {
        RefreshScope::Provider(provider.into())
    });
    let report = service.refresh(scope, RefreshReason::Command).await;
    for outcome in &report.outcomes {
        report_outcome(outcome);
    }
    if let MetadataStatus::Degraded(reason) = &report.metadata {
        println!("warning: metadata enrichment degraded: {reason}");
    }
    if report.outcomes.is_empty() {
        println!("no providers configured to sync; add a [providers.*] section to your config");
        return Ok(());
    }
    if let CacheWriteStatus::SessionOnly(reason) = &report.cache_write {
        bail!(
            "model refresh completed but could not save {}: {reason}",
            path.display()
        );
    }
    if report.failed() {
        bail!("one or more requested providers failed to refresh");
    }
    println!("wrote {}", path.display());
    Ok(())
}

fn report_outcome(outcome: &pluto_engine::models::ProviderOutcome) {
    match &outcome.status {
        ProviderRefreshStatus::Updated(summary) => println!(
            "{}: Updated just now · {} added, {} changed, {} removed{}",
            outcome.provider,
            summary.added.len(),
            summary.updated.len(),
            summary.removed.len(),
            if summary.rejected == 0 {
                String::new()
            } else {
                format!(", {} rejected", summary.rejected)
            }
        ),
        ProviderRefreshStatus::SkippedFresh => {
            println!("{}: already fresh", outcome.provider)
        }
        ProviderRefreshStatus::SkippedDisabled => {
            println!("{}: automatic refresh disabled", outcome.provider)
        }
        ProviderRefreshStatus::RetryCoolingDown => {
            println!("{}: automatic retry cooling down", outcome.provider)
        }
        ProviderRefreshStatus::Failed {
            kind,
            reason,
            cached_models,
        } => println!(
            "{}: {}: {reason}{}",
            outcome.provider,
            match kind {
                ProviderFailureKind::Unsupported => "discovery unsupported",
                ProviderFailureKind::Configuration => "configuration failed",
                ProviderFailureKind::Provider => "refresh failed",
                ProviderFailureKind::Superseded => "refresh superseded",
            },
            if *cached_models == 0 {
                "; no cached models remain".to_string()
            } else {
                format!("; {cached_models} cached models remain available")
            }
        ),
        ProviderRefreshStatus::Superseded { cached_models } => println!(
            "{}: refresh superseded by a newer request; {cached_models} cached models remain",
            outcome.provider
        ),
    }
    for issue in &outcome.issues {
        println!("  warning: {issue}");
    }
}

fn list_command(args: &[String]) -> Result<()> {
    let requested = provider_arg(args)?;
    let layout = StateLayout::from_home()?;
    let config = load_config(&layout)?;
    let cache = pluto_engine::models::load(layout.models());
    let descriptors = config.model_descriptors_with(&cache);

    if let Some(age) = cache.age() {
        println!("catalog written {} ago", humanize(age));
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
    format!(
        "{pinned} {id:<52} {context:>7}  {reasoning}  {}",
        descriptor.tool_support_label()
    )
}

fn humanize(age: Duration) -> String {
    let seconds = age.as_secs();
    match seconds {
        0..=3_599 => format!("{} minutes", seconds / 60),
        3_600..=86_399 => format!("{} hours", seconds / 3_600),
        _ => format!("{} days", seconds / 86_400),
    }
}

fn load_config(layout: &StateLayout) -> Result<EngineConfig> {
    let path = layout.config();
    ensure_config_file(&path)?;
    EngineConfig::load(&path).with_context(|| format!("loading {}", path.display()))
}

/// Construct one service with the same stored-credential resolution used by
/// runtime provider construction. Kept public for bootstrap and tests.
pub fn refresh_service(
    config: &EngineConfig,
    cache_path: impl AsRef<Path>,
    credentials: &Credentials,
) -> Result<RefreshService> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .context("building the model discovery client")?;
    Ok(RefreshService::from_config(
        cache_path.as_ref().to_path_buf(),
        config,
        credentials,
        client,
    ))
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
