use std::time::Duration;

use super::*;
use crate::mcp::{McpServerError, McpTransport, ValueSource};

const SENTINEL: &str = "PROJECT-MCP-SECRET";

fn read(contents: &str) -> McpProjectConfig {
    read_bytes(contents.as_bytes())
}

fn read_bytes(contents: &[u8]) -> McpProjectConfig {
    let workspace = tempfile::tempdir().expect("workspace");
    std::fs::write(workspace.path().join(PROJECT_FILE), contents).expect("write project file");
    McpProjectConfig::read(workspace.path(), &McpConfig::default())
}

fn failure<'a>(project: &'a McpProjectConfig, name: &str) -> &'a McpServerError {
    project
        .failures()
        .iter()
        .find(|failure| failure.server() == name)
        .expect("server failure")
        .reason()
}

#[test]
fn a_missing_file_or_missing_mcp_servers_has_no_failure() {
    let workspace = tempfile::tempdir().expect("workspace");
    assert_eq!(
        McpProjectConfig::read(workspace.path(), &McpConfig::default()),
        McpProjectConfig::default()
    );
    for contents in ["{}", r#"{"other":1}"#] {
        assert_eq!(read(contents), McpProjectConfig::default(), "{contents}");
    }
}

#[test]
fn only_the_workspace_root_file_is_read() {
    let root = tempfile::tempdir().expect("workspace root");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("child")).expect("workspace and child");
    std::fs::write(
        root.path().join(PROJECT_FILE),
        r#"{"mcpServers":{"parent":{"command":"run"}}}"#,
    )
    .expect("parent project file");
    std::fs::write(
        workspace.join("child").join(PROJECT_FILE),
        r#"{"mcpServers":{"child":{"command":"run"}}}"#,
    )
    .expect("child project file");
    assert_eq!(
        McpProjectConfig::read(&workspace, &McpConfig::default()),
        McpProjectConfig::default()
    );
}

#[test]
fn explicit_project_transport_names_are_accepted() {
    for (name, entry) in [
        ("stdio", r#"{"type":"stdio","command":"run"}"#),
        (
            "http",
            r#"{"type":"http","url":"https://example.test/mcp"}"#,
        ),
        (
            "streamable-http",
            r#"{"type":"streamable-http","url":"https://example.test/mcp"}"#,
        ),
    ] {
        let project = read(&format!(r#"{{"mcpServers":{{"server":{entry}}}}}"#));
        assert_eq!(project.failures(), [], "{name}");
        assert_eq!(project.servers().len(), 1, "{name}");
        assert_eq!(
            project.servers()[0].transport().kind().to_string(),
            if name == "stdio" { "stdio" } else { "http" }
        );
    }
}

#[test]
fn file_shape_errors_are_single_failures() {
    for (contents, message) in [
        ("not json", "is not valid JSON"),
        ("[]", "must have an object at its root"),
        (
            r#"{"mcpServers":null}"#,
            "must have an object in `mcpServers`",
        ),
    ] {
        let project = read(contents);
        assert!(project.servers().is_empty());
        assert_eq!(project.failures().len(), 1, "{contents}");
        assert!(format!("{}", project.failures()[0]).contains(message));
    }
    let invalid_utf8 = read_bytes(b"{\xff}");
    assert_eq!(invalid_utf8.failures().len(), 1);
    assert!(invalid_utf8.failures()[0].to_string().contains("not UTF-8"));
}

#[test]
fn a_whole_file_failure_names_the_file_without_calling_it_a_server() {
    let project = read("[]");
    let failure = project.failures()[0].to_string();
    assert_eq!(failure, "project .mcp.json must have an object at its root");
    assert!(!failure.contains("MCP server"));
    assert_eq!(failure.matches(".mcp.json").count(), 1);
}

#[test]
fn trust_candidates_exclude_disabled_entries_config_collisions_and_disabled_mcp() {
    let project = read(
        r#"{"mcpServers":{
            "docs":{"command":"run"},
            "disabled":{"command":"run","enabled":false},
            "used":{"command":"run"}
        }}"#,
    );
    let config: McpConfig =
        toml::from_str("[servers.used]\ntransport = \"stdio\"\ncommand = \"run\"\n")
            .expect("global MCP config");
    assert_eq!(
        project
            .trust_candidates(&config)
            .map(|server| server.key().as_str())
            .collect::<Vec<_>>(),
        ["docs"]
    );

    let disabled: McpConfig = toml::from_str(
        "enabled = false\n[servers.used]\ntransport = \"stdio\"\ncommand = \"run\"\n",
    )
    .expect("disabled global MCP config");
    assert_eq!(project.trust_candidates(&disabled).count(), 0);
}

#[test]
fn one_bad_entry_does_not_remove_good_siblings() {
    let project = read(
        r#"{
            "mcpServers": {
                "z_http": {"url":"https://example.test/mcp","headers":{"Authorization":"Bearer ${env:TOKEN}"}},
                "bad": {"type":"sse","command":"run"},
                "a_stdio": {"command":"serve","args":["-y"],"env":{"TOKEN":"${env:TOKEN}"}}
            }
        }"#,
    );
    assert_eq!(
        project
            .servers()
            .iter()
            .map(|server| server.key().as_str())
            .collect::<Vec<_>>(),
        ["a_stdio", "z_http"]
    );
    assert_eq!(project.failures().len(), 1);
    assert_eq!(project.failures()[0].server(), "bad");
    let McpTransport::Stdio(stdio) = project.servers()[0].transport() else {
        panic!("stdio transport expected");
    };
    assert!(matches!(stdio.env()["TOKEN"], ValueSource::Env(_)));
    let McpTransport::StreamHttp(http) = project.servers()[1].transport() else {
        panic!("http transport expected");
    };
    assert!(matches!(
        http.headers()["authorization"],
        ValueSource::Template(_)
    ));
}

