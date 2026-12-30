//! The interactive host's startup policy: protected roots, configured read
//! roots, and the startup warnings for a bad root or an oversized selection.

#![cfg(unix)]

pub mod support;

#[path = "support/mock_llm.rs"]
mod mock_llm;

#[path = "support/access.rs"]
mod access;

use std::path::Path;
use std::time::Duration;

use access::{AccessFixture, PROTECTED_CONTENT, WORKSPACE_CONTENT};
use mock_llm::{MockLlm, Turn};
use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};

const TIMEOUT: Duration = Duration::from_secs(20);

fn compact_ws(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && *c != '│')
        .collect()
}

#[test]
fn tmux_applies_the_path_policy_and_instructions_and_reports_what_it_skipped() {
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

[instructions]
max_file_bytes = 64

{}"#,
        mock.api_base_url(),
        fixture.access_section()
    ))
    .with_home_file("AGENTS.md", "WORKSPACE_RULE_SENTINEL\n")
    .with_home_file(".pluto/AGENTS.md", &"global rule\n".repeat(20))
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
    assert!(
        compact.contains("cutinstructions") && compact.contains("max_file_bytes"),
        "the cut file was not reported:\n{initial}"
    );

    session
        .send_text("probe the path policy")
        .expect("send prompt");
    session.send_enter().expect("send enter");
    let done = session.capture_until(TIMEOUT, |p| {
        p.contains("ACCESS_DONE") && !p.contains("Thinking")
    });
    assert!(done.contains("ACCESS_DONE"), "turn did not finish:\n{done}");

    fixture.assert_policy_held(&mock.conversation_requests(), &workspace);
    let sent = serde_json::to_string(&mock.conversation_requests()).expect("serialize requests");
    assert!(sent.contains("WORKSPACE_RULE_SENTINEL"), "{sent}");
}

#[test]
fn tmux_shows_a_skill_load_by_name_with_its_output_folded() {
    if !require_tmux("a skill load in the TUI") {
        return;
    }
    let mock = MockLlm::serving(&[
        Turn::text("Loading.").calling("load_skill", "l1", serde_json::json!({"name": "release"})),
        Turn::text("SKILL_DONE"),
    ]);
    let body: String = (1..=60)
        .map(|line| format!("BODY_LINE_{line:02}\n"))
        .collect();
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
"#,
        mock.api_base_url()
    ))
    .with_home_file(
        ".pluto/skills/release/SKILL.md",
        &format!("---\ndescription: cuts a release\n---\n{body}"),
    );
    let workspace = home.path().to_path_buf();
    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: &workspace,
            width: 170,
            height: 50,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");
    let initial = session.capture_until(TIMEOUT, |p| p.contains("│ ❯"));
    assert!(initial.contains("│ ❯"), "no composer:\n{initial}");

    session.send_text("release it").expect("send prompt");
    session.send_enter().expect("send enter");
    let done = session.capture_until(TIMEOUT, |p| {
        p.contains("SKILL_DONE") && !p.contains("Thinking")
    });

    assert!(done.contains("SKILL_DONE"), "turn did not finish:\n{done}");
    assert!(
        done.contains("load_skill") && done.contains("release"),
        "the call is not named:\n{done}"
    );
    assert!(
        !done.contains("BODY_LINE_60"),
        "the body is unfolded:\n{done}"
    );
    eprintln!("{done}");
}

/// Asks for an external read, allows it for the session, reads again without a
/// question, is asked for a write, resizes, and denies. The answers do not
/// come back with the resumed session, so the same read asks again.
#[test]
fn tmux_asks_for_external_files_and_keeps_to_the_answer() {
    if !require_tmux("external file approval in the TUI") {
        return;
    }
    let outside = tempfile::tempdir().expect("outside folder");
    let file = outside.path().canonicalize().expect("folder").join("a.txt");
    let new = file.with_file_name("new.txt");
    std::fs::write(&file, "OUTSIDE-CONTENT").expect("outside file");
    let read = |id: &str| {
        Turn::text("").calling(
            "read_file",
            id,
            serde_json::json!({"absolute_path": file, "force": true}),
        )
    };
    let mock = MockLlm::serving_in_order(&[
        read("first"),
        read("second"),
        Turn::text("").calling(
            "write_file",
            "write",
            serde_json::json!({"absolute_path": new, "content": "x"}),
        ),
        Turn::text("FLOW_DONE"),
        read("after-resume"),
    ]);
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
"#,
        mock.api_base_url()
    ));
    let workspace = home.path().join("workspace");
    std::fs::create_dir(&workspace).expect("workspace");
    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: vec!["--yolo".to_string()],
            workspace: &workspace,
            width: 100,
            height: 40,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");
    let expect = |what: &str, settled: &dyn Fn(&str) -> bool| {
        let pane = session.capture_until(TIMEOUT, settled);
        assert!(
            settled(&pane),
            "{what}:\n{pane}\n{:#?}",
            mock.conversation_requests().last()
        );
        pane
    };
    let result = |id: &str| {
        mock.conversation_requests()
            .iter()
            .filter_map(|request| request["messages"].as_array())
            .flatten()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
            .map(|message| message["content"].to_string())
    };
    const READ: &str = "Approve external file read?";
    const WRITE: &str = "Approve external file write?";
    let shows = |pane: &str, path: &Path| compact_ws(pane).contains(&path.display().to_string());

    expect("no composer", &|p| p.contains("│ ❯"));
    session
        .send_text("use the outside folder")
        .expect("send prompt");
    session.send_enter().expect("send enter");
    let asked = expect("the read did not ask", &|p| {
        p.contains(READ) && p.contains("Approve for this session") && p.contains("Reject")
    });
    assert!(shows(&asked, &file), "no path:\n{asked}");
    assert!(asked.contains("until the session closes"), "{asked}");
    assert_eq!(mock.conversation_requests().len(), 1);
    assert_eq!(result("first"), None);

    session.answer_approval("2").expect("allow for the session");
    let asked = expect("the write did not ask", &|p| {
        p.contains(WRITE) && p.contains("Reject") && !p.contains(READ)
    });
    assert!(shows(&asked, &new), "no path:\n{asked}");
    assert!(!asked.contains("Approve for this session"), "{asked}");
    for id in ["first", "second"] {
        let result = result(id).unwrap_or_else(|| panic!("no result for {id}"));
        assert!(result.contains("OUTSIDE-CONTENT"), "{result}");
    }

    session.resize(60, 16).expect("shrink the pane");
    let short = expect("the prompt does not fit the small pane", &|p| {
        p.lines().all(|line| line.chars().count() <= 60)
            && p.contains(WRITE)
            && p.contains("Approve once")
            && p.contains("Reject")
    });
    assert!(shows(&short, &new), "no path:\n{short}");
    session.answer_approval("n").expect("deny");
    let done = expect("the turn did not finish", &|p| {
        p.contains("FLOW_DONE") && p.contains("│ ❯") && !p.contains("Thinking")
    });
    assert!(!done.contains(WRITE), "{done}");
    assert!(!new.exists());
    let denied = result("write").expect("a result of the write");
    assert!(denied.contains("denied"), "{denied}");

    session.resize(100, 40).expect("grow the pane");
    session.send_text("/resume").expect("type /resume");
    session.send_enter().expect("send enter");
    expect("the resume picker did not open", &|p| {
        p.contains("Resume a past session") && p.contains("use the outside folder")
    });
    session.send_enter().expect("choose the session");
    expect("the session was not resumed", &|p| {
        !p.contains("Resume a past session") && p.contains("FLOW_DONE") && p.contains("│ ❯")
    });
    session.send_text("read it again").expect("send prompt");
    session.send_enter().expect("send enter");
    expect("the read did not ask in the resumed session", &|p| {
        p.contains(READ) && p.contains("Reject")
    });
    assert_eq!(result("after-resume"), None);
}

