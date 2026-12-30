//! In place of `process` on a system without process groups, where the children
//! of a server could not be stopped with it. No server is started there.

use std::path::Path;

use tokio::process::{ChildStdin, ChildStdout};
use tokio::time::Instant;

use super::environment::ServerEnvironment;
use super::secrets::KnownSecrets;
use super::{McpServerError, McpTransportKind, StdioServer};

#[derive(Debug)]
pub(super) enum ServerProcess {}

pub(super) type ServerPipes = (ChildStdin, ChildStdout);

impl ServerProcess {
    pub fn spawn(
        _server: &StdioServer,
        _environment: &ServerEnvironment,
        _workspace: &Path,
    ) -> Result<(Self, ServerPipes), McpServerError> {
        Err(McpServerError::UnsupportedTransport(
            McpTransportKind::Stdio,
        ))
    }

    pub async fn stop(&mut self, _close: impl Future<Output = ()>, _deadline: Instant) -> bool {
        match *self {}
    }

    pub async fn kill(&mut self) -> bool {
        match *self {}
    }

    pub async fn stderr(&mut self, _secrets: &KnownSecrets, _deadline: Instant) -> String {
        match *self {}
    }
}
