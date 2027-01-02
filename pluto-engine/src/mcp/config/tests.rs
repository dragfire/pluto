use std::ffi::OsString;

use super::*;
use crate::config::{ConfigError, EngineConfig};
use crate::log_capture::capture;
use crate::mcp::{McpServerError, McpServerSet, merge_sources};

/// Used in no other test: a captured log also holds what runs beside it.
const SENTINEL: &str = "CONFIG-SENTINEL";
const CLIENT_SENTINEL: &str = "CLIENT-MCP-SECRET";

fn load(body: &str) -> Result<McpConfig, ConfigError> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, body).unwrap();
    EngineConfig::load(&path).map(|config| config.mcp)
}

#[test]
fn tool_loading_defaults_to_auto_and_rejects_unknown_values() {
    assert_eq!(McpConfig::default().tool_loading, McpToolLoading::Auto);
    for (value, expected) in [
        ("auto", McpToolLoading::Auto),
        ("direct", McpToolLoading::Direct),
        ("on_demand", McpToolLoading::OnDemand),
    ] {
        let config: McpConfig = toml::from_str(&format!("tool_loading = \"{value}\"")).unwrap();
        assert_eq!(config.tool_loading, expected);
    }
    let error = toml::from_str::<McpConfig>("tool_loading = \"sometimes\"").unwrap_err();
    assert!(error.to_string().contains("unknown variant"), "{error}");
}

/// The only server of a file with this entry.
fn server(entry: &str) -> Result<McpServerConfig, McpConfigError> {
    server_named("one", entry)
}