/// An 8K window cannot hold the built-in `build` agent. `/resume` rebuilds the
/// runtime through the same path as launch.
#[test]
fn tmux_starts_oversized_survives_a_rebuild_and_recovers_with_model() {
    if !require_tmux("an oversized selection in the TUI") {
        return;
    }
    let mock = MockLlm::serving(&[Turn::text("FITS_NOW")]);
    let home = IsolatedHome::with_config(&format!(
        r#"default_model = "mock/small"

[model_catalog]
auto_refresh = false
metadata_enrichment = false

[agent]
active_provider = "mock"

[models."mock/small"]
max_context_size = 8000
supports_tools = true
model = "small"
provider = "mock"

[models."mock/big"]
max_context_size = 200000
supports_tools = true
model = "big"
provider = "mock"

[providers.mock]
api_key_env = "PLUTO_TEST_API_KEY"
base_url = "{}"
model = "small"
type = "openai"
"#,
        mock.api_base_url()
    ));
    let workspace = home.path().to_path_buf();
    let session = TmuxSession::start(
        home,
        LaunchSpec {
            binary: Path::new(env!("CARGO_BIN_EXE_pluto")),
            args: Vec::new(),
            workspace: &workspace,
            width: 170,
            height: 50,
            linger_after_exit: false,
        },
    )
    .expect("launch Pluto in tmux");
    let warned = |pane: &str| {
        let pane = compact_ws(pane);
        pane.contains("doesnotfittheestimatedmodelcontextwindowof8000tokens")
            && pane.contains("Run/modeltochoose")
    };
    let expect = |what: &str, settled: &dyn Fn(&str) -> bool| {
        let pane = session.capture_until(TIMEOUT, settled);
        assert!(settled(&pane), "{what}:\n{pane}");
        pane
    };

    let initial = expect("the app did not open with the warning", &|p| {
        p.contains("│ ❯") && warned(p)
    });
    assert!(!compact_ws(&initial).contains("skippedreadroot"));

    session.permit_failure("invalid agent configuration");
    let refused = |p: &str| compact_ws(p).contains("invalidagentconfiguration");
    session.send_text("first probe").expect("send prompt");
    session.send_enter().expect("send enter");
    expect("the prompt was not refused", &|p| {
        refused(p) && p.contains("│ ❯") && !p.contains("Thinking")
    });
    assert!(mock.requests().is_empty(), "{:#?}", mock.requests());

    session.send_text("/resume").expect("send resume");
    session.send_enter().expect("send enter");
    expect("the resume picker did not open", &|p| {
        p.contains("Resume a past session") && p.contains("first probe")
    });
    session.send_enter().expect("choose the session");
    // The error line is not restored, so its absence shows a rebuilt screen.
    expect("the rebuild did not come back with the warning", &|p| {
        !p.contains("Resume a past session") && !refused(p) && p.contains("│ ❯") && warned(p)
    });
    assert!(session.child_running());

    session.send_text("/model mock/big").expect("send model");
    session.send_enter().expect("send enter");
    expect("the fitting model was not selected", &|p| {
        p.contains("│ ❯") && compact_ws(p).contains("mock/big")
    });
    session.send_text("second probe").expect("send prompt");
    session.send_enter().expect("send enter");
    expect("the fitting model did not answer", &|p| {
        p.contains("FITS_NOW") && !p.contains("Thinking")
    });
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(mock.requests()[0]["model"], "big");
}
