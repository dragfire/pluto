use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::{ModelCapability, ModelDescriptor, ReasoningEffort, ReasoningStyle};

/// `models.toml` — the machine-owned model cache.
///
/// Nested under a `[providers]` key rather than flattened to top-level
/// provider tables so a future top-level scalar cannot be mistaken for a
/// provider name, and so serialization never has to emit a bare value after a
/// table.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsFile {
    /// When the cache was last written, as seconds since the Unix epoch.
    ///
    /// Epoch seconds rather than a timestamp string: staleness is the only
    /// question ever asked of this field, and answering it should not pull in
    /// a date library or a hand-rolled RFC 3339 formatter that gets leap
    /// seconds subtly wrong. The CLI renders a human age at the point of
    /// display.
    pub fetched_at: Option<u64>,
    /// provider name -> upstream model id -> what the provider said about it.
    pub providers: BTreeMap<String, BTreeMap<String, CachedModel>>,
}

/// One model as the provider describes it.
///
/// Every field is what the API answered; nothing here is a user preference.
/// That separation is the whole point of the file — `config.toml` holds
/// choices, `models.toml` holds facts, and a sync may overwrite the second
/// without ever touching the first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CachedModel {
    pub display_name: Option<String>,
    pub max_context_size: Option<u32>,
    pub max_output_size: Option<u32>,
    pub capabilities: Vec<ModelCapability>,
    pub support_efforts: Vec<ReasoningEffort>,
    pub reasoning_style: ReasoningStyle,
    pub supports_tools: bool,
}

impl ModelsFile {
    /// How long ago this cache was written, if it records a time.
    ///
    /// `None` for an unwritten cache *and* for a `fetched_at` in the future —
    /// a clock that moved backwards should read as "unknown", not as a
    /// negative age that underflows into millennia of freshness.
    pub fn age(&self) -> Option<Duration> {
        let fetched = self.fetched_at?;
        SystemTime::now()
            .duration_since(UNIX_EPOCH + Duration::from_secs(fetched))
            .ok()
    }

    pub fn is_stale(&self, max_age: Duration) -> bool {
        self.age().is_none_or(|age| age > max_age)
    }

    /// The selectable id a cached entry is offered under.
    ///
    /// Prefixed with the provider so two providers serving the same upstream
    /// id remain distinct choices, and so the id says which endpoint it dials.
    pub fn selectable_id(provider: &str, model: &str) -> String {
        format!("{provider}/{model}")
    }

