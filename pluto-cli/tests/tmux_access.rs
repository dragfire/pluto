//! The interactive host's path policy: protected roots, configured read roots,
//! and the startup warning for a bad root.

#![cfg(unix)]

pub mod support;

#[path = "support/mock_llm.rs"]
mod mock_llm;

#[path = "support/access.rs"]
mod access;

use std::path::Path;
use std::time::Duration;

use access::{AccessFixture, PROTECTED_CONTENT, WORKSPACE_CONTENT};
use mock_llm::MockLlm;
use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};

const TIMEOUT: Duration = Duration::from_secs(20);

fn compact_ws(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && *c != '│')
        .collect()
}

#[test]
fn tmux_applies_the_path_policy_and_reports_a_bad_root() {
    if !require_tmux("the path policy in the TUI") {
        return;
    }
    let fixture = AccessFixture::new();
    let mock = MockLlm::serving(&fixture.turns("."));
    let home = IsolatedHome::with_config(&format!(
        r#"default_model = "mock/mock"

[model_catalog]
auto_refresh = false
metadata_enrichment = false

[agent]
active_provider = "mock"

[models."mock/mock"]
max_context_size = 200000
supports_tools = true
model = "mock"
provider = "mock"

[providers.mock]
api_key_env = "PLUTO_TEST_API_KEY"
base_url = "{}"
model = "mock"
type = "openai"

{}"#,
        mock.api_base_url(),
        fixture.access_section()
    ))
    .with_home_file(".pluto/token.txt", PROTECTED_CONTENT)
    .with_home_file("notes.md", WORKSPACE_CONTENT);
    let workspace = home.path().to_path_buf();

    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: &workspace,
            width: 170,
            height: 40,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");

    let initial = session.capture_until(TIMEOUT, |p| p.contains("│ ❯"));
    assert!(initial.contains("│ ❯"), "no composer:\n{initial}");
    let compact = compact_ws(&initial);
    assert!(
        compact.contains("skippedreadroot")
            && compact.contains(&compact_ws(&fixture.missing_root().display().to_string())),
        "the bad root was not reported:\n{initial}"
    );

    session
        .send_text("probe the path policy")
        .expect("send prompt");
    session.send_enter().expect("send enter");
    let done = session.capture_until(TIMEOUT, |p| {
        p.contains("ACCESS_DONE") && !p.contains("Thinking")
    });
    assert!(done.contains("ACCESS_DONE"), "turn did not finish:\n{done}");

    fixture.assert_policy_held(&mock.conversation_requests());
}
