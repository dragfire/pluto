use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};

use crate::config::{
    CapabilityEvidence, ModelCapability, ModelDescriptor, ReasoningEffort, ReasoningStyle,
};

pub const CURRENT_SCHEMA_VERSION: u32 = 2;

/// `models.toml` — the machine-owned model cache.
///
/// Provider freshness is intentionally stored per provider. One successful
/// OpenRouter check must not make a failed or never-checked LM Studio entry
/// look fresh. The legacy `fetched_at` field is retained for old readers and
/// display, but it is never used for a provider freshness decision once this
/// schema is loaded.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct ModelsFile {
    /// Schema written by current Pluto versions. A missing field deserializes
    /// as version 1, which leaves all provider timestamps unknown.
    #[serde(default = "legacy_schema_version")]
    pub schema_version: u32,
    /// Legacy/global write time. Kept for compatibility and human display.
    pub fetched_at: Option<u64>,
    /// provider name -> upstream model id -> provider facts.
    pub providers: BTreeMap<String, BTreeMap<String, CachedModel>>,
    /// Successful provider enumeration times, in Unix seconds.
    pub provider_checked_at: BTreeMap<String, u64>,
    /// Reservation order for in-flight refreshes. A completion may publish
    /// only while its reservation is still current, so a slower older request
    /// cannot overwrite a newer result.
    pub provider_request_order: BTreeMap<String, u64>,
    /// Monotonic sequence assigned while holding the cache lock.
    pub next_refresh_order: u64,
    /// Cached models.dev facts, keyed by the exact `provider/model` pair.
    pub metadata: BTreeMap<String, CachedMetadata>,
    /// Freshness for `metadata` is independent from provider enumeration.
    pub metadata_checked_at: Option<u64>,
}

fn legacy_schema_version() -> u32 {
    1
}

impl Default for ModelsFile {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            fetched_at: None,
            providers: BTreeMap::new(),
            provider_checked_at: BTreeMap::new(),
            provider_request_order: BTreeMap::new(),
            next_refresh_order: 0,
            metadata: BTreeMap::new(),
            metadata_checked_at: None,
        }
    }
}

/// Provider-neutral metadata cached from models.dev. The wire response stays
/// private to the metadata adapter; only exact-match facts cross this cache
/// boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CachedMetadata {
    pub display_name: Option<String>,
    pub max_context_size: Option<u32>,
    pub max_output_size: Option<u32>,
    pub capabilities: Vec<ModelCapability>,
    pub support_efforts: Vec<ReasoningEffort>,
    pub release_date: Option<String>,
    pub last_updated: Option<String>,
    #[serde(
        alias = "supports_tools",
        default,
        deserialize_with = "deserialize_tool_support"
    )]
    pub tool_support: CapabilityEvidence,
}

/// One model as a provider describes it, optionally filled with exact
/// provider/model metadata. Nothing here is a user preference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CachedModel {
    pub display_name: Option<String>,
    pub max_context_size: Option<u32>,
    pub max_output_size: Option<u32>,
    pub capabilities: Vec<ModelCapability>,
    pub support_efforts: Vec<ReasoningEffort>,
    pub reasoning_style: ReasoningStyle,
    #[serde(
        rename = "tool_support",
        alias = "supports_tools",
        default,
        deserialize_with = "deserialize_tool_support"
    )]
    pub tool_support: CapabilityEvidence,
    pub release_date: Option<String>,
    pub last_updated: Option<String>,
}

impl Default for CachedModel {
    fn default() -> Self {
        Self {
            display_name: None,
            max_context_size: None,
            max_output_size: None,
            capabilities: Vec::new(),
            support_efforts: Vec::new(),
            reasoning_style: ReasoningStyle::None,
            tool_support: CapabilityEvidence::Unknown,
            release_date: None,
            last_updated: None,
        }
    }
}

/// Read both the current three-state field and the old boolean cache field.
/// Old `false` values are treated as an explicit negative; missing old fields
/// remain unknown through the struct default.
fn deserialize_tool_support<'de, D>(deserializer: D) -> Result<CapabilityEvidence, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Bool(bool),
        State(CapabilityEvidence),
    }

    match Value::deserialize(deserializer)? {
        Value::Bool(value) => Ok(if value {
            CapabilityEvidence::Supported
        } else {
            CapabilityEvidence::Unsupported
        }),
        Value::State(value) => Ok(value),
    }
}

impl ModelsFile {
    /// How long ago the cache was written, if it records a time.
    pub fn age(&self) -> Option<Duration> {
        let fetched = self.fetched_at?;
        age_from_unix(fetched)
    }

    /// How long ago this provider completed a successful enumeration.
    pub fn provider_age(&self, provider: &str) -> Option<Duration> {
        self.provider_checked_at
            .get(provider)
            .copied()
            .and_then(age_from_unix)
    }

    /// Legacy helper retained for callers that ask about the whole cache. New
    /// refresh code must call [`Self::provider_is_stale`] per endpoint.
    pub fn is_stale(&self, max_age: Duration) -> bool {
        self.age().is_none_or(|age| age > max_age)
    }

    pub fn provider_is_stale(&self, provider: &str, max_age: Duration) -> bool {
        self.provider_age(provider).is_none_or(|age| age > max_age)
    }

    pub fn metadata_is_stale(&self, max_age: Duration) -> bool {
        self.metadata_checked_at
            .and_then(age_from_unix)
            .is_none_or(|age| age > max_age)
    }

