//! Provider-neutral identities shared by agent runtime and execution tools.

use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use rand::TryRng;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// Maximum encoded length accepted for a subagent identity.
pub const MAX_SUBAGENT_ID_BYTES: usize = 64;

const SUBAGENT_ID_PREFIX: &str = "sa_";
const SUBAGENT_ID_RANDOM_BYTES: usize = 16;
const NOTICE_ID_PREFIX: &str = "notice_";
const RUNTIME_KEY_PREFIX: &str = "rk_";
const RUNTIME_KEY_RANDOM_BYTES: usize = 16;
const BACKGROUND_TASK_ID_PREFIX: &str = "bg_";
const BACKGROUND_TASK_ID_RANDOM_BYTES: usize = 16;

/// Canonical byte length of a [`BackgroundTaskId`] (`bg_` + 32 lowercase hex digits).
pub const MAX_BACKGROUND_TASK_ID_BYTES: usize =
    BACKGROUND_TASK_ID_PREFIX.len() + BACKGROUND_TASK_ID_RANDOM_BYTES * 2;

/// Maximum canonical encoded length accepted for a completion-notice ID.
pub const MAX_NOTICE_ID_BYTES: usize = NOTICE_ID_PREFIX.len() + SUBAGENT_ID_PREFIX.len() + 32;

static NEXT_OPERATION_ID: AtomicU64 = AtomicU64::new(1);

/// A unique identity for one accepted root prompt operation.
///
/// Operation ids are process-local coordination keys and are never accepted
/// from model or frontend input. A persisted operation id is provenance only;
/// it never restores live operation ownership after restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OperationId(NonZeroU64);

impl OperationId {
    /// Allocate the next process-local operation identity.
    pub(crate) fn generate() -> Result<Self, OperationIdGenerationError> {
        allocate_operation_id(&NEXT_OPERATION_ID)
    }

    /// Allocate an identity for integration tests that build operation-scoped
    /// inputs.
    #[cfg(feature = "test-support")]
    pub fn allocate_for_tests() -> Result<Self, OperationIdGenerationError> {
        Self::generate()
    }

    /// The numeric identity, for internal maps and diagnostics.
    pub fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "op-{}", self.get())
    }
}

/// Operation identity allocation failed because its counter is exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("operation identity space is exhausted")]
pub struct OperationIdGenerationError;

#[allow(
    deprecated,
    reason = "AtomicU64::try_update is unstable at Pluto's Rust 1.94 minimum"
)]
fn allocate_operation_id(counter: &AtomicU64) -> Result<OperationId, OperationIdGenerationError> {
    let value = counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            if next == 0 {
                None
            } else if next == u64::MAX {
                Some(0)
            } else {
                Some(next + 1)
            }
        })
        .map_err(|_| OperationIdGenerationError)?;
    NonZeroU64::new(value)
        .map(OperationId)
        .ok_or(OperationIdGenerationError)
}

/// A canonical opaque identity for one subagent.
///
/// IDs are generated as `sa_` followed by 32 lowercase hexadecimal digits.
/// Parsing is strict so ordinals and alternate spellings cannot become IDs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubagentId(String);

impl SubagentId {
    /// Generate a 128-bit random identity using the operating system source.
    pub fn generate() -> Result<Self, SubagentIdGenerationError> {
        random_hex_identity(SUBAGENT_ID_PREFIX, SUBAGENT_ID_RANDOM_BYTES)
            .map(Self)
            .map_err(SubagentIdGenerationError::Entropy)
    }

    /// The canonical encoded identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A failure to generate a subagent identity.
#[derive(Debug, Error)]
pub enum SubagentIdGenerationError {
    /// The operating system random source was unavailable.
    #[error("unable to generate a subagent id from operating system randomness")]
    Entropy(#[source] rand::rngs::SysError),
}

/// `prefix` followed by `random_bytes` bytes of OS entropy as lowercase hex.
fn random_hex_identity(prefix: &str, random_bytes: usize) -> Result<String, rand::rngs::SysError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = vec![0; random_bytes];
    rand::rngs::SysRng.try_fill_bytes(&mut bytes)?;
    let mut value = String::with_capacity(prefix.len() + bytes.len() * 2);
    value.push_str(prefix);
    for byte in bytes {
        value.push(HEX[(byte >> 4) as usize] as char);
        value.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(value)
}

/// An opaque identity for one root runtime, generated from OS entropy.
///
/// Persisted child rows carry it so a query can tell this runtime's rows from
/// a prior runtime's rows that reuse the same process-local [`OperationId`].
/// It does not restore live operation ownership after a restart.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RuntimeKey(String);

impl RuntimeKey {
    /// Generate a 128-bit random key using the operating system source.
    pub fn generate() -> Result<Self, RuntimeKeyGenerationError> {
        random_hex_identity(RUNTIME_KEY_PREFIX, RUNTIME_KEY_RANDOM_BYTES)
            .map(Self)
            .map_err(RuntimeKeyGenerationError::Entropy)
    }

