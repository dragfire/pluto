/// Resolves once the user interrupts the process, if it runs MCP servers.
///
/// SIGINT then has to end the process in an orderly way, or nothing would stop
/// the servers. Without servers this never resolves and leaves the signal to
/// its default.
pub(super) async fn interrupted(runs_mcp_servers: bool) {
    if runs_mcp_servers {
        match tokio::signal::ctrl_c().await {
            Ok(()) => return,
            Err(error) => tracing::warn!(%error, "an interrupt will not stop the MCP servers"),
        }
    }
    std::future::pending().await
}
