//! Path lookups that may never return, kept away from the async tasks.

use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::sync::{Semaphore, oneshot};

/// Bounds the threads that lookups on dead mounts can hold.
const MAX_RUNNING: usize = 8;
/// How long a lookup waits for others before the call fails.
const ADMISSION_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub(crate) enum LookupError {
    #[error(
        "other path lookups are not finishing, so this call was not checked and not run. A file \
         system may have stopped responding"
    )]
    Busy,
    #[error("the thread for a path lookup could not be started: {0}")]
    Thread(#[from] std::io::Error),
    #[error("a path lookup failed unexpectedly")]
    Panicked,
}

/// Runs lookups on threads of their own, shared by a session and its children.
///
/// Dropping the future abandons the lookup at once. Its thread ends when the
/// file system answers and counts against the bound until then. These are not
/// runtime threads, so one that never ends does not hold up shutdown.
#[derive(Debug, Clone)]
pub(crate) struct PathLookups(Arc<Semaphore>);

impl Default for PathLookups {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(MAX_RUNNING)))
    }
}

impl PathLookups {
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        lookup: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, LookupError> {
        let admission = Arc::clone(&self.0).acquire_owned();
        let permit = tokio::time::timeout(ADMISSION_WAIT, admission)
            .await
            .map_err(|_elapsed| LookupError::Busy)?
            // The semaphore is never closed.
            .map_err(|_closed| LookupError::Busy)?;
        let (sender, answer) = oneshot::channel();
        std::thread::Builder::new()
            .name("pluto-path-lookup".to_string())
            .spawn(move || {
                let result = lookup();
                // Released first, so whoever gets the answer can look up again.
                drop(permit);
                if sender.send(result).is_err() {
                    tracing::debug!("a path lookup finished after its call was cancelled");
                }
            })?;
        answer.await.map_err(|_dropped| LookupError::Panicked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::SubagentId;
    use crate::tools::ExecutionContext;

    #[tokio::test(start_paused = true)]
    async fn stuck_lookups_are_bounded_and_the_next_one_fails_instead_of_waiting() {
        let lookups = PathLookups::default();
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocked = Arc::new(std::sync::Mutex::new(blocked));
        for _ in 0..MAX_RUNNING {
            let blocked = Arc::clone(&blocked);
            let mut stuck = Box::pin(lookups.run(move || {
                blocked.lock().unwrap().recv().unwrap_err();
            }));
            // One poll starts the thread; dropping the future abandons it.
            assert!(futures::poll!(&mut stuck).is_pending());
        }
        assert_eq!(lookups.0.available_permits(), 0);

        let error = lookups.run(|| ()).await.unwrap_err();
        assert!(matches!(error, LookupError::Busy), "{error}");

        drop(release);
        while lookups.0.available_permits() < MAX_RUNNING {
            std::thread::yield_now();
        }
        assert_eq!(lookups.run(|| 7).await.unwrap(), 7);
    }

    #[test]
    fn a_child_shares_the_bound_of_its_session() {
        let workspace = tempfile::tempdir().unwrap();
        let session = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let id = SubagentId::try_from("sa_0123456789abcdef0123456789abcdef").unwrap();
        let child = session.child(id);

        assert!(Arc::ptr_eq(&session.lookups().0, &child.lookups().0));
    }

    #[tokio::test]
    async fn a_lookup_that_panics_gives_its_place_back() {
        let lookups = PathLookups::default();
        for _ in 0..=MAX_RUNNING {
            let error = lookups.run(|| panic!("lookup")).await.unwrap_err();
            assert!(matches!(error, LookupError::Panicked), "{error}");
        }
    }
}