    /// The encoded key, for storage and scope fingerprints.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn live_runtimes() -> &'static Mutex<HashSet<String>> {
    static LIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Keeps a runtime key registered as live in this process until dropped.
#[derive(Debug)]
pub(crate) struct LiveRuntimeGuard {
    key: String,
}

impl Drop for LiveRuntimeGuard {
    fn drop(&mut self) {
        live_runtimes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

pub(crate) fn register_live_runtime(key: &RuntimeKey) -> LiveRuntimeGuard {
    live_runtimes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key.as_str().to_owned());
    LiveRuntimeGuard {
        key: key.as_str().to_owned(),
    }
}

pub(crate) fn is_other_live_runtime(key: &str, requester: &RuntimeKey) -> bool {
    if key == requester.as_str() {
        return false;
    }
    live_runtimes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(key)
}

/// A failure to generate a runtime key.
#[derive(Debug, Error)]
pub enum RuntimeKeyGenerationError {
    /// The operating system random source was unavailable.
    #[error("unable to generate a runtime key from operating system randomness")]
    Entropy(#[source] rand::rngs::SysError),
}

/// A canonical opaque identity for one session-local background shell job.
///
/// IDs are generated as `bg_` followed by 32 lowercase hexadecimal digits. They
/// identify a live runtime's process record only and never an OS process ID.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BackgroundTaskId(String);

impl BackgroundTaskId {
    /// Generate a 128-bit random identity using the operating system source.
    pub fn generate() -> Result<Self, BackgroundTaskIdGenerationError> {
        random_hex_identity(BACKGROUND_TASK_ID_PREFIX, BACKGROUND_TASK_ID_RANDOM_BYTES)
            .map(Self)
            .map_err(BackgroundTaskIdGenerationError::Entropy)
    }

    /// The canonical encoded identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A failure to generate a background task identity.
#[derive(Debug, Error)]
pub enum BackgroundTaskIdGenerationError {
    /// The operating system random source was unavailable.
    #[error("unable to generate a background task id from operating system randomness")]
    Entropy(#[source] rand::rngs::SysError),
}

/// An invalid or noncanonical background task identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid background task id")]
pub struct InvalidBackgroundTaskId;

impl FromStr for BackgroundTaskId {
    type Err = InvalidBackgroundTaskId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let suffix = value
            .strip_prefix(BACKGROUND_TASK_ID_PREFIX)
            .ok_or(InvalidBackgroundTaskId)?;
        if value.len() != MAX_BACKGROUND_TASK_ID_BYTES
            || suffix.len() != BACKGROUND_TASK_ID_RANDOM_BYTES * 2
            || !suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(InvalidBackgroundTaskId);
        }
        Ok(Self(value.to_string()))
    }
}

impl TryFrom<String> for BackgroundTaskId {
    type Error = InvalidBackgroundTaskId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl TryFrom<&str> for BackgroundTaskId {
    type Error = InvalidBackgroundTaskId;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl AsRef<str> for BackgroundTaskId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for BackgroundTaskId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for BackgroundTaskId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for BackgroundTaskId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_from(value).map_err(serde::de::Error::custom)
    }
}

/// An invalid or noncanonical subagent identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid subagent id")]
pub struct InvalidSubagentId;

impl FromStr for SubagentId {
    type Err = InvalidSubagentId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let encoded = value.as_bytes();
        let suffix = encoded
            .strip_prefix(SUBAGENT_ID_PREFIX.as_bytes())
            .ok_or(InvalidSubagentId)?;
        if encoded.len() > MAX_SUBAGENT_ID_BYTES
            || suffix.len() != SUBAGENT_ID_RANDOM_BYTES * 2
            || !suffix
                .iter()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
        {
            return Err(InvalidSubagentId);
        }
        Ok(Self(value.to_string()))
    }
}

impl TryFrom<String> for SubagentId {
    type Error = InvalidSubagentId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::from_str(&value)
    }
}

impl TryFrom<&str> for SubagentId {
    type Error = InvalidSubagentId;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl AsRef<str> for SubagentId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for SubagentId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for SubagentId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SubagentId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_from(value).map_err(serde::de::Error::custom)
    }
}

/// A stable identity for the one completion notice associated with a child.
///
/// It is derived from a canonical [`SubagentId`], so retries and restarts use
/// the same key without restoring runtime ownership from persisted operation
/// metadata.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NoticeId(String);

impl NoticeId {
    /// Derives the unique completion-notice identity for `subagent_id`.
    pub fn for_subagent(subagent_id: &SubagentId) -> Self {
        Self(format!("{NOTICE_ID_PREFIX}{}", subagent_id.as_str()))
    }

    /// The canonical encoded identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&SubagentId> for NoticeId {
    fn from(subagent_id: &SubagentId) -> Self {
        Self::for_subagent(subagent_id)
    }
}

impl From<SubagentId> for NoticeId {
    fn from(subagent_id: SubagentId) -> Self {
        Self::for_subagent(&subagent_id)
    }
}

/// An invalid or noncanonical completion-notice identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid completion notice id")]
pub struct InvalidNoticeId;

impl FromStr for NoticeId {
    type Err = InvalidNoticeId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() > MAX_NOTICE_ID_BYTES {
            return Err(InvalidNoticeId);
        }
        let subagent_id = value
            .strip_prefix(NOTICE_ID_PREFIX)
            .ok_or(InvalidNoticeId)?;
        SubagentId::try_from(subagent_id).map_err(|_| InvalidNoticeId)?;
        Ok(Self(value.to_string()))
    }
}

impl TryFrom<String> for NoticeId {
    type Error = InvalidNoticeId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::from_str(&value)
    }
}