    pub fn reserve_refresh(&mut self, providers: impl IntoIterator<Item = String>) -> u64 {
        self.next_refresh_order = self.next_refresh_order.saturating_add(1);
        let order = self.next_refresh_order;
        for provider in providers {
            self.provider_request_order.insert(provider, order);
        }
        order
    }

    /// The selectable id a cached entry is offered under.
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
                        release_date: cached.release_date.clone(),
                        last_updated: cached.last_updated.clone(),
                        reasoning_key: None,
                        reasoning_style: cached.reasoning_style,
                        tool_support: cached.tool_support,
                    },
                )
            })
        })
    }
}

fn age_from_unix(timestamp: u64) -> Option<Duration> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH + Duration::from_secs(timestamp))
        .ok()
}

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Read the cache, degrading to an empty one rather than failing. A corrupt
/// derived file must not prevent the configured catalog from loading.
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
pub enum CacheLockError {
    #[error("unable to open the model cache lock {path}")]
    Open {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("unable to lock the model cache {path}")]
    Lock {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Dedicated advisory lock for cache read–merge–write operations. The lock
/// file is separate from `models.toml`, so replacing the TOML atomically never
/// invalidates another process's lock handle.
pub struct CacheLock {
    file: std::fs::File,
    path: PathBuf,
}

impl std::fmt::Debug for CacheLock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CacheLock")
            .field("path", &self.path)
            .finish()
    }
}

impl Drop for CacheLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::flock(std::os::fd::AsRawFd::as_raw_fd(&self.file), libc::LOCK_UN);
        }
    }
}

pub fn lock(path: impl AsRef<Path>) -> Result<CacheLock, CacheLockError> {
    let path = path.as_ref();
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| CacheLockError::Open {
            path: lock_path.clone(),
            source,
        })?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| CacheLockError::Open {
            path: lock_path.clone(),
            source,
        })?;
    #[cfg(unix)]
    unsafe {
        if libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) != 0 {
            return Err(CacheLockError::Lock {
                path: lock_path,
                source: std::io::Error::last_os_error(),
            });
        }
    }
    Ok(CacheLock {
        file,
        path: lock_path,
    })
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
    #[error(transparent)]
    Lock(#[from] CacheLockError),
}

/// Write the cache through a temporary file in the same directory while
/// holding the dedicated lock. A sync interrupted mid-write cannot leave a
/// truncated catalog behind.
pub fn store(path: impl AsRef<Path>, file: &ModelsFile) -> Result<(), CacheWriteError> {
    let path = path.as_ref();
    let _guard = lock(path)?;
    store_unlocked(path, file)
}

pub fn update<R>(
    path: impl AsRef<Path>,
    update: impl FnOnce(&mut ModelsFile) -> Result<R, CacheWriteError>,
) -> Result<R, CacheWriteError> {
    let path = path.as_ref();
    let _guard = lock(path)?;
    let mut file = load(path);
    let result = update(&mut file)?;
    store_unlocked(path, &file)?;
    Ok(result)
}

fn store_unlocked(path: &Path, file: &ModelsFile) -> Result<(), CacheWriteError> {
    let mut file = file.clone();
    file.schema_version = CURRENT_SCHEMA_VERSION;
    let body = toml::to_string_pretty(&file)?;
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
            ..ModelsFile::default()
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
                    tool_support: CapabilityEvidence::Supported,
                    ..CachedModel::default()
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

        assert_eq!(loaded.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(loaded.fetched_at, Some(1_700_000_000));
        let cached = &loaded.providers["openrouter"]["anthropic/claude-sonnet-4.5"];
        assert_eq!(cached.reasoning_style, ReasoningStyle::Nested);
        assert_eq!(cached.max_context_size, Some(200_000));
        assert_eq!(cached.tool_support, CapabilityEvidence::Supported);
    }

    #[test]
    fn legacy_boolean_tool_support_is_read_as_evidence() {
        let file: ModelsFile = toml::from_str(
            r#"
            fetched_at = 10
            [providers.openrouter.model]
            supports_tools = true
            "#,
        )
        .expect("legacy cache");

        assert_eq!(
            file.providers["openrouter"]["model"].tool_support,
            CapabilityEvidence::Supported
        );
        assert!(file.provider_checked_at.is_empty());
    }

    #[test]
    fn missing_cache_reads_as_empty() {
        let directory = tempfile::tempdir().expect("temp dir");
        let loaded = load(directory.path().join("absent.toml"));
        assert!(loaded.providers.is_empty());
        assert_eq!(loaded.fetched_at, None);
    }

    #[test]
    fn corrupt_cache_is_not_fatal() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("models.toml");
        std::fs::write(&path, "this is not toml [[[ ").expect("write");
        let loaded = load(&path);
        assert!(loaded.providers.is_empty());
    }

    #[test]
    fn descriptors_are_prefixed_with_their_provider() {
        let ids = sample().descriptors().map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(ids, vec!["openrouter/anthropic/claude-sonnet-4.5"]);
    }

    #[test]
    fn provider_freshness_is_independent() {
        let mut file = ModelsFile::default();
        file.provider_checked_at
            .insert("openrouter".to_string(), now_unix());
        assert!(!file.provider_is_stale("openrouter", Duration::from_secs(60)));
        assert!(file.provider_is_stale("opencode", Duration::from_secs(60)));
    }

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