    /// Every cached model as a descriptor, keyed by selectable id.
    pub fn descriptors(&self) -> impl Iterator<Item = (String, ModelDescriptor)> + '_ {
        self.providers.iter().flat_map(|(provider, models)| {
            models.iter().map(move |(model, cached)| {
                let id = Self::selectable_id(provider, model);
                (
                    id.clone(),
                    ModelDescriptor {
                        id,
                        provider: provider.clone(),
                        wire_model: model.clone(),
                        display_name: cached.display_name.clone(),
                        capabilities: cached.capabilities.clone(),
                        support_efforts: cached.support_efforts.clone(),
                        max_context_size: cached.max_context_size,
                        max_output_size: cached.max_output_size,
                        reasoning_key: None,
                        reasoning_style: cached.reasoning_style,
                        supports_tools: cached.supports_tools,
                    },
                )
            })
        })
    }
}

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Read the cache, degrading to an empty one rather than failing.
///
/// A missing cache is the normal state before the first sync. A corrupt one is
/// a bug, but it is a bug in a *derived* file — refusing to launch over it
/// would strand the user behind a file they never wrote and cannot be expected
/// to repair. Both cases warn and continue on the hand-written catalog.
pub fn load(path: impl AsRef<Path>) -> ModelsFile {
    let path = path.as_ref();
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ModelsFile::default(),
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "could not read the model cache; continuing with the configured catalog"
            );
            return ModelsFile::default();
        }
    };
    match toml::from_str(&content) {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "model cache is unreadable; delete it and run `pluto models sync`"
            );
            ModelsFile::default()
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CacheWriteError {
    #[error("unable to serialize the model cache")]
    Serialize(#[from] toml::ser::Error),
    #[error("unable to write the model cache {path}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Write the cache through a temporary file in the same directory.
///
/// A sync that is interrupted mid-write must not leave a truncated cache
/// behind: `load` would warn and fall back, silently emptying the model picker
/// until the next successful sync.
pub fn store(path: impl AsRef<Path>, file: &ModelsFile) -> Result<(), CacheWriteError> {
    let path = path.as_ref();
    let body = toml::to_string_pretty(file)?;
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(directory).map_err(|source| CacheWriteError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    let temporary =
        tempfile::NamedTempFile::new_in(directory).map_err(|source| CacheWriteError::Write {
            path: path.to_path_buf(),
            source,
        })?;
    std::fs::write(temporary.path(), body).map_err(|source| CacheWriteError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    temporary
        .persist(path)
        .map_err(|error| CacheWriteError::Write {
            path: path.to_path_buf(),
            source: error.error,
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ModelsFile {
        let mut file = ModelsFile {
            fetched_at: Some(1_700_000_000),
            providers: BTreeMap::new(),
        };
        file.providers.insert(
            "openrouter".to_string(),
            BTreeMap::from([(
                "anthropic/claude-sonnet-4.5".to_string(),
                CachedModel {
                    display_name: Some("Anthropic: Claude Sonnet 4.5".to_string()),
                    max_context_size: Some(200_000),
                    max_output_size: Some(64_000),
                    capabilities: vec![ModelCapability::ToolUse, ModelCapability::Thinking],
                    support_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
                    reasoning_style: ReasoningStyle::Nested,
                    supports_tools: true,
                },
            )]),
        );
        file
    }

    #[test]
    fn round_trips_through_toml() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        store(&path, &sample()).expect("store");

        let loaded = load(&path);

        assert_eq!(loaded.fetched_at, Some(1_700_000_000));
        let cached = &loaded.providers["openrouter"]["anthropic/claude-sonnet-4.5"];
        assert_eq!(cached.reasoning_style, ReasoningStyle::Nested);
        assert_eq!(cached.max_context_size, Some(200_000));
    }

    #[test]
    fn missing_cache_reads_as_empty() {
        let directory = tempfile::tempdir().expect("temp dir");

        let loaded = load(directory.path().join("absent.toml"));

        assert!(loaded.providers.is_empty());
        assert_eq!(loaded.fetched_at, None);
    }

    /// A derived file that got corrupted must not take the session down with
    /// it — the hand-written catalog is still perfectly usable.
    #[test]
    fn corrupt_cache_is_not_fatal() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        std::fs::write(&path, "this is not toml [[[").expect("write");

        let loaded = load(&path);

        assert!(loaded.providers.is_empty());
    }

    #[test]
    fn descriptors_are_prefixed_with_their_provider() {
        let ids = sample().descriptors().map(|(id, _)| id).collect::<Vec<_>>();

        assert_eq!(ids, vec!["openrouter/anthropic/claude-sonnet-4.5"]);
    }

    #[test]
    fn staleness_uses_the_recorded_time() {
        let fresh = ModelsFile {
            fetched_at: Some(now_unix()),
            ..ModelsFile::default()
        };
        assert!(!fresh.is_stale(Duration::from_secs(60)));

        let old = ModelsFile {
            fetched_at: Some(now_unix() - 3_600),
            ..ModelsFile::default()
        };
        assert!(old.is_stale(Duration::from_secs(60)));
    }

    /// A clock that jumped backwards leaves a `fetched_at` in the future.
    /// Reading that as an enormous freshness would pin the cache forever.
    #[test]
    fn a_future_timestamp_reads_as_stale() {
        let file = ModelsFile {
            fetched_at: Some(now_unix() + 86_400),
            ..ModelsFile::default()
        };

        assert_eq!(file.age(), None);
        assert!(file.is_stale(Duration::from_secs(60)));
    }
}
