//! Provider credentials, kept out of the file people share.
//!
//! `config.toml` supports an inline `api_key`, and that is how a live key ends
//! up in the file that gets copied between machines, pasted into an issue, or
//! committed. This module gives a key somewhere else to live: a separate
//! machine-owned file with owner-only permissions, which nothing prints and
//! no other feature writes to.
//!
//! It is not a secret store. A local process running as the user can read it,
//! exactly as it can read `~/.aws/credentials` or a shell profile. What it
//! buys is that a key is never in the file a person hand-edits and shares.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::toml_diagnostic::RedactedTomlError;

/// A secret that does not print itself.
///
/// Exists because an API key has to travel through types that derive `Debug` —
/// `UiEffect` is logged, compared in tests, and rendered into panic messages —
/// and a `String` there puts the key in all three. The inner value comes out
/// only through [`Self::expose`], which is greppable: every place a key is
/// actually read is one search away.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// Read the secret. Named to be conspicuous at the call site.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<T: Into<String>> From<T> for SecretString {
    fn from(value: T) -> Self {
        Self(value.into())
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The length is deliberately not shown either: it narrows the search
        // space for anyone who finds the log, and it is not information the
        // reader of a debug line needs.
        formatter.write_str("SecretString(<redacted>)")
    }
}

/// `~/.pluto/credentials.toml`.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    /// Provider name -> API key.
    providers: BTreeMap<String, String>,
}

impl Credentials {
    pub fn get(&self, provider: &str) -> Option<&str> {
        self.providers.get(provider).map(String::as_str)
    }

    pub fn set(&mut self, provider: impl Into<String>, key: impl Into<String>) {
        self.providers.insert(provider.into(), key.into());
    }

    pub fn remove(&mut self, provider: &str) -> bool {
        self.providers.remove(provider).is_some()
    }

    /// The providers that have a stored key. Names only — this type never
    /// hands out every secret it holds at once, so no caller can casually log
    /// or render the collection.
    pub fn providers(&self) -> impl Iterator<Item = &str> {
        self.providers.keys().map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

/// Deliberately hand-written to print nothing. The derived form would put
/// every stored key into any `{:?}` that touches a config, a runtime, or an
/// error — including the ones that reach a log file on disk.
impl std::fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("providers", &self.providers.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Read stored credentials, degrading to none rather than failing.
///
/// A missing file is the normal state. An unreadable one warns and continues:
/// the env var and the config's own `api_key` are still live, so a damaged
/// credentials file must not be the thing that stops a session starting.
pub fn load(path: impl AsRef<Path>) -> Credentials {
    let path = path.as_ref();
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Credentials::default();
        }
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "could not read stored credentials; falling back to the environment"
            );
            return Credentials::default();
        }
    };
    match decode(&content) {
        Ok(credentials) => credentials,
        Err(error) => {
            // `error` is a `RedactedTomlError`, not the parser's own: this
            // file is entirely secrets, and `toml`'s `Display` quotes the
            // line it stopped on.
            tracing::warn!(
                path = %path.display(),
                %error,
                "stored credentials are unreadable; falling back to the environment"
            );
            Credentials::default()
        }
    }
}

/// Decode credentials, reporting failure without echoing the file.
///
/// Split into the two decoding steps so the failure can be categorized
/// without reading the parser's message, which embeds the rejected value.
fn decode(content: &str) -> Result<Credentials, RedactedTomlError> {
    let document: toml::Table =
        toml::from_str(content).map_err(|error| RedactedTomlError::syntax(content, &error))?;
    document
        .try_into()
        .map_err(|error| RedactedTomlError::shape(content, &error))
}

/// Why stored credentials could not be read.
///
/// Exists because [`load`]'s tolerance is right for starting a session and
/// wrong for changing the file: "absent" and "unreadable" are the same value
/// to a caller that is about to write, and adding one key to an empty
/// `Credentials` replaced a damaged file that still held recoverable ones.
#[derive(Debug, thiserror::Error)]
pub enum CredentialReadError {
    #[error("unable to read credentials {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("unable to parse credentials {path}")]
    Parse {
        path: PathBuf,
        #[source]
        source: RedactedTomlError,
    },
}