fn server_named(name: &str, entry: &str) -> Result<McpServerConfig, McpConfigError> {
    let (mut servers, mut failures) = load(&format!("[mcp.servers.{name}]\n{entry}"))
        .unwrap()
        .servers();
    match (servers.pop(), failures.pop()) {
        (Some(server), None) => Ok(server),
        (None, Some(failure)) => match failure.reason() {
            McpServerError::Config(reason) => Err(reason.clone()),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

fn literal_stdio(
    config: &McpConfig,
    name: &str,
    command: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<McpServerConfig, McpConfigError> {
    config.server_from_literal(McpLiteralServer::stdio(
        name,
        command,
        args.iter().map(|value| (*value).to_string()).collect(),
        env.iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect(),
    ))
}

fn literal_http(
    config: &McpConfig,
    name: &str,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<McpServerConfig, McpConfigError> {
    config.server_from_literal(McpLiteralServer::stream_http(
        name,
        url,
        headers
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect(),
    ))
}

fn assert_client_failure(
    result: Result<McpServerConfig, McpConfigError>,
    expected: fn(&McpConfigError) -> bool,
) {
    let Err(error) = result else {
        panic!("the literal input should be refused");
    };
    assert!(expected(&error), "{error:?}");
    let failure = McpServerFailure::new_for_key(
        "docs",
        "docs".parse().unwrap(),
        [McpServerSource::AcpSession],
        error.clone(),
    );
    let shown = format!("{error} {error:?} {failure} {failure:?}");
    assert!(!shown.contains(CLIENT_SENTINEL), "{shown}");
}

#[test]
fn an_empty_table_and_no_table_are_the_defaults() {
    let defaults = McpConfig::default();
    assert!(defaults.enabled);
    assert_eq!(defaults.tool_timeout_secs, 120);
    assert_eq!(defaults.startup_timeout_secs, 15);
    assert_eq!(defaults.servers(), (vec![], vec![]));
    for body in ["", "[mcp]\n", "[mcp.servers]\n"] {
        assert_eq!(load(body).unwrap(), defaults, "{body}");
    }
}

#[test]
fn a_minimal_stdio_server_gets_the_defaults() {
    let server = server("transport = \"stdio\"\ncommand = \"run\"\n").unwrap();
    assert_eq!(server.key().as_str(), "one");
    assert!(server.enabled());
    assert_eq!(server.enabled_tools(), None);
    assert_eq!(server.startup_timeout(), Duration::from_secs(15));
    assert_eq!(server.tool_timeout(), Duration::from_secs(120));
    let McpTransport::Stdio(stdio) = server.transport() else {
        panic!("{server:?}");
    };
    assert_eq!(stdio.command(), "run");
    assert!(stdio.args().is_empty());
    assert!(stdio.env().is_empty());
}

#[test]
fn every_key_of_a_stdio_server_is_read() {
    let server = server(
        r#"
        transport = "stdio"
        command = "run"
        args = ["-y", "${env:ARG}"]
        env = { TOKEN = "${env:MY_TOKEN}", MODE = "x${env:MY_TOKEN}" }
        enabled = false
        enabled_tools = ["b", "a", "b"]
        startup_timeout_secs = 3
        tool_timeout_secs = 4
        "#,
    )
    .unwrap();
    assert!(!server.enabled());
    let enabled: Vec<_> = server.enabled_tools().unwrap().iter().collect();
    assert_eq!(enabled, ["a", "b"]);
    assert_eq!(server.startup_timeout(), Duration::from_secs(3));
    assert_eq!(server.tool_timeout(), Duration::from_secs(4));
    let McpTransport::Stdio(stdio) = server.transport() else {
        panic!("{server:?}");
    };
    let args: Vec<_> = stdio.args().iter().map(SecretString::expose).collect();
    assert_eq!(args, ["-y", "${env:ARG}"]);
    assert!(matches!(&stdio.env()["TOKEN"], ValueSource::Env(var) if var.as_str() == "MY_TOKEN"));
    assert_eq!(
        stdio.env()["MODE"],
        ValueSource::Literal("x${env:MY_TOKEN}".into())
    );
}

#[test]
fn literal_server_values_are_not_read_as_config_references() {
    let reference = "${env:PLUTO_LITERAL_TEST_SECRET}";
    let stdio = literal_stdio(
        &McpConfig::default(),
        "docs",
        "npx",
        &[reference],
        &[("TOKEN", reference)],
    )
    .unwrap();
    assert!(stdio.enabled());
    assert_eq!(stdio.enabled_tools(), None);
    assert_eq!(stdio.startup_timeout(), Duration::from_secs(15));
    assert_eq!(stdio.tool_timeout(), Duration::from_secs(120));
    let McpTransport::Stdio(stdio_transport) = stdio.transport() else {
        panic!("{stdio:?}");
    };
    assert_eq!(stdio_transport.args()[0].expose(), reference);
    assert_eq!(
        stdio_transport.env()["TOKEN"],
        ValueSource::Literal(reference.into())
    );

    let url = format!("https://{CLIENT_SENTINEL}.example/mcp?token={reference}");
    let http = literal_http(
        &McpConfig::default(),
        "remote",
        &url,
        &[("Authorization", reference)],
    )
    .unwrap();
    let McpTransport::StreamHttp(http_transport) = http.transport() else {
        panic!("{http:?}");
    };
    assert_eq!(http_transport.url.configured, url);
    assert_eq!(
        http_transport.headers()["authorization"],
        ValueSource::Literal(reference.into())
    );

    let debug = format!("{stdio:?} {http:?}");
    assert!(!debug.contains(reference), "{debug}");
    assert!(!debug.contains(CLIENT_SENTINEL), "{debug}");
}

#[test]
fn literal_servers_use_the_mcp_section_timeouts() {
    let config: McpConfig =
        toml::from_str("startup_timeout_secs = 23\ntool_timeout_secs = 41\n").unwrap();
    let server = literal_stdio(&config, "docs", "npx", &[], &[]).unwrap();
    assert_eq!(server.startup_timeout(), Duration::from_secs(23));
    assert_eq!(server.tool_timeout(), Duration::from_secs(41));
}

#[test]
fn literal_servers_apply_the_shared_validation_rules_without_showing_values() {
    use McpConfigError as E;

    let invalid_stdio = [
        literal_stdio(&McpConfig::default(), "docs", "run\0secret", &[], &[]),
        literal_stdio(
            &McpConfig::default(),
            "docs",
            "run",
            &["secret\0value"],
            &[],
        ),
        literal_stdio(
            &McpConfig::default(),
            "docs",
            "run",
            &[],
            &[("TOKEN", "secret\0value")],
        ),
    ];
    assert!(matches!(invalid_stdio[0], Err(E::Nul("command"))));
    assert!(matches!(invalid_stdio[1], Err(E::Nul("args"))));
    assert!(matches!(invalid_stdio[2], Err(E::Nul("env"))));
    assert!(matches!(
        literal_stdio(&McpConfig::default(), "docs", "bin/run", &[], &[]),
        Err(E::RelativeCommandPath)
    ));
    assert!(matches!(
        literal_stdio(&McpConfig::default(), "docs", "run", &[], &[("", "value")]),
        Err(E::InvalidEnvName)
    ));
    assert!(matches!(
        literal_stdio(
            &McpConfig::default(),
            "docs",
            "run",
            &[],
            &[("A=B", "value")]
        ),
        Err(E::InvalidEnvName)
    ));
    assert!(matches!(
        literal_stdio(
            &McpConfig::default(),
            "docs",
            "run",
            &[],
            &[("TOKEN", "first"), ("TOKEN", "second")]
        ),
        Err(E::DuplicateEnvName)
    ));

    assert!(matches!(
        literal_http(
            &McpConfig::default(),
            "remote",
            "ftp://example.com/mcp",
            &[]
        ),
        Err(E::UnsupportedUrlScheme)
    ));
    assert!(matches!(
        literal_http(&McpConfig::default(), "remote", "not a url", &[]),
        Err(E::InvalidUrl)
    ));
    assert!(matches!(
        literal_http(
            &McpConfig::default(),
            "remote",
            "http://example.com/mcp",
            &[("Authorization", "secret-value")]
        ),
        Err(E::Unencrypted)
    ));
    assert!(
        literal_http(
            &McpConfig::default(),
            "remote",
            "http://127.0.0.1/mcp",
            &[("Authorization", "secret-value")]
        )
        .is_ok()
    );
    assert!(matches!(
        literal_http(
            &McpConfig::default(),
            "remote",
            "https://example.com/mcp",
            &[("MCP-SESSION-ID", "secret-value")]
        ),
        Err(E::ReservedHeader("mcp-session-id"))
    ));
    assert!(matches!(
        literal_http(
            &McpConfig::default(),
            "remote",
            "https://example.com/mcp",
            &[("X-Token", "first"), ("x-token", "second")]
        ),
        Err(E::DuplicateHeader(_))
    ));
    assert!(matches!(
        literal_http(
            &McpConfig::default(),
            "remote",
            "https://example.com/mcp",
            &[("X-Token", "bad\nvalue")]
        ),
        Err(E::InvalidHeaderValue(_))
    ));

    let failure = McpServerFailure::new_for_key(
        "docs",
        "docs".parse().unwrap(),
        [McpServerSource::AcpSession],
        E::Nul("env"),
    );
    let shown = format!("{failure} {failure:?}");
    assert!(!shown.contains("secret"), "{shown}");
}

#[test]
fn client_failure_debug_and_report_hide_values_for_each_shared_check() {
    use McpConfigError as E;

    let input = McpLiteralServer::stdio(
        "docs",
        CLIENT_SENTINEL,
        vec![CLIENT_SENTINEL.to_string()],
        vec![("TOKEN".to_string(), CLIENT_SENTINEL.to_string())],
    );
    assert!(!format!("{input:?}").contains(CLIENT_SENTINEL));

    assert_client_failure(
        literal_stdio(
            &McpConfig::default(),
            "docs",
            "run",
            &[],
            &[("A\0B", CLIENT_SENTINEL)],
        ),
        |error| matches!(error, E::InvalidEnvName),
    );
    assert_client_failure(
        literal_http(
            &McpConfig::default(),
            "remote",
            &format!("https://example.com/mcp?token={CLIENT_SENTINEL}\0"),
            &[],
        ),
        |error| matches!(error, E::Nul("url")),
    );
    assert_client_failure(
        literal_http(
            &McpConfig::default(),
            "remote",
            "https://example.com/mcp",
            &[("X Token", CLIENT_SENTINEL)],
        ),
        |error| matches!(error, E::InvalidHeaderName),
    );
    assert_client_failure(
        literal_http(
            &McpConfig::default(),
            "remote",
            "https://example.com/mcp",
            &[("X-Token", &format!("{CLIENT_SENTINEL}\0value"))],
        ),
        |error| matches!(error, E::InvalidHeaderValue(_)),
    );
    assert_client_failure(
        literal_http(
            &McpConfig::default(),
            "remote",
            "https://example.com/mcp",
            &[("X-Token", CLIENT_SENTINEL), ("x-token", CLIENT_SENTINEL)],
        ),
        |error| matches!(error, E::DuplicateHeader(_)),
    );
}

#[test]
fn both_names_of_the_http_transport_are_the_same() {
    for name in ["http", "streamable-http"] {
        let server = server(&format!(
            r#"
            transport = "{name}"
            url = "https://example.com/mcp"
            headers = {{ Authorization = "${{env:MY_TOKEN}}", X-Mode = "fast" }}
            "#
        ))
        .unwrap();
        let McpTransport::StreamHttp(http) = server.transport() else {
            panic!("{server:?}");
        };
        assert_eq!(http.url().expose(), "https://example.com/mcp");
        let names: Vec<_> = http.headers().keys().collect();
        assert_eq!(names, ["authorization", "x-mode"]);
        assert!(matches!(
            &http.headers()["authorization"],
            ValueSource::Env(var) if var.as_str() == "MY_TOKEN"
        ));
    }
}

#[test]
fn the_timeouts_of_the_section_apply_to_servers_without_their_own() {
    let config = load(
        r#"
        [mcp]
        startup_timeout_secs = 7
        tool_timeout_secs = 8
        [mcp.servers.a]
        transport = "stdio"
        command = "run"
        [mcp.servers.b]
        transport = "stdio"
        command = "run"
        tool_timeout_secs = 9
        "#,
    )
    .unwrap();
    let timeouts: Vec<_> = config
        .servers()
        .0
        .iter()
        .map(|server| {
            (
                server.startup_timeout().as_secs(),
                server.tool_timeout().as_secs(),
            )
        })
        .collect();
    assert_eq!(timeouts, [(7, 8), (7, 9)]);
}

#[test]
fn every_unusable_entry_has_its_own_reason() {
    use McpConfigError as E;
    let not_for = |key, transport| E::NotForTransport { key, transport };
    let stdio = "transport = \"stdio\"\ncommand = \"run\"\n";
    let http = "transport = \"http\"\nurl = \"https://example.com\"\n";
    for (base, extra, expected) in [
        ("", "command = \"run\"", E::Missing("transport")),
        ("", "transport = \"sse\"", E::UnknownTransport),
        ("", "transport = \"Stdio\"", E::UnknownTransport),
        ("", "transport = \"\"", E::UnknownTransport),
        ("", "transport = 3", E::WrongType("transport")),
        ("", "transport = \"stdio\"", E::Missing("command")),
        (
            "",
            "transport = \"stdio\"\ncommand = \"\"",
            E::Empty("command"),
        ),
        (
            "",
            "transport = \"stdio\"\ncommand = \"a\\u0000b\"",
            E::Nul("command"),
        ),
        (stdio, "args = \"-y\"", E::WrongType("args")),
        (stdio, "args = [1]", E::WrongType("args")),
        (stdio, "args = [\"a\\u0000b\"]", E::Nul("args")),
        (stdio, "env = { A = 1 }", E::WrongType("env")),
        (stdio, "env = { A = \"a\\u0000b\" }", E::Nul("env")),
        (stdio, "env = { \"\" = \"x\" }", E::InvalidEnvName),
        (stdio, "env = { \"A=B\" = \"x\" }", E::InvalidEnvName),
        (stdio, "env = { \"A\\u0000\" = \"x\" }", E::InvalidEnvName),
        (stdio, "enabled = \"yes\"", E::WrongType("enabled")),
        (stdio, "enabled_tools = [1]", E::WrongType("enabled_tools")),
        (
            stdio,
            "startup_timeout_secs = 0",
            E::ZeroTimeout("startup_timeout_secs"),
        ),
        (
            stdio,
            "tool_timeout_secs = 0",
            E::ZeroTimeout("tool_timeout_secs"),
        ),
        (
            stdio,
            "tool_timeout_secs = -1",
            E::WrongType("tool_timeout_secs"),
        ),
        (
            stdio,
            "startup_timeout_secs = 1.5",
            E::WrongType("startup_timeout_secs"),
        ),
        (stdio, "cwd = \"/\"", E::UnknownKey("cwd".into())),
        (stdio, "zz = 1\naa = 1", E::UnknownKey("aa".into())),
        (
            stdio,
            "\"a\\u202eb\" = 1",
            E::UnknownKey("a\\u{202e}b".into()),
        ),
        (
            stdio,
            "url = \"https://example.com\"",
            not_for("url", McpTransportKind::Stdio),
        ),
        (
            stdio,
            "headers = { A = \"x\" }",
            not_for("headers", McpTransportKind::Stdio),
        ),
        (
            http,
            "command = \"run\"",
            not_for("command", McpTransportKind::StreamHttp),
        ),
        (
            http,
            "args = [\"-y\"]",
            not_for("args", McpTransportKind::StreamHttp),
        ),
        (
            http,
            "env = { A = \"x\" }",
            not_for("env", McpTransportKind::StreamHttp),
        ),
        ("", "transport = \"http\"", E::Missing("url")),
        (
            "",
            "transport = \"http\"\nurl = \"example.com\"",
            E::InvalidUrl,
        ),
        (
            "",
            "transport = \"http\"\nurl = \"ftp://example.com\"",
            E::UnsupportedUrlScheme,
        ),
        (
            "",
            "transport = \"http\"\nurl = \"file:///x\"",
            E::UnsupportedUrlScheme,
        ),
        (http, "headers = { \"A: b\" = \"x\" }", E::InvalidHeaderName),
        (http, "headers = { \"\" = \"x\" }", E::InvalidHeaderName),
        (
            http,
            "headers = { X-A = \"a\\nb\" }",
            E::InvalidHeaderValue("x-a".into()),
        ),
        (
            http,
            "headers = { X-A = \"${env:A}\\n${env:B}\" }",
            E::InvalidHeaderValue("x-a".into()),
        ),
        (
            http,
            "headers = { X-A = \"Bearer ${env:A\" }",
            E::InvalidReference("x-a".into()),
        ),
        (
            http,
            "headers = { X-A = \"1\", x-a = \"2\" }",
            E::DuplicateHeader("x-a".into()),
        ),
        (
            http,
            "headers = { Accept = \"x\" }",
            E::ReservedHeader("accept"),
        ),
        (
            http,
            "headers = { Last-Event-ID = \"x\" }",
            E::ReservedHeader("last-event-id"),
        ),
        (
            http,
            "headers = { MCP-Protocol-Version = \"x\" }",
            E::ReservedHeader("mcp-protocol-version"),
        ),
        (
            http,
            "headers = { Mcp-Session-Id = \"x\" }",
            E::ReservedHeader("mcp-session-id"),
        ),
    ] {
        assert_eq!(
            server(&format!("{base}{extra}\n")),
            Err(expected),
            "{extra}"
        );
    }
}

#[test]
fn a_bad_entry_fails_beside_its_valid_siblings() {
    let config = load(
        r#"
        [mcp.servers]
        "b d" = { transport = "stdio", command = "run" }
        "" = { transport = "stdio", command = "run" }
        c = 3
        a = { transport = "stdio", command = "run" }
        z = { transport = "stdio", command = "run" }
        e = { transport = "pipe" }
        "#,
    )
    .unwrap();
    let (servers, failures) = config.servers();
    let keys: Vec<_> = servers.iter().map(|server| server.key().as_str()).collect();
    assert_eq!(keys, ["a", "z"]);
    let failures: Vec<_> = failures.iter().map(ToString::to_string).collect();
    assert_eq!(failures.len(), 4);
    assert!(failures[0].starts_with("MCP server `` (config.toml): its name is not usable"));
    assert!(failures[1].starts_with("MCP server `b d` (config.toml): its name is not usable"));
    assert_eq!(
        failures[2],
        "MCP server `c` (config.toml): it is not a table"
    );
    assert_eq!(
        failures[3],
        "MCP server `e` (config.toml): unknown transport; use `stdio` or `http`"
    );
}

#[test]
fn a_name_that_is_not_usable_is_visible_and_short_in_its_failure() {
    let long = "x".repeat(1000);
    let config = load(&format!("[mcp.servers.\"a\\u202e\\n{long}\"]\n")).unwrap();
    let (_, failures) = config.servers();
    let shown = failures[0].to_string();
    assert!(shown.starts_with("MCP server `a\\u{202e}\\nxxx"), "{shown}");
    assert!(shown.len() < 400, "{shown}");
}

#[test]
fn a_problem_with_the_section_itself_fails_the_load() {
    for key in ["tool_timeout_secs", "startup_timeout_secs"] {
        let result = load(&format!("[mcp]\n{key} = 0\n"));
        assert!(
            matches!(
                result,
                Err(ConfigError::InvalidMcp { reason: McpSettingsError::ZeroTimeout(named), .. })
                    if named == key
            ),
            "{key}: {result:?}"
        );
        load(&format!("[mcp]\n{key} = 1\n")).unwrap();
    }
    for body in [
        "mcp = 3\n",
        "[mcp]\nenabled = \"yes\"\n",
        "[mcp]\ntimeout = 1\n",
        "[mcp]\nservers = 1\n",
    ] {
        let result = load(body);
        assert!(
            matches!(result, Err(ConfigError::Parse { .. })),
            "{body}: {result:?}"
        );
    }
}

#[test]
fn only_a_header_takes_a_reference_inside_other_text() {
    let text = "Bearer ${env:A}";
    let entry = "transport = \"stdio\"\ncommand = \"run\"\n";
    let entry = format!("{entry}args = [\"{text}\", \"${{env:\"]\nenv = {{ A = \"{text}\" }}\n");
    let stdio = server(&entry).unwrap();
    let McpTransport::Stdio(stdio) = stdio.transport() else {
        panic!("{stdio:?}");
    };
    assert_eq!(stdio.args()[0].expose(), text);
    assert_eq!(stdio.env()["A"], ValueSource::Literal(text.into()));

    let entry = "transport = \"http\"\nurl = \"https://example.com/${env:A}\"\n";
    let http = server(&format!("{entry}headers = {{ A = \"{text}\" }}\n")).unwrap();
    let McpTransport::StreamHttp(http) = http.transport() else {
        panic!("{http:?}");
    };
    assert_eq!(
        http.url().expose(),
        "https://example.com/$%7Benv:A%7D",
        "the URL is used as it is written"
    );
    let resolved = http.headers()["a"].resolve(|_| Some("abc".into()));
    assert_eq!(resolved.unwrap().expose(), "Bearer abc");
}

/// Every string that a user can write into an entry, once in a valid entry and
/// once in each entry that is rejected because of it.
#[test]
fn no_secret_reaches_an_error_a_log_or_debug_output() {
    let stdio = "transport = \"stdio\"\ncommand = \"run\"\n";
    let http = "transport = \"http\"\n";
    let entries = [
        format!("{stdio}args = [\"--key={SENTINEL}\"]\nenv = {{ A = \"{SENTINEL}\" }}\n"),
        format!(
            "{http}url = \"https://{SENTINEL}:{SENTINEL}@example.com/{SENTINEL}?k={SENTINEL}#{SENTINEL}\"\n\
             headers = {{ Authorization = \"{SENTINEL}\" }}\n"
        ),
        format!("transport = \"{SENTINEL}\"\n"),
        format!("transport = [\"{SENTINEL}\"]\n"),
        format!("transport = \"stdio\"\ncommand = [\"{SENTINEL}\"]\n"),
        format!("transport = \"stdio\"\ncommand = \"\\u0000{SENTINEL}\"\n"),
        format!("{stdio}args = \"{SENTINEL}\"\n"),
        format!("{stdio}args = [\"\\u0000{SENTINEL}\"]\n"),
        format!("{stdio}env = \"{SENTINEL}\"\n"),
        format!("{stdio}env = {{ A = [\"{SENTINEL}\"] }}\n"),
        format!("{stdio}env = {{ A = \"\\u0000{SENTINEL}\" }}\n"),
        format!("{stdio}env = {{ \"A={SENTINEL}\" = \"\" }}\n"),
        format!("{stdio}enabled = \"{SENTINEL}\"\n"),
        format!("{stdio}enabled_tools = \"{SENTINEL}\"\n"),
        format!("{stdio}tool_timeout_secs = \"{SENTINEL}\"\n"),
        format!("{stdio}cwd = \"{SENTINEL}\"\n"),
        format!("{stdio}url = \"{SENTINEL}\"\n"),
        format!("{stdio}headers = {{ A = \"{SENTINEL}\" }}\n"),
        format!("{http}url = \"{SENTINEL}\"\n"),
        format!("{http}url = \"https://{SENTINEL}@[bad\"\n"),
        format!("{http}url = \"ftp://{SENTINEL}@example.com\"\n"),
        format!("{http}url = \"https://a.b\"\nheaders = {{ \"A: {SENTINEL}\" = \"x\" }}\n"),
        format!("{http}url = \"https://a.b\"\nheaders = {{ A = \"\\n{SENTINEL}\" }}\n"),
        format!("{http}url = \"https://a.b\"\nheaders = {{ Accept = \"{SENTINEL}\" }}\n"),
        format!(
            "{http}url = \"https://a.b\"\nheaders = {{ A = \"{SENTINEL}\", a = \"{SENTINEL}\" }}\n"
        ),
        format!("{http}url = \"https://a.b\"\ncommand = \"{SENTINEL}\"\n"),
        format!(
            "{http}url = \"https://a.b\"\n\
             headers = {{ A = \"{SENTINEL} ${{env:B}} {SENTINEL}\" }}\n"
        ),
        format!("{http}url = \"https://a.b\"\nheaders = {{ A = \"{SENTINEL}${{env:\" }}\n"),
    ];
    let mut usable = 0;
    for entry in &entries {
        let mut shown = String::new();
        let logged = capture(|| {
            let config = load(&format!("[mcp.servers.one]\n{entry}")).unwrap();
            let (servers, failures) = config.servers();
            assert_eq!(servers.len() + failures.len(), 1, "{entry}");
            usable += servers.len();
            shown = format!("{config:?} {config:#?} {servers:?} {servers:#?} {failures:?}");
            for failure in &failures {
                shown.push_str(&failure.to_string());
            }
            for server in &servers {
                if let McpTransport::StreamHttp(http) = server.transport() {
                    shown.push_str(&http.url().to_string());
                }
            }
            let McpServerSet { servers, failures } =
                merge_sources([(McpServerSource::GlobalConfig, (servers, failures))]);
            shown.push_str(&format!("{servers:?} {failures:?}"));
        });
        assert!(!shown.contains(SENTINEL), "{entry}\n{shown}");
        assert!(!logged.contains(SENTINEL), "{entry}\n{logged}");
    }
    assert_eq!(usable, 3);

    for body in [
        format!("[mcp]\nenabled = \"{SENTINEL}\"\n"),
        format!("mcp = \"{SENTINEL}\"\n"),
        format!("[mcp]\nservers = \"{SENTINEL}\"\n"),
        format!("[mcp.servers.one]\nenv = {{ A = \"{SENTINEL}\n"),
    ] {
        let error = anyhow::Error::new(load(&body).unwrap_err());
        let shown = format!("{error} {error:#} {error:?}");
        assert!(!shown.contains(SENTINEL), "{body}\n{shown}");
    }
}

#[test]
fn a_url_hides_user_info_path_and_query_from_display_and_debug_output() {
    let server = server(
        &format!(
            "transport = \"http\"\nurl = \"https://user:{SENTINEL}@example.com:8443/{SENTINEL}/mcp?token={SENTINEL}#x\"\n"
        ),
    )
    .unwrap();
    let McpTransport::StreamHttp(http) = server.transport() else {
        panic!("{server:?}");
    };
    assert_eq!(http.url().to_string(), "https://example.com:8443");
    assert_eq!(
        format!("{:?}", http.url()),
        "ServerUrl(https://example.com:8443)"
    );
    assert!(!http.url().to_string().contains(SENTINEL));
    assert!(!format!("{:?}", http.url()).contains(SENTINEL));
}

#[test]
fn nothing_secret_is_sent_unencrypted_to_another_machine() {
    let entry = |url: &str, extra: &str| {
        server(&format!("transport = \"http\"\nurl = \"{url}\"\n{extra}\n"))
    };
    let headers = "headers = { X-Key = \"${env:KEY}\" }";
    for url in [
        "http://example.com/mcp",
        "http://10.0.0.1/mcp",
        "http://0.0.0.0/mcp",
        "http://[::ffff:10.0.0.1]/mcp",
        "http://localhost.example.com/mcp",
        "http://127.0.0.1.example.com/mcp",
    ] {
        assert_eq!(
            entry(url, headers),
            Err(McpConfigError::Unencrypted),
            "{url}"
        );
        assert!(entry(url, "").is_ok(), "{url}");
        assert!(
            entry(&url.replace("http:", "https:"), headers).is_ok(),
            "{url}"
        );
    }
    for url in ["http://user@example.com", "http://:word@example.com"] {
        assert_eq!(entry(url, ""), Err(McpConfigError::Unencrypted), "{url}");
    }
    for url in [
        "http://localhost:8080/mcp",
        "http://LOCALHOST/mcp",
        "http://127.0.0.1/mcp",
        "http://127.8.9.10/mcp",
        "http://[::1]:8080/mcp",
        "http://user:word@localhost/mcp",
    ] {
        assert!(entry(url, headers).is_ok(), "{url}");
    }
    assert_eq!(
        McpConfigError::Unencrypted.to_string(),
        "its headers or password would be sent unencrypted; use `https`, or `http` only for \
         this machine"
    );
}

#[test]
fn every_variable_that_any_entry_names_is_known() {
    let config = load(
        "[mcp]\nenabled = false\n\
         [mcp.servers.good]\ntransport = \"stdio\"\ncommand = \"run\"\n\
         args = [\"--key=${env:IN_ARGS}\"]\nenv = { A = \"${env:FIRST}-${env:SECOND}\" }\n\
         [mcp.servers.disabled]\nenabled = false\ntransport = \"stdio\"\ncommand = \"run\"\n\
         env = { A = \"${env:DISABLED}\", B = \"plain\", C = \"$HOME ${HOME}\" }\n\
         [mcp.servers.web]\ntransport = \"http\"\nurl = \"https://example.com/${env:IN_URL}\"\n\
         headers = { Authorization = \"Bearer ${env:IN_HEADERS}\" }\n\
         [mcp.servers.broken]\ntransport = \"smoke-signals\"\nenvironment = { \"${env:IN_KEY}\" = 1 }\n\
         nested = [{ deep = [\"${env:NESTED}\"] }]\nenv = { A = \"${env:BROKEN} ${env:\" }\n",
    )
    .unwrap();
    let names = config.named_variables();
    let names: Vec<_> = names.iter().map(ToString::to_string).collect();
    assert_eq!(
        names,
        [
            "BROKEN",
            "DISABLED",
            "FIRST",
            "IN_ARGS",
            "IN_HEADERS",
            "IN_KEY",
            "IN_URL",
            "NESTED",
            "SECOND"
        ]
    );
}

#[test]
fn a_variable_that_every_server_gets_is_not_hidden_from_bash() {
    let config = load(
        "[mcp.servers.a]\ntransport = \"stdio\"\ncommand = \"run\"\n\
         env = { PATH = \"/opt/bin:${env:PATH}\", H = \"${env:HOME}\", L = \"${env:LC_ALL}\", \
         S = \"${env:LC_TOKEN}\", P = \"${env:PATH_TOKEN}\" }\n",
    )
    .unwrap();
    let names = config.named_variables();
    let names: Vec<_> = names.iter().map(ToString::to_string).collect();
    assert_eq!(names, ["LC_TOKEN", "PATH_TOKEN"]);
}

#[test]
fn a_trust_fingerprint_covers_each_bound_field_and_has_a_stable_encoding() {
    let tools = BTreeSet::from(["read".to_string()]);
    let base = TrustFingerprintInput {
        version: 1,
        name: "docs",
        transport: "stdio",
        command: Some("runner"),
        args: vec!["a b"],
        env: BTreeMap::from([("TOKEN", FingerprintValue::Env("TOKEN"))]),
        url: Some("https://example.test/mcp?key=x"),
        headers: BTreeMap::from([("authorization", FingerprintValue::Literal("Bearer x"))]),
        enabled_tools: Some(&tools),
        startup_timeout_secs: 12,
        tool_timeout_secs: 34,
    };
    let fingerprint = fingerprint_input(&base).unwrap();
    assert_eq!(fingerprint.len(), 64);
    assert!(
        fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_eq!(
        fingerprint,
        "18a5e4cf90351bbbf25a7d976093ca3d7dcc38c1af9e790d3dec10df31835102"
    );

    let mut changed = base.clone();
    changed.version = 2;
    assert_ne!(fingerprint_input(&changed).unwrap(), fingerprint, "version");
    let mut changed = base.clone();
    changed.name = "other";
    assert_ne!(fingerprint_input(&changed).unwrap(), fingerprint, "name");
    let mut changed = base.clone();
    changed.transport = "http";
    assert_ne!(
        fingerprint_input(&changed).unwrap(),
        fingerprint,
        "transport"
    );
    let mut changed = base.clone();
    changed.command = Some("another-runner");
    assert_ne!(fingerprint_input(&changed).unwrap(), fingerprint, "command");
    let mut changed = base.clone();
    changed.args = vec!["a", "b"];
    assert_ne!(
        fingerprint_input(&changed).unwrap(),
        fingerprint,
        "arguments"
    );
    let mut changed = base.clone();
    changed.env = BTreeMap::from([("OTHER", FingerprintValue::Env("TOKEN"))]);
    assert_ne!(
        fingerprint_input(&changed).unwrap(),
        fingerprint,
        "environment name"
    );
    let mut changed = base.clone();
    changed.env = BTreeMap::from([("TOKEN", FingerprintValue::Literal("TOKEN"))]);
    assert_ne!(
        fingerprint_input(&changed).unwrap(),
        fingerprint,
        "environment value"
    );
    let mut changed = base.clone();
    changed.url = Some("https://example.test/mcp?key=y");
    assert_ne!(fingerprint_input(&changed).unwrap(), fingerprint, "URL");
    let mut changed = base.clone();
    changed.headers = BTreeMap::from([("x-token", FingerprintValue::Literal("Bearer x"))]);
    assert_ne!(
        fingerprint_input(&changed).unwrap(),
        fingerprint,
        "header name"
    );
    let mut changed = base.clone();
    changed.headers = BTreeMap::from([("authorization", FingerprintValue::Literal("Bearer y"))]);
    assert_ne!(
        fingerprint_input(&changed).unwrap(),
        fingerprint,
        "header value"
    );
    let other_tools = BTreeSet::from(["write".to_string()]);
    let mut changed = base.clone();
    changed.enabled_tools = Some(&other_tools);
    assert_ne!(
        fingerprint_input(&changed).unwrap(),
        fingerprint,
        "enabled tools"
    );
    let mut changed = base.clone();
    changed.startup_timeout_secs += 1;
    assert_ne!(
        fingerprint_input(&changed).unwrap(),
        fingerprint,
        "startup timeout"
    );
    let mut changed = base.clone();
    changed.tool_timeout_secs += 1;
    assert_ne!(
        fingerprint_input(&changed).unwrap(),
        fingerprint,
        "tool timeout"
    );
}

#[test]
fn trust_fingerprints_follow_each_checked_server_field() {
    let base = concat!(
        "transport = \"stdio\"\n",
        "command = \"runner\"\n",
        "args = [\"a b\"]\n",
        "env = { TOKEN = \"literal\" }\n",
        "enabled_tools = [\"read\"]\n",
        "startup_timeout_secs = 12\n",
        "tool_timeout_secs = 34\n",
    );
    let fingerprint = server(base).unwrap().trust_fingerprint().unwrap();
    for (field, changed) in [
        ("name", server_named("other", base).unwrap()),
        (
            "command",
            server(&base.replace("runner", "other-runner")).unwrap(),
        ),
        (
            "arguments",
            server(&base.replace("[\"a b\"]", "[\"a\", \"b\"]")).unwrap(),
        ),
        (
            "environment name",
            server(&base.replace("TOKEN =", "OTHER =")).unwrap(),
        ),
        (
            "environment value",
            server(&base.replace("= \"literal\"", "= \"different\"")).unwrap(),
        ),
        (
            "enabled tools",
            server(&base.replace("[\"read\"]", "[\"write\"]")).unwrap(),
        ),
        (
            "startup timeout",
            server(&base.replace("startup_timeout_secs = 12", "startup_timeout_secs = 13"))
                .unwrap(),
        ),
        (
            "tool timeout",
            server(&base.replace("tool_timeout_secs = 34", "tool_timeout_secs = 35")).unwrap(),
        ),
    ] {
        assert_ne!(changed.trust_fingerprint().unwrap(), fingerprint, "{field}");
    }

    let http = "transport = \"http\"\nurl = \"https://example.test/mcp?key=x\"\nheaders = { Authorization = \"Bearer x\" }\n";
    let http_fingerprint = server(http).unwrap().trust_fingerprint().unwrap();
    for (field, changed) in [
        (
            "transport",
            server("transport = \"stdio\"\ncommand = \"runner\"").unwrap(),
        ),
        ("URL", server(&http.replace("key=x", "key=y")).unwrap()),
        (
            "header name",
            server(&http.replace("Authorization", "X-Token")).unwrap(),
        ),
        (
            "header value",
            server(&http.replace("Bearer x", "Bearer y")).unwrap(),
        ),
    ] {
        assert_ne!(
            changed.trust_fingerprint().unwrap(),
            http_fingerprint,
            "{field}"
        );
    }
}

#[test]
fn enabled_and_the_current_value_of_a_referenced_variable_are_not_fingerprinted() {
    use crate::mcp::environment::{ServerEnvironment, UserEnvironment};

    let enabled = server(
        "transport = \"stdio\"\ncommand = \"run\"\nenv = { TOKEN = \"${env:MY_TOKEN}\" }\nenabled = true",
    )
    .unwrap();
    let disabled = server(
        "transport = \"stdio\"\ncommand = \"run\"\nenv = { TOKEN = \"${env:MY_TOKEN}\" }\nenabled = false",
    )
    .unwrap();
    assert_ne!(enabled.enabled(), disabled.enabled());
    assert_eq!(
        enabled.trust_fingerprint().unwrap(),
        disabled.trust_fingerprint().unwrap()
    );
    let McpTransport::Stdio(stdio) = enabled.transport() else {
        panic!("{enabled:?}");
    };
    let first = ServerEnvironment::resolve(
        stdio,
        &UserEnvironment::from_pairs(&[("MY_TOKEN", "first")]),
    )
    .unwrap();
    let second = ServerEnvironment::resolve(
        stdio,
        &UserEnvironment::from_pairs(&[("MY_TOKEN", "second")]),
    )
    .unwrap();
    assert_ne!(
        first.configured_values().next().unwrap().expose(),
        second.configured_values().next().unwrap().expose()
    );
    assert_eq!(
        enabled.trust_fingerprint().unwrap(),
        disabled.trust_fingerprint().unwrap()
    );
}

#[test]
fn a_literal_reference_spelling_and_a_reference_have_different_fingerprints() {
    let literal_source = ValueSource::Literal("${env:X}".into());
    let reference_source = ValueSource::from_config("${env:X}".into());
    let literal = literal_source.fingerprint_input();
    let reference = reference_source.fingerprint_input();
    assert_ne!(
        serde_json::to_vec(&literal).unwrap(),
        serde_json::to_vec(&reference).unwrap()
    );
}

#[test]
fn argument_boundaries_change_the_fingerprint() {
    let one = server("transport = \"stdio\"\ncommand = \"run\"\nargs = [\"a b\"]").unwrap();
    let two = server("transport = \"stdio\"\ncommand = \"run\"\nargs = [\"a\", \"b\"]").unwrap();
    assert_ne!(
        one.trust_fingerprint().unwrap(),
        two.trust_fingerprint().unwrap()
    );
}

#[test]
fn a_configured_reference_resolves_only_when_asked() {
    let server = server(
        "transport = \"stdio\"\ncommand = \"run\"\nenv = { A = \"${env:PLUTO_TEST_UNSET}\" }\n",
    )
    .unwrap();
    let McpTransport::Stdio(stdio) = server.transport() else {
        panic!("{server:?}");
    };
    let source = &stdio.env()["A"];
    assert!(source.resolve(|_| None).is_err());
    let resolved = source.resolve(|_| Some(OsString::from("value"))).unwrap();
    assert_eq!(resolved.expose(), "value");
}