#[test]
fn project_fields_transport_inference_and_shared_validation_are_checked_per_entry() {
    let cases = [
        (
            "sse",
            r#"{"type":"sse","command":"run"}"#,
            "unsupported transport",
        ),
        (
            "unknown_type",
            r#"{"type":"ftp","command":"run"}"#,
            "unsupported transport",
        ),
        (
            "ambiguous",
            r#"{"command":"run","url":"https://example.test"}"#,
            "exactly one",
        ),
        ("missing", r#"{"args":["x"]}"#, "exactly one"),
        ("entry_not_object", "null", "not a table"),
        (
            "unknown_key",
            r#"{"command":"run","extra":"value"}"#,
            "unknown key `extra`",
        ),
        (
            "wrong_command",
            r#"{"command":7}"#,
            "`command` has the wrong type",
        ),
        (
            "wrong_type",
            r#"{"type":7,"command":"run"}"#,
            "`type` has the wrong type",
        ),
        (
            "wrong_args",
            r#"{"command":"run","args":"x"}"#,
            "`args` has the wrong type",
        ),
        (
            "wrong_env",
            r#"{"command":"run","env":[]}"#,
            "`env` has the wrong type",
        ),
        (
            "wrong_enabled",
            r#"{"command":"run","enabled":"yes"}"#,
            "`enabled` has the wrong type",
        ),
        (
            "wrong_tools",
            r#"{"command":"run","enabled_tools":"read"}"#,
            "`enabled_tools` has the wrong type",
        ),
        (
            "empty_command",
            r#"{"command":""}"#,
            "`command` must not be empty",
        ),
        (
            "nul_command",
            r#"{"command":"run\u0000"}"#,
            "`command` contains a NUL",
        ),
        (
            "nul_argument",
            r#"{"command":"run","args":["x\u0000"]}"#,
            "`args` contains a NUL",
        ),
        (
            "nul_env",
            r#"{"command":"run","env":{"TOKEN":"x\u0000"}}"#,
            "`env` contains a NUL",
        ),
        (
            "nul_url",
            r#"{"url":"https://example.test/\u0000"}"#,
            "`url` contains a NUL",
        ),
        (
            "nul_header",
            r#"{"url":"https://example.test/mcp","headers":{"X-Token":"x\u0000"}}"#,
            "contains characters that a header cannot hold",
        ),
        (
            "zero_startup",
            r#"{"command":"run","startup_timeout_secs":0}"#,
            "`startup_timeout_secs` must be at least 1",
        ),
        (
            "zero_tool",
            r#"{"command":"run","tool_timeout_secs":0}"#,
            "`tool_timeout_secs` must be at least 1",
        ),
        (
            "bad_env",
            r#"{"command":"run","env":{"BAD=NAME":"x"}}"#,
            "invalid variable name",
        ),
        (
            "bad_http",
            r#"{"url":"ftp://example.test/mcp"}"#,
            "http://` or `https://`",
        ),
        (
            "wrong_headers",
            r#"{"url":"https://example.test/mcp","headers":[]}"#,
            "`headers` has the wrong type",
        ),
        (
            "reserved",
            r#"{"url":"https://example.test/mcp","headers":{"MCP-Session-Id":"x"}}"#,
            "set by the protocol",
        ),
        (
            "unencrypted",
            r#"{"url":"http://example.test/mcp","headers":{"Authorization":"token"}}"#,
            "sent unencrypted",
        ),
        (
            "wrong_transport_fields",
            r#"{"type":"stdio","url":"https://example.test/mcp"}"#,
            "cannot be used with the `stdio` transport",
        ),
        (
            "bad_json_header",
            r#"{"url":"https://example.test/mcp","headers":{"Authorization":"Bearer ${env:KEY"}}"#,
            "is not expanded",
        ),
    ];
    let mut entries = String::from("{\"mcpServers\":{");
    for (index, (name, entry, _)) in cases.iter().enumerate() {
        if index > 0 {
            entries.push(',');
        }
        entries.push_str(&format!("\"{name}\":{entry}"));
    }
    entries.push_str("}}");
    let project = read(&entries);
    assert!(project.servers().is_empty());
    assert_eq!(project.failures().len(), cases.len());
    for (name, _, message) in cases {
        assert!(
            failure(&project, name).to_string().contains(message),
            "{name}: {}",
            failure(&project, name)
        );
    }
}

#[test]
fn project_reference_rules_are_stricter_than_config_toml() {
    for (name, field) in [
        ("command", r#""command":"${env:COMMAND}""#),
        ("argument", r#""command":"run","args":["${env:ARG}"]"#),
        ("url", r#""url":"https://${env:HOST}/mcp""#),
        (
            "env_partial",
            r#""command":"run","env":{"TOKEN":"Bearer ${env:TOKEN}"}"#,
        ),
        (
            "env_shell",
            r#""command":"run","env":{"TOKEN":"${TOKEN:-fallback}"}"#,
        ),
        (
            "header_shell",
            r#""url":"https://example.test/mcp","headers":{"Authorization":"${TOKEN:-fallback}"}"#,
        ),
    ] {
        let project = read(&format!(r#"{{"mcpServers":{{"{name}":{{{field}}}}}}}"#));
        assert_eq!(project.failures().len(), 1, "{name}");
        assert!(
            project.failures()[0]
                .reason()
                .to_string()
                .contains("`${` in"),
            "{name}: {}",
            project.failures()[0]
        );
        assert!(
            project.failures()[0]
                .reason()
                .to_string()
                .contains("`${env:NAME}`")
        );
    }
    let project = read(
        r#"{"mcpServers":{"good":{"command":"run","env":{"TOKEN":"${env:TOKEN}"},"args":["plain"]}}}"#,
    );
    assert!(project.failures().is_empty());
    let McpTransport::Stdio(stdio) = project.servers()[0].transport() else {
        panic!("stdio transport expected");
    };
    assert!(matches!(stdio.env()["TOKEN"], ValueSource::Env(_)));
}

#[test]
fn defaults_come_from_the_mcp_configuration() {
    let mut defaults = McpConfig::default();
    defaults.startup_timeout_secs = 21;
    defaults.tool_timeout_secs = 87;
    let workspace = tempfile::tempdir().expect("workspace");
    std::fs::write(
        workspace.path().join(PROJECT_FILE),
        r#"{"mcpServers":{"docs":{"command":"serve"}}}"#,
    )
    .expect("write project file");
    let project = McpProjectConfig::read(workspace.path(), &defaults);
    let server = &project.servers()[0];
    assert_eq!(server.startup_timeout(), Duration::from_secs(21));
    assert_eq!(server.tool_timeout(), Duration::from_secs(87));
}

#[test]
fn configured_header_names_are_preserved_for_approval_and_fingerprints() {
    let upper = read(
        r#"{"mcpServers":{"search":{"url":"https://example.test/mcp","headers":{"X-Mode":"fast"}}}}"#,
    );
    let lower = read(
        r#"{"mcpServers":{"search":{"url":"https://example.test/mcp","headers":{"x-mode":"fast"}}}}"#,
    );
    let McpTransport::StreamHttp(http) = upper.servers()[0].transport() else {
        panic!("http transport expected");
    };
    assert_eq!(http.headers().keys().collect::<Vec<_>>(), ["x-mode"]);
    assert_eq!(
        http.configured_headers().keys().collect::<Vec<_>>(),
        ["X-Mode"]
    );
    assert_ne!(
        upper.servers()[0].trust_fingerprint().unwrap(),
        lower.servers()[0].trust_fingerprint().unwrap()
    );
}

#[test]
fn a_secret_in_a_bad_entry_is_absent_from_errors_and_debug_output() {
    let project = read(&format!(
        r#"{{"mcpServers":{{"bad":{{"type":"sse","command":"{SENTINEL}","args":["{SENTINEL}"],"env":{{"TOKEN":"{SENTINEL}"}}}}}}}}"#
    ));
    let shown = format!("{:?} {}", project, project.failures()[0]);
    assert!(!shown.contains(SENTINEL), "{shown}");
}

#[test]
fn a_folder_is_not_a_project_file_and_a_file_over_the_limit_is_rejected() {
    let workspace = tempfile::tempdir().expect("workspace");
    std::fs::create_dir(workspace.path().join(PROJECT_FILE)).expect("project folder");
    let project = McpProjectConfig::read(workspace.path(), &McpConfig::default());
    assert_eq!(project.failures().len(), 1);
    assert!(
        project.failures()[0]
            .to_string()
            .contains("not a regular file")
    );

    std::fs::remove_dir(workspace.path().join(PROJECT_FILE)).expect("remove folder");
    std::fs::write(
        workspace.path().join(PROJECT_FILE),
        vec![b' '; MAX_PROJECT_FILE_BYTES + 1],
    )
    .expect("write oversized project file");
    let project = McpProjectConfig::read(workspace.path(), &McpConfig::default());
    assert_eq!(project.failures().len(), 1);
    assert!(
        project.failures()[0]
            .to_string()
            .contains("larger than 1 MiB")
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_project_file_is_one_safe_failure() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = tempfile::tempdir().expect("workspace");
    let path = workspace.path().join(PROJECT_FILE);
    std::fs::write(&path, r#"{"mcpServers":{"bad":{"command":"run"}}}"#)
        .expect("write project file");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
        .expect("remove read permission");
    let project = McpProjectConfig::read(workspace.path(), &McpConfig::default());
    assert!(project.servers().is_empty());
    assert_eq!(project.failures().len(), 1);
    assert!(
        project.failures()[0]
            .to_string()
            .contains("could not be read")
    );
}

#[cfg(unix)]
#[test]
fn fifo_and_symlink_project_files_are_refused_without_waiting() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().expect("workspace");
    let fifo = workspace.path().join(PROJECT_FILE);
    let name = CString::new(fifo.as_os_str().as_bytes()).expect("fifo path");
    // SAFETY: the temporary path is NUL-free and mkfifo only creates the test fixture.
    let created = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(created, 0);
    let project = McpProjectConfig::read(workspace.path(), &McpConfig::default());
    assert_eq!(project.failures().len(), 1);
    std::fs::remove_file(&fifo).expect("remove fifo");

    let target = workspace.path().join("target.json");
    std::fs::write(&target, r#"{"mcpServers":{"bad":{"command":"run"}}}"#).expect("write target");
    symlink(&target, &fifo).expect("link project file");
    let project = McpProjectConfig::read(workspace.path(), &McpConfig::default());
    assert_eq!(project.failures().len(), 1);
    assert!(project.servers().is_empty());
}