impl TryFrom<&str> for NoticeId {
    type Error = InvalidNoticeId;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl AsRef<str> for NoticeId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for NoticeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for NoticeId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for NoticeId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_from(value).map_err(serde::de::Error::custom)
    }
}

/// The writer identity carried by mutation locks and the session change ledger.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WriterId {
    /// Work performed by the root agent.
    #[default]
    Root,
    /// Work performed by a subagent.
    Subagent(SubagentId),
}

impl fmt::Display for WriterId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root => formatter.write_str("root agent"),
            Self::Subagent(id) => write!(formatter, "subagent {id}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn operation_ids_are_unique_nonzero_and_exhaustion_is_typed() {
        let counter = AtomicU64::new(1);
        let first = allocate_operation_id(&counter).expect("the first id is available");
        let second = allocate_operation_id(&counter).expect("the second id is available");
        assert_ne!(first, second);
        assert_eq!(first.get(), 1);
        assert_eq!(second.get(), 2);
        assert_eq!(first.to_string(), "op-1");

        let exhausted = AtomicU64::new(u64::MAX);
        let last = allocate_operation_id(&exhausted).expect("the final id remains available");
        assert_eq!(last.get(), u64::MAX);
        assert_eq!(
            allocate_operation_id(&exhausted),
            Err(OperationIdGenerationError)
        );
    }

    #[test]
    fn generated_ids_are_canonical_and_round_trip_through_serde() {
        let id = SubagentId::generate().expect("the system random source is available");
        assert_eq!(id.as_str().len(), SUBAGENT_ID_PREFIX.len() + 32);
        assert!(id.as_str().starts_with(SUBAGENT_ID_PREFIX));
        assert!(
            id.as_str()[SUBAGENT_ID_PREFIX.len()..]
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        let encoded = serde_json::to_string(&id).unwrap();
        assert_eq!(serde_json::from_str::<SubagentId>(&encoded).unwrap(), id);
    }

    #[test]
    fn runtime_keys_are_fixed_width_hex_and_distinct_per_generation() {
        let first = RuntimeKey::generate().expect("the system random source is available");
        let second = RuntimeKey::generate().expect("the system random source is available");
        assert_ne!(first, second);
        let digits = first
            .as_str()
            .strip_prefix(RUNTIME_KEY_PREFIX)
            .expect("generated keys carry the runtime prefix");
        assert_eq!(digits.len(), RUNTIME_KEY_RANDOM_BYTES * 2);
        assert!(
            digits
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
    }

    #[test]
    fn parsing_rejects_ordinals_noncanonical_hex_and_oversized_values() {
        for invalid in [
            "1",
            "subagent-1",
            "sa_0123456789abcdef0123456789ABCDEf",
            "sa_0123456789abcdef0123456789abcdef0",
        ] {
            assert!(
                SubagentId::try_from(invalid).is_err(),
                "accepted {invalid:?}"
            );
            let wire_value = serde_json::to_string(invalid).unwrap();
            assert!(
                serde_json::from_str::<SubagentId>(&wire_value).is_err(),
                "serde accepted {invalid:?}"
            );
        }
        let oversized = format!("sa_{}", "a".repeat(MAX_SUBAGENT_ID_BYTES));
        assert!(SubagentId::try_from(oversized.as_str()).is_err());
        let oversized_wire = serde_json::to_string(&oversized).unwrap();
        assert!(serde_json::from_str::<SubagentId>(&oversized_wire).is_err());
    }

    #[test]
    fn notice_ids_are_stable_typed_and_strictly_parsed() {
        let subagent_id = SubagentId::try_from("sa_0123456789abcdef0123456789abcdef")
            .expect("fixture id is canonical");
        let notice_id = NoticeId::for_subagent(&subagent_id);

        assert_eq!(
            notice_id.as_str(),
            "notice_sa_0123456789abcdef0123456789abcdef"
        );
        assert_eq!(NoticeId::from(&subagent_id), notice_id);
        assert_eq!(NoticeId::try_from(notice_id.as_str()).unwrap(), notice_id);
        let encoded = serde_json::to_string(&notice_id).unwrap();
        assert_eq!(
            serde_json::from_str::<NoticeId>(&encoded).unwrap(),
            notice_id
        );

        let oversized = format!("notice_{}", "x".repeat(MAX_NOTICE_ID_BYTES));
        for invalid in [
            "notice_1",
            "notice_sa_0123456789abcdef0123456789ABCDEf",
            "notice_sa_0123456789abcdef0123456789abcdef0",
            oversized.as_str(),
        ] {
            assert!(NoticeId::try_from(invalid).is_err(), "accepted {invalid:?}");
        }
    }
}
