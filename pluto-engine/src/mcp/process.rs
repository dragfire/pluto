//! The processes of a stdio server: the one that Pluto starts and whatever that
//! one starts.
//!
//! They form a process group of their own. A process that leaves the group,
//! for example with `setsid`, is out of reach.

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::environment::ServerEnvironment;
use super::secrets::KnownSecrets;
use super::{McpServerError, StdioServer};
use crate::visible::visible_text;

/// How long a server has to end on its own once its input is closed.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// How long its processes have after `SIGTERM`.
const TERMINATION_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for the end of a server that was killed without a grace.
const KILL_WAIT: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

const STDERR_TAIL_BYTES: usize = 32 * 1024;
const STDERR_CHUNK_BYTES: usize = 8 * 1024;

/// Dropping it kills every process in the group and does not wait.
#[derive(Debug)]
pub(super) struct ServerProcess {
    /// Before `child`: dropping that one can free the process id, and with it
    /// the id of the group.
    group: ProcessGroup,
    child: Child,
    stderr: StderrTail,
}

/// The input and the output of a server.
pub(super) type ServerPipes = (ChildStdin, ChildStdout);

impl ServerProcess {
    pub fn spawn(
        server: &StdioServer,
        environment: &ServerEnvironment,
        workspace: &Path,
    ) -> Result<(Self, ServerPipes), McpServerError> {
        let mut command = Command::new(program(server.command(), workspace));
        command
            .args(server.args().iter().map(|argument| argument.expose()))
            .current_dir(workspace)
            .env_clear()
            .envs(environment.variables())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        // Without the command, which can hold a secret.
        let mut child = command.spawn().map_err(|error| McpServerError::Spawn {
            reason: error.to_string(),
        })?;
        let group = ProcessGroup::led_by(&child);
        let pipes = child.stdin.take().zip(child.stdout.take());
        let process = Self {
            group,
            stderr: StderrTail::drain(child.stderr.take()),
            child,
        };
        let pipes = pipes.ok_or_else(|| McpServerError::Spawn {
            reason: "it has no input or no output".into(),
        })?;
        Ok((process, pipes))
    }

    /// Ends every process of the server, first by `close`, which closes its
    /// input, then with `SIGTERM`, and last with `SIGKILL`. From `deadline` on
    /// it waits for nothing.
    ///
    /// Returns whether none is left. It can be called again.
    pub async fn stop(&mut self, close: impl Future<Output = ()>, deadline: Instant) -> bool {
        if self.group.is_gone() {
            return true;
        }
        let grace = |duration| deadline.min(Instant::now() + duration);
        let ended = async {
            close.await;
            while !self.leader_has_exited() {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        };
        let ended = tokio::time::timeout_at(grace(EXIT_GRACE), ended).await;
        if ended.is_err() {
            tracing::debug!("an MCP server is still running after its input was closed");
        }
        if self.is_gone_by(Instant::now()).await {
            return true;
        }
        self.group.signal(libc::SIGTERM);
        if self.is_gone_by(grace(TERMINATION_GRACE)).await {
            return true;
        }
        self.group.signal(libc::SIGKILL);
        self.is_gone_by(deadline).await
    }

    /// Kills every process of the server at once. Returns whether none is left.
    pub async fn kill(&mut self) -> bool {
        self.group.signal(libc::SIGKILL);
        self.is_gone_by(Instant::now() + KILL_WAIT).await
    }

    /// The end of what the server wrote to its error output since the last call.
    /// Waits for what is still on its way, but not beyond `deadline`.
    pub async fn stderr(&mut self, secrets: &KnownSecrets, deadline: Instant) -> String {
        self.stderr.take(secrets, deadline).await
    }

    async fn is_gone_by(&mut self, deadline: Instant) -> bool {
        loop {
            // In this order: until the leader is waited for, it counts as a
            // member of the group.
            if self.leader_has_exited() && self.group.check_gone() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            tokio::time::sleep_until(deadline.min(now + POLL_INTERVAL)).await;
        }
    }

    /// Called only to stop the server. Waiting for the leader frees its process
    /// id, so a group that has been empty for long could be someone else's.
    fn leader_has_exited(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(status) => status.is_some(),
            Err(error) => {
                tracing::debug!(%error, "could not wait for an MCP server");
                true
            }
        }
    }
}

/// A command with a `/` is relative to the workspace. One without is looked up
/// in the `PATH` of the server.
fn program(command: &str, workspace: &Path) -> PathBuf {
    if command.contains('/') {
        workspace.join(command)
    } else {
        command.into()
    }
}

/// `None` once it is known to be empty: its id can then be used again.
#[derive(Debug)]
struct ProcessGroup(Option<libc::pid_t>);

impl ProcessGroup {
    fn led_by(child: &Child) -> Self {
        let id = child.id().and_then(|id| id.try_into().ok());
        // `kill` reads -1 and 0 as other processes than those of a group.
        Self(id.filter(|id| *id > 1))
    }

    fn is_gone(&self) -> bool {
        self.0.is_none()
    }

    fn check_gone(&mut self) -> bool {
        if let Err(error) = self.send(0)
            && error.raw_os_error() == Some(libc::ESRCH)
        {
            self.0 = None;
        }
        self.is_gone()
    }

