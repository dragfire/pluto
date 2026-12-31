pub mod access;
pub mod agent;
mod bounded_file;
pub mod config;
pub(crate) mod context;
pub mod credentials;
pub mod history;
pub mod identity;
pub mod instructions;
#[cfg(test)]
mod log_capture;
mod markup;
pub mod mcp;
#[cfg(all(test, unix))]
#[path = "../tests/support/mcp_fixture.rs"]
pub mod mcp_fixture;
#[cfg(all(test, unix))]
#[path = "../tests/support/mcp_http.rs"]
pub mod mcp_http;
// The fixture is shared with other crates and names this one as they do.
#[cfg(all(test, unix))]
extern crate self as pluto_engine;
pub mod models;
pub mod persist;
pub(crate) mod pinned;
pub mod providers;
pub mod registry;
pub mod runtime;
pub mod skills;
mod store;
pub mod toml_diagnostic;
pub mod tools;
pub mod visible;