/// Read stored credentials, or say why not.
///
/// A missing file is still `Ok`, because that is the first-run state; only a
/// file that exists and cannot be understood is an error.
pub fn load_strict(path: impl AsRef<Path>) -> Result<Credentials, CredentialReadError> {
    let path = path.as_ref();
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Credentials::default());
        }
        Err(source) => {
            return Err(CredentialReadError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    decode(&content).map_err(|source| CredentialReadError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialUpdateError {
    #[error(transparent)]
    Read(#[from] CredentialReadError),
    #[error(transparent)]
    Write(#[from] CredentialWriteError),
}

/// Change stored credentials under the file lock, refusing to write over a
/// store that could not be read.
///
/// The lock is the same one `persist` uses for the rest of `~/.pluto`, so two
/// concurrent `provider add` flows queue instead of each writing back the one
/// key it added.
pub fn update<T>(
    path: impl AsRef<Path>,
    edit: impl FnOnce(&mut Credentials) -> T,
) -> Result<T, CredentialUpdateError> {
    let path = path.as_ref();
    let _guard = crate::persist::lock(path).map_err(|source| CredentialReadError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut credentials = load_strict(path)?;
    let outcome = edit(&mut credentials);
    store(path, &credentials)?;
    Ok(outcome)
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialWriteError {
    #[error("unable to serialize credentials")]
    Serialize(#[from] toml::ser::Error),
    #[error("unable to write credentials {path}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Write credentials with owner-only permissions.
///
/// Through `persist::write_atomic`, which sets the mode on the temporary file
/// *before* the secret is written to it rather than on the destination
/// afterwards: creating world-readable and chmod-ing after leaves a window in
/// which the key is readable, and on the destination that window is after the
/// rename, when the file is already live.
pub fn store(
    path: impl AsRef<Path>,
    credentials: &Credentials,
) -> Result<(), CredentialWriteError> {
    let path = path.as_ref();
    let body = toml::to_string_pretty(credentials)?;
    let write_error = |source| CredentialWriteError::Write {
        path: path.to_path_buf(),
        source,
    };
    crate::persist::write_atomic(path, body.as_bytes(), Some(crate::persist::OWNER_ONLY))
        .map_err(write_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_reads_back_by_provider() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("credentials.toml");
        let mut credentials = Credentials::default();
        credentials.set("openrouter", "sk-or-v1-secret");

        store(&path, &credentials).expect("store");
        let loaded = load(&path);

        assert_eq!(loaded.get("openrouter"), Some("sk-or-v1-secret"));
        assert_eq!(loaded.get("opencode"), None);
    }

    #[test]
    fn a_missing_file_reads_as_no_credentials() {
        let directory = tempfile::tempdir().expect("temp dir");

        let loaded = load(directory.path().join("absent.toml"));

        assert!(loaded.is_empty());
    }

    #[test]
    fn a_corrupt_file_does_not_stop_a_session_starting() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("credentials.toml");
        std::fs::write(&path, "not [[ toml").expect("write");

        assert!(load(&path).is_empty());
    }

    /// Run `load` against `body` and return everything it logged.
    ///
    /// The assertion is on emitted log bytes rather than a returned error,
    /// because the log is where the credential went: `load` degrades to
    /// `Credentials::default()` and the `tracing` event is the only rendering
    /// of the failure.
    ///
    /// One *global* subscriber, installed once, with a sink the capture swaps
    /// in under a lock. A per-call `with_default` is thread-local while
    /// tracing's callsite interest cache is global, so under a parallel run
    /// the warning could be cached as uninteresting and the capture came back
    /// empty perhaps one run in three.
    fn log_of_loading(body: &str) -> String {
        use std::sync::{Arc, Mutex, OnceLock};

        type Sink = Arc<Mutex<Vec<u8>>>;
        static SINK: Mutex<Option<Sink>> = Mutex::new(None);
        static CAPTURE: Mutex<()> = Mutex::new(());
        static INSTALLED: OnceLock<()> = OnceLock::new();

        struct SinkWriter;
        impl std::io::Write for SinkWriter {
            fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
                if let Some(sink) = SINK
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                {
                    sink.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend_from_slice(buffer);
                }
                Ok(buffer.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        INSTALLED.get_or_init(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_writer(|| SinkWriter)
                .with_ansi(false)
                .with_max_level(tracing::Level::TRACE)
                .finish();
            // An error means something else already installed one; the
            // capture below then simply sees nothing and the test says so.
            let _ = tracing::subscriber::set_global_default(subscriber);
        });

        let _capture = CAPTURE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("credentials.toml");
        std::fs::write(&path, body).expect("write");
        let buffer: Sink = Arc::new(Mutex::new(Vec::new()));
        *SINK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&buffer));

        let loaded = load(&path);

        *SINK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        assert!(loaded.is_empty(), "a rejected file yields no credentials");
        let captured = buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        String::from_utf8(captured).expect("utf-8 log")
    }

    /// R01. A stray token next to a key made `toml`'s `Display` quote the
    /// line, and the warning carried the credential into the log file.
    #[test]
    fn a_malformed_file_does_not_log_the_credential() {
        let log = log_of_loading("[providers]\nopenrouter = \"sk-or-v1-REVIEWSECRET\" trailing\n");

        assert!(!log.contains("sk-or-v1-REVIEWSECRET"), "{log}");
        assert!(log.contains("unreadable"), "{log}");
        assert!(
            log.contains("line 2"),
            "the position still has to survive: {log}"
        );
    }

    /// The other route in: `serde`'s message embeds the rejected value, with
    /// no source excerpt involved.
    #[test]
    fn a_wrongly_typed_value_does_not_log_the_credential() {
        let log = log_of_loading("[providers]\nopenrouter = [\"sk-or-v1-REVIEWSECRET\"]\n");

        assert!(!log.contains("sk-or-v1-REVIEWSECRET"), "{log}");
        assert!(log.contains("wrong type"), "{log}");
    }

    /// R14. `load` answers a damaged file with an empty store, which is right
    /// for starting a session and destructive when the caller is about to
    /// write: adding one key replaced every recoverable key beside it.
    #[test]
    fn adding_a_credential_to_a_damaged_store_fails_and_changes_nothing() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("credentials.toml");
        let damaged = "[providers]\nopenrouter = \"sk-or-v1-existing\" trailing\n";
        std::fs::write(&path, damaged).expect("write");

        let error = update(&path, |credentials| {
            credentials.set("opencode", "sk-new");
        })
        .expect_err("a store that cannot be read must not be replaced");

        assert!(matches!(error, CredentialUpdateError::Read(_)), "{error:?}");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            damaged,
            "the damaged file was modified"
        );
        // And the failure says where, without quoting the file.
        let rendered = format!("{error} {:?}", std::error::Error::source(&error));
        assert!(!rendered.contains("sk-or-v1-existing"), "{rendered}");
    }

    /// An unreadable file is not an absent one either.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_store_is_an_error_rather_than_an_empty_one() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("credentials.toml");
        std::fs::write(&path, "[providers]\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");

        let outcome = load_strict(&path);

        // Running as root defeats the mode, so only assert when it took.
        if std::fs::read_to_string(&path).is_err() {
            assert!(matches!(outcome, Err(CredentialReadError::Read { .. })));
        }
    }

    /// A healthy store still updates, and keeps what was already there.
    #[test]
    fn an_update_keeps_the_keys_it_did_not_touch() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("credentials.toml");
        let mut seed = Credentials::default();
        seed.set("openrouter", "sk-or-v1-existing");
        store(&path, &seed).expect("store");

        update(&path, |credentials| credentials.set("opencode", "sk-new")).expect("update");

        let loaded = load(&path);
        assert_eq!(loaded.get("openrouter"), Some("sk-or-v1-existing"));
        assert_eq!(loaded.get("opencode"), Some("sk-new"));
    }

    /// The whole point of the separate file. A key written world-readable is
    /// no better protected than one sitting in `config.toml`.
    #[cfg(unix)]
    #[test]
    fn the_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("credentials.toml");
        let mut credentials = Credentials::default();
        credentials.set("openrouter", "sk-or-v1-secret");

        store(&path, &credentials).expect("store");

        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "mode was {:o}", mode & 0o777);
    }

    /// A `{:?}` on a config, a runtime, or an error must not put the key in a
    /// log file. Debug prints the provider names and nothing else.
    /// The key travels through `UiEffect`, which derives `Debug` and is
    /// logged. A `String` there would put the credential in the log file.
    #[test]
    fn a_secret_does_not_print_itself() {
        let secret = SecretString::from("sk-or-v1-secret");

        let rendered = format!("{secret:?}");

        assert!(!rendered.contains("sk-or-v1-secret"), "{rendered}");
        assert_eq!(secret.expose(), "sk-or-v1-secret");
    }

    /// Nested inside a container that derives `Debug` — the shape that
    /// actually occurs — the redaction still has to hold.
    #[test]
    fn a_secret_stays_redacted_inside_a_derived_debug() {
        #[derive(Debug)]
        #[allow(dead_code, reason = "the fields exist only to be rendered by Debug")]
        struct Effect {
            name: &'static str,
            api_key: Option<SecretString>,
        }

        let rendered = format!(
            "{:?}",
            Effect {
                name: "openrouter",
                api_key: Some(SecretString::from("sk-or-v1-secret")),
            }
        );

        assert!(!rendered.contains("sk-or-v1-secret"), "{rendered}");
        assert!(rendered.contains("openrouter"), "{rendered}");
    }

    #[test]
    fn debug_never_renders_a_key() {
        let mut credentials = Credentials::default();
        credentials.set("openrouter", "sk-or-v1-secret");

        let rendered = format!("{credentials:?}");

        assert!(!rendered.contains("sk-or-v1-secret"), "{rendered}");
        assert!(rendered.contains("openrouter"), "{rendered}");
    }

    #[test]
    fn removing_a_credential_reports_whether_there_was_one() {
        let mut credentials = Credentials::default();
        credentials.set("openrouter", "sk-or-v1-secret");

        assert!(credentials.remove("openrouter"));
        assert!(!credentials.remove("openrouter"));
        assert!(credentials.is_empty());
    }
}