    fn signal(&self, signal: libc::c_int) {
        if let Err(error) = self.send(signal)
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            tracing::debug!(%error, signal, "could not signal the processes of an MCP server");
        }
    }

    fn send(&self, signal: libc::c_int) -> std::io::Result<()> {
        let Some(id) = self.0 else {
            return Ok(());
        };
        // SAFETY: `kill` touches no memory. The id is that of the group that
        // `spawn` created, and is forgotten once that group is empty.
        match unsafe { libc::kill(-id, signal) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
    }
}

/// Reads the error output for as long as the server runs, because a server
/// blocks once the pipe is full, and keeps the end of it.
struct StderrTail {
    kept: Arc<Mutex<Tail>>,
    drain: JoinHandle<()>,
}

#[derive(Default)]
struct Tail {
    bytes: VecDeque<u8>,
    is_cut: bool,
}

impl fmt::Debug for StderrTail {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("StderrTail").finish_non_exhaustive()
    }
}

impl StderrTail {
    fn drain(stderr: Option<impl AsyncRead + Send + Unpin + 'static>) -> Self {
        let kept = Arc::new(Mutex::new(Tail::default()));
        let tail = Arc::clone(&kept);
        let drain = tokio::spawn(async move {
            let Some(mut stderr) = stderr else {
                return;
            };
            let mut chunk = vec![0; STDERR_CHUNK_BYTES];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) => return,
                    Ok(read) => tail
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(&chunk[..read]),
                    Err(error) => {
                        tracing::debug!(%error, "could not read the error output of an MCP server");
                        return;
                    }
                }
            }
        });
        Self { kept, drain }
    }

    /// In visible characters, without the secrets.
    async fn take(&mut self, secrets: &KnownSecrets, deadline: Instant) -> String {
        if !self.drain.is_finished()
            && tokio::time::timeout_at(deadline, &mut self.drain)
                .await
                .is_err()
        {
            tracing::debug!("the error output of an MCP server is still open");
        }
        let mut tail =
            std::mem::take(&mut *self.kept.lock().unwrap_or_else(PoisonError::into_inner));
        let is_cut = tail.is_cut;
        let bytes = tail.bytes.make_contiguous();
        visible_text(&if is_cut {
            secrets.hide_in_tail(bytes)
        } else {
            secrets.hide(&String::from_utf8_lossy(bytes))
        })
    }
}

impl Tail {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend(chunk);
        let excess = self.bytes.len().saturating_sub(STDERR_TAIL_BYTES);
        self.is_cut |= excess > 0;
        self.bytes.drain(..excess);
    }
}

impl Drop for StderrTail {
    fn drop(&mut self) {
        self.drain.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_command_with_a_separator_is_relative_to_the_workspace() {
        for (command, expected) in [
            ("npx", "npx"),
            ("./serve", "/work/./serve"),
            ("bin/serve", "/work/bin/serve"),
            ("../serve", "/work/../serve"),
            ("/usr/bin/serve", "/usr/bin/serve"),
        ] {
            assert_eq!(program(command, Path::new("/work")), Path::new(expected));
        }
    }

    #[test]
    fn a_tail_keeps_the_last_bytes_and_knows_whether_it_is_cut() {
        let mut tail = Tail::default();
        tail.push(&vec![b'a'; STDERR_TAIL_BYTES - 1]);
        tail.push(b"b");
        assert!(!tail.is_cut);
        tail.push(b"c");
        assert!(tail.is_cut);
        tail.push(b"");
        assert!(tail.is_cut);
        assert_eq!(tail.bytes.len(), STDERR_TAIL_BYTES);
        assert_eq!(tail.bytes.make_contiguous().last_chunk(), Some(b"abc"));
    }

    #[tokio::test]
    async fn an_error_output_that_stays_open_is_read_only_until_the_deadline() {
        let (mut server, stderr) = tokio::io::duplex(64);
        let mut tail = StderrTail::drain(Some(stderr));
        tokio::io::AsyncWriteExt::write_all(&mut server, b"text")
            .await
            .unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(500);
        assert_eq!(tail.take(&KnownSecrets::default(), deadline).await, "text");
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(server);
    }

    #[tokio::test]
    async fn a_secret_is_hidden_in_the_error_output_also_if_it_is_cut() {
        let secrets = KnownSecrets::new(["SECRET-VALUE".into()]);
        let whole = b"\x1b[31mSECRET-VALUE\n".to_vec();
        let mut cut = b"SECRET-VALUE".to_vec();
        cut.resize(STDERR_TAIL_BYTES + 5, b'.');
        for (written, shown) in [
            (whole, "\\u{1b}[31m<redacted>\\n".to_string()),
            (
                cut,
                format!("<redacted>{}", ".".repeat(STDERR_TAIL_BYTES - 11)),
            ),
        ] {
            let mut tail = StderrTail::drain(Some(std::io::Cursor::new(written)));
            let deadline = Instant::now() + Duration::from_secs(10);
            assert_eq!(tail.take(&secrets, deadline).await, shown);
            assert_eq!(tail.take(&secrets, deadline).await, "");
        }
    }

    #[test]
    fn an_empty_group_is_never_signalled() {
        let group = ProcessGroup(None);
        // Signal 0 to an existing group would succeed, and so does this one.
        assert!(group.send(libc::SIGKILL).is_ok());
        assert!(group.is_gone());
    }
}
