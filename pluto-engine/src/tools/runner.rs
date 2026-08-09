use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::process::Command;

use super::context::ExternalRunnerConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunnerCapabilities {
    pub workspace_writes_only: bool,
    pub host_reads: bool,
    pub network: bool,
}

pub(crate) struct CommandRequest<'a> {
    pub workspace: &'a Path,
    pub command: &'a str,
}

pub(crate) struct PreparedCommand {
    pub command: Command,
    pub stdin: Option<Vec<u8>>,
}

trait CommandRunner {
    fn capabilities(&self) -> RunnerCapabilities;
    fn prepare(&self, request: CommandRequest<'_>) -> Result<PreparedCommand>;
}

pub(crate) fn prepare_sandboxed(
    external: Option<&ExternalRunnerConfig>,
    request: CommandRequest<'_>,
) -> Result<(PreparedCommand, RunnerCapabilities)> {
    if let Some(config) = external {
        let runner = ExternalRunner(config);
        let capabilities = runner.capabilities();
        return Ok((runner.prepare(request)?, capabilities));
    }

    let runner = NativeRunner;
    let capabilities = runner.capabilities();
    Ok((runner.prepare(request)?, capabilities))
}

pub(crate) fn native_available() -> bool {
    cfg!(target_os = "macos") && Path::new("/usr/bin/sandbox-exec").is_file()
}

struct ExternalRunner<'a>(&'a ExternalRunnerConfig);

#[derive(Serialize)]
struct ExternalRequest<'a> {
    protocol: &'static str,
    workspace: &'a Path,
    command: &'a str,
}

impl CommandRunner for ExternalRunner<'_> {
    fn capabilities(&self) -> RunnerCapabilities {
        // The protocol delegates policy enforcement to the configured runner.
        // These conservative values avoid making claims it did not attest to.
        RunnerCapabilities {
            workspace_writes_only: false,
            host_reads: true,
            network: true,
        }
    }

    fn prepare(&self, request: CommandRequest<'_>) -> Result<PreparedCommand> {
        let mut command = Command::new(self.0.executable());
        command
            .args(self.0.args())
            .stdin(Stdio::piped())
            .current_dir(request.workspace);
        let stdin = serde_json::to_vec(&ExternalRequest {
            protocol: "pluto.external-runner/v1",
            workspace: request.workspace,
            command: request.command,
        })
        .context("serialize sandbox request")?;
        Ok(PreparedCommand {
            command,
            stdin: Some(stdin),
        })
    }
}

struct NativeRunner;

impl CommandRunner for NativeRunner {
    fn capabilities(&self) -> RunnerCapabilities {
        RunnerCapabilities {
            workspace_writes_only: cfg!(target_os = "macos"),
            host_reads: true,
            network: false,
        }
    }

    fn prepare(&self, request: CommandRequest<'_>) -> Result<PreparedCommand> {
        #[cfg(target_os = "macos")]
        {
            // Seatbelt requires enough host reads to load the shell, developer
            // toolchains, and dynamic libraries. Persistent writes remain
            // confined to the workspace; TMPDIR is allowed as scratch space.
            const PROFILE: &str = r#"(version 1)
(deny default)
(allow process*)
(allow sysctl-read)
(allow mach-lookup)
(allow file-read*)
(allow file-write*
    (subpath (param "WORKSPACE"))
    (subpath (param "TMPDIR")))"#;
            let temporary = std::env::var_os("TMPDIR").unwrap_or_else(|| "/tmp".into());
            let mut command = Command::new("/usr/bin/sandbox-exec");
            command
                .arg("-p")
                .arg(PROFILE)
                .arg("-D")
                .arg(format!("WORKSPACE={}", request.workspace.display()))
                .arg("-D")
                .arg(format!("TMPDIR={}", Path::new(&temporary).display()))
                .arg("sh")
                .arg("-c")
                .arg(request.command)
                .current_dir(request.workspace);
            Ok(PreparedCommand {
                command,
                stdin: None,
            })
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = request;
            anyhow::bail!(
                "no native workspace runner is available on this platform; request host execution for this command or configure [tools.sandbox_runner]"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_capabilities_do_not_claim_read_secrecy() {
        let capabilities = NativeRunner.capabilities();
        assert!(capabilities.host_reads);
        assert!(!capabilities.network);
        assert_eq!(
            capabilities.workspace_writes_only,
            cfg!(target_os = "macos")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_runner_uses_seatbelt_without_external_configuration() {
        let workspace = tempfile::tempdir().unwrap();
        let prepared = NativeRunner
            .prepare(CommandRequest {
                workspace: workspace.path(),
                command: "cargo test",
            })
            .unwrap();
        let debug = format!("{:?}", prepared.command);
        assert!(debug.contains("/usr/bin/sandbox-exec"));
        assert!(debug.contains("WORKSPACE="));
        assert!(debug.contains("cargo test"));
        assert!(prepared.stdin.is_none());
    }
}
