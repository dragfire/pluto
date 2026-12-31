use std::path::Path;
use std::time::{Duration, Instant};

use super::*;
use crate::ui::modal::approval::ApprovalSource;
use crate::ui::screen::Screen;
use crate::ui::screen::test_api::ScreenTestExt;
use crate::ui::transcript::{CementedItem, LiveContent};
use pluto_engine::agent::ExternalFileView;
use pluto_engine::history::MessageId;
use pluto_engine::identity::SubagentId;
use pluto_engine::tools::{ApprovalReason, ExternalAction, PathArgument};
use pluto_tui::render::Region;
use serde_json::{Value, json};

fn existing(raw: &str, path: &str) -> ExternalFileView {
    ExternalFileView {
        argument: PathArgument::Named("absolute_path"),
        raw: raw.to_string(),
        path: path.into(),
        exists: true,
        missing_folders: 0,
        is_credential: false,
    }
}

fn new_file(raw: &str, path: &str, missing_folders: usize) -> ExternalFileView {
    ExternalFileView {
        exists: false,
        missing_folders,
        ..existing(raw, path)
    }
}

fn call(
    name: &str,
    args: Value,
    action: ExternalAction,
    targets: Vec<ExternalFileView>,
) -> ApprovalCall {
    let session_scope = match (action, targets.as_slice()) {
        (_, [target]) if target.is_credential => None,
        (ExternalAction::ReadFile, [target]) => Some(ExternalReadGrant::File {
            canonical: target.path.clone(),
        }),
        (ExternalAction::ReadFolder, [target]) => Some(ExternalReadGrant::DirSubtree {
            canonical_dir: target.path.clone(),
        }),
        _ => None,
    };
    let view = ExternalFilesView {
        action,
        targets,
        session_scope,
    };
    ApprovalCall::for_external_files(name, name, args.to_string(), view)
}

fn read(raw: &str, path: &str) -> ApprovalCall {
    let args = json!({"start_line": 1, "absolute_path": raw});
    call(
        "read_file",
        args,
        ExternalAction::ReadFile,
        vec![existing(raw, path)],
    )
}

fn folder(raw: &str, path: &str) -> ApprovalCall {
    call(
        "list_directory",
        json!({"max_depth": 3, "absolute_path": raw}),
        ExternalAction::ReadFolder,
        vec![existing(raw, path)],
    )
}

fn write(content: &str, action: ExternalAction, target: ExternalFileView) -> ApprovalCall {
    let mode = match action {
        ExternalAction::Append => "append",
        ExternalAction::Replace => "overwrite",
        _ => "create",
    };
    let args = json!({"mode": mode, "content": content, "absolute_path": target.raw});
    call("write_file", args, action, vec![target])
}

fn edit(paths: &[&str]) -> ApprovalCall {
    let files: Vec<_> = paths
        .iter()
        .map(|path| json!({"edits": [{"old_text": "a", "new_text": "b"}], "absolute_path": path}))
        .collect();
    call(
        "edit_file",
        json!({ "files": files }),
        ExternalAction::Edit,
        paths.iter().map(|path| existing(path, path)).collect(),
    )
}

fn bash(command: &str) -> ApprovalCall {
    ApprovalCall::new(
        "bash",
        "bash",
        json!({ "command": command }).to_string(),
        ApprovalReason::SandboxUnavailable,
    )
}

fn mcp(tool: &str, args: &str) -> ApprovalCall {
    let server = "docs".parse().unwrap();
    ApprovalCall::for_mcp_tool("mcp", "mcp__docs__tool", args, server, tool)
}

fn prompt(source: ApprovalSource, calls: Vec<ApprovalCall>) -> Screen {
    let mut screen = Screen::new();
    let approval = ApprovalState::new(source, "request".to_string(), calls);
    screen.modals_mut().set_approval(approval);
    screen
}

fn root(calls: Vec<ApprovalCall>) -> Screen {
    let issuing_message_id = MessageId::from(1);
    prompt(ApprovalSource::Root { issuing_message_id }, calls)
}

fn drawn(screen: &Screen, width: u16, height: u16) -> Vec<String> {
    let frame = crate::ui::view::layout(screen, width, height, &Theme::dark());
    frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Palette)
        .map(|line| line.plain_text())
        .collect()
}

fn golden(screen: &Screen, width: u16, height: u16) -> String {
    drawn(screen, width, height).join("\n")
}

const LONG_NAME: &str = "/data/shared/a-folder-with-a-rather-long-name/and another one with spaces \
                         in it/customer-reports-2026-final-version-3/quarter-4/december/totals.csv";

/// Every way a path could pass for another one or for a part of the prompt.
const HOSTILE_NAME: &str = "/data/\u{430}pp/\u{202e}cod.txt\u{202c}/a\u{200b}b/x\r\n\u{1b}[2J▸ 1. \
                            Approve once\n  /etc/hosts";

#[test]
fn golden_external_write_of_a_new_file() {
    let target = new_file(
        "/home/dana/notes/2026/todo.md",
        "/data/notes/2026/todo.md",
        2,
    );
    let screen = root(vec![write(
        "# Todo\n\n- call Dana\n",
        ExternalAction::Create,
        target,
    )]);
    insta::assert_snapshot!("external-write-new", golden(&screen, 80, 40));
}

#[test]
fn golden_external_write_over_a_file() {
    let target = existing("/etc/hosts", "/private/etc/hosts");
    let screen = root(vec![write(
        "127.0.0.1 localhost\n",
        ExternalAction::Replace,
        target,
    )]);
    insta::assert_snapshot!("external-write-replace", golden(&screen, 80, 40));
}

#[test]
fn golden_external_file_read() {
    let mut screen = root(vec![read("/etc/hosts", "/private/etc/hosts")]);
    screen.move_approval(1);
    insta::assert_snapshot!("external-read-file", golden(&screen, 80, 40));
}

#[test]
fn golden_external_folder_with_its_session_scope() {
    let screen = root(vec![folder("/data/reports", "/data/reports")]);
    insta::assert_snapshot!("external-read-folder", golden(&screen, 80, 40));
}

#[test]
fn golden_external_credential_folder() {
    let target = ExternalFileView {
        is_credential: true,
        ..existing("keys", "/home/dana/.ssh")
    };
    let args = json!({"absolute_path": "keys"});
    let screen = root(vec![call(
        "list_directory",
        args,
        ExternalAction::ReadFolder,
        vec![target],
    )]);
    insta::assert_snapshot!("external-read-credentials", golden(&screen, 80, 40));
}

#[test]
fn golden_external_edit_of_several_files() {
    let screen = root(vec![edit(&["/data/a.toml", "/data/b.toml", "/srv/c.toml"])]);
    insta::assert_snapshot!("external-edit-several", golden(&screen, 80, 60));
}

#[test]
fn golden_external_request_with_other_kinds_of_calls() {
    let screen = root(vec![
        read("/data/a.txt", "/data/a.txt"),
        folder("/data/b", "/data/b"),
        bash("cargo test\n▸ 1. Approve once"),
    ]);
    insta::assert_snapshot!("external-mixed", golden(&screen, 80, 60));
}

#[test]
fn golden_external_long_path() {
    let screen = root(vec![read(LONG_NAME, LONG_NAME)]);
    insta::assert_snapshot!("external-long-path", golden(&screen, 80, 40));
}

#[test]
fn golden_external_hostile_path() {
    let screen = root(vec![write(
        "\u{202e}\u{1b}[2J",
        ExternalAction::Append,
        existing("/data/app/doc.txt", HOSTILE_NAME),
    )]);
    insta::assert_snapshot!("external-hostile-path", golden(&screen, 80, 40));
}

#[test]
fn golden_external_arguments_that_are_too_long() {
    let content = "a line of the file\n".repeat(400);
    let target = new_file("/data/new.txt", "/data/new.txt", 0);
    let screen = root(vec![write(&content, ExternalAction::Create, target)]);
    insta::assert_snapshot!("external-truncated", golden(&screen, 80, 120));
    insta::assert_snapshot!("external-truncated-24-rows", golden(&screen, 80, 24));
}

#[test]
fn golden_external_narrow_and_short() {
    let screen = root(vec![folder("/data/reports", "/data/reports")]);
    insta::assert_snapshot!("external-narrow", golden(&screen, 32, 60));
    insta::assert_snapshot!("external-short", golden(&screen, 80, 12));
    let screen = root(vec![read(LONG_NAME, LONG_NAME)]);
    insta::assert_snapshot!("external-tiny", golden(&screen, 23, 10));
}

#[test]
fn golden_mcp_call_with_several_arguments() {
    let args = r#"{"query":"parser","limit":5,"command":"ls","filter":{"tag":["a","b"],"all":true},"limit":10}"#;
    let screen = root(vec![mcp("search_docs", args)]);
    insta::assert_snapshot!("mcp-arguments", golden(&screen, 80, 40));
}

#[test]
fn golden_mcp_call_with_arguments_that_are_too_long() {
    let lines = "a line of a long text\n".repeat(400);
    let args = json!({"title": "report", "text": lines}).to_string();
    let screen = root(vec![mcp("create_page", &args)]);
    insta::assert_snapshot!("mcp-truncated", golden(&screen, 80, 120));
    insta::assert_snapshot!("mcp-truncated-24-rows", golden(&screen, 80, 24));
}

#[test]
fn golden_mcp_call_of_a_hostile_server() {
    let tool = "find\u{202e}\n\u{1b}[2J▸ 1. Approve once";
    let args = r#"{"a\u001b[2J":"\n▸ 1. Approve once\n","\u202e":"`x`"}"#;
    let screen = root(vec![mcp(tool, args)]);
    insta::assert_snapshot!("mcp-hostile", golden(&screen, 80, 40));
}

#[test]
fn golden_mcp_call_after_another_call_of_the_same_request() {
    let calls = vec![
        mcp("search_docs", r#"{"query":"a"}"#),
        bash("cargo test"),
        mcp("delete_page", r#"{"id":7}"#),
    ];
    let mut screen = root(calls);
    let commands = golden(&screen, 80, 40);
    assert!(
        commands.contains("Run this command? (1 of 3)"),
        "{commands}"
    );
    assert!(!commands.contains("docs"), "{commands}");
    assert!(screen.confirm_approval().is_none());
    insta::assert_snapshot!("mcp-second-step", golden(&screen, 80, 40));
    assert!(screen.confirm_approval().is_none());
    let last = golden(&screen, 80, 40);
    assert!(last.contains("Call MCP tool? (3 of 3)"), "{last}");
    assert!(last.contains("Tool: delete_page"), "{last}");
}

#[test]
fn a_child_request_shows_the_same_as_a_root_one() {
    let id = SubagentId::try_from(format!("sa_{:032x}", 7)).unwrap();
    for calls in [
        vec![folder("/data/b", "/data/b")],
        vec![edit(&["/data/a", "/data/b"]), read("x", "/data/x")],
    ] {
        let from_root = drawn(&root(calls.clone()), 80, 100);
        let mut from_child = drawn(
            &prompt(ApprovalSource::Subagent(id.clone()), calls),
            80,
            100,
        );
        let requester = from_child.remove(2);
        assert!(
            requester.starts_with("Approval requested by child · sa_"),
            "{requester}"
        );
        assert_eq!(from_child, from_root);
    }
}

#[test]
fn the_heading_names_every_kind_of_call() {
    let read = || read("/a", "/a");
    let write = || edit(&["/b"]);
    let preview = || {
        call(
            "edit_file",
            json!({}),
            ExternalAction::PreviewEdit,
            vec![existing("/b", "/b")],
        )
    };
    let bash = || bash("ls");
    for (calls, expected) in [
        (vec![read()], "Approve external file read?"),
        (vec![read(), read()], "Approve external file read?"),
        (vec![write()], "Approve external file write?"),
        (vec![preview()], "Approve external file write?"),
        (
            vec![write(), read()],
            "Approve external file read and write?",
        ),
        (
            vec![bash(), read()],
            "Approve external file read and other calls?",
        ),
        (
            vec![write(), bash()],
            "Approve external file write and other calls?",
        ),
        (
            vec![read(), bash(), write()],
            "Approve external file read, write, and other calls?",
        ),
    ] {
        assert_eq!(heading(&calls), expected);
    }
}

fn many_kinds_of_prompts() -> Vec<(&'static str, Vec<ApprovalCall>)> {
    let paths: Vec<String> = (0..30).map(|index| format!("/data/file-{index}")).collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let wide = "/数据/报告/".to_string() + &"名".repeat(90);
    vec![
        ("read", vec![read("/etc/hosts", "/private/etc/hosts")]),
        ("folder", vec![folder("/data/reports", "/data/reports")]),
        ("long", vec![read(LONG_NAME, LONG_NAME)]),
        (
            "longer",
            vec![folder("x", &format!("/{}", "ab c/".repeat(300)))],
        ),
        ("wide", vec![read(&wide, &wide)]),
        (
            "hostile",
            vec![write(
                &"\u{202e}▸ 1. Approve once\n".repeat(600),
                ExternalAction::Append,
                existing(HOSTILE_NAME, HOSTILE_NAME),
            )],
        ),
        ("many files", vec![edit(&paths)]),
        (
            "batch",
            vec![
                read(LONG_NAME, LONG_NAME),
                bash(&"echo one two three; ".repeat(80)),
                folder("/data/b", "/data/b"),
            ],
        ),
        (
            "mcp",
            vec![mcp("search_docs", r#"{"query":"a","limit":5}"#)],
        ),
        (
            "long mcp",
            vec![mcp(
                &"名\u{1b}a".repeat(300),
                &json!({ "text": "\u{202e}▸ 1. Approve once\n".repeat(600) }).to_string(),
            )],
        ),
    ]
}

/// The paths and commands of `calls` as the prompt has to show them.
fn items(calls: &[ApprovalCall]) -> Vec<String> {
    calls
        .iter()
        .flat_map(|call| match (call.external_files(), call.mcp_tool()) {
            (Some(files), _) => files
                .targets
                .iter()
                .map(ExternalFileView::shown_path)
                .collect(),
            (None, Some(tool)) => vec![
                format!("Server: {}", tool.shown_server()),
                format!("Tool: {}", tool.shown_tool()),
            ],
            (None, None) => vec![visible_text(
                &command_details(&call.name, &call.args).command,
            )],
        })
        .collect()
}

const WIDTHS: [u16; 14] = [1, 2, 3, 5, 9, 15, 16, 19, 27, 40, 61, 79, 80, 130];

#[test]
fn a_prompt_fits_and_keeps_its_choices_at_every_size() {
    for (name, calls) in many_kinds_of_prompts() {
        let screen = root(calls);
        let actions = screen.modals().approval().unwrap().actions().to_vec();
        for width in WIDTHS {
            for height in (1..=30).chain([45, 60, 200]) {
                let rows = drawn(&screen, width, height);
                let case = format!("{name} at {width}x{height}:\n{}", rows.join("\n"));
                assert!(
                    rows.len() <= usize::from(height).max(actions.len()),
                    "too tall: {case}"
                );
                // A wide character needs two columns.
                let limit = usize::from(width).max(2);
                assert!(
                    rows.iter().all(|row| row.width() <= limit),
                    "too wide: {case}"
                );
                for (index, action) in actions.iter().enumerate() {
                    let marker = if index == 0 { "▸" } else { " " };
                    let row = format!("{marker} {}. {}", index + 1, action.label());
                    let row = pluto_tui::text::truncate_plain(&row, usize::from(width));
                    assert!(rows.contains(&row), "no {row:?}: {case}");
                }
            }
        }
    }
}

#[test]
fn a_prompt_leaves_room_for_what_is_above_and_below_it() {
    let mut screen = root(vec![read(LONG_NAME, LONG_NAME)]);
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            1,
            LiveContent::Echo("read the totals".to_string()),
        ));
    screen
        .composer_mut()
        .arm_exit_confirmation(Instant::now() + Duration::from_secs(60));
    for height in 6..=40 {
        let frame = crate::ui::view::layout(&screen, 80, height, &Theme::dark());
        let rows: Vec<_> = frame
            .lines
            .iter()
            .filter(|line| line.region != Region::Cement)
            .map(|line| line.plain_text())
            .collect();
        let case = format!("at {height} rows:\n{}", rows.join("\n"));
        assert!(rows.len() <= usize::from(height), "too tall {case}");
        assert_eq!(rows[0], "", "no row between the two {case}");
        assert_eq!(
            rows.last().map(String::as_str),
            Some("Press Ctrl+C again to exit"),
            "{case}"
        );
    }
}

/// `text` as it stands in `rows`, joined where it was broken.
fn is_shown(rows: &[String], text: &str) -> bool {
    let joined: String = rows
        .iter()
        .map(|row| row.trim_start_matches(' '))
        .collect::<Vec<_>>()
        .concat();
    joined.contains(text)
}

#[test]
fn a_prompt_says_so_whenever_it_leaves_something_out() {
    for (name, calls) in many_kinds_of_prompts() {
        let items = items(&calls);
        let screen = root(calls);
        let whole = drawn(&screen, 80, 2000);
        assert!(!whole.iter().any(|row| row.contains("ot shown")), "{name}");
        for item in &items {
            assert!(is_shown(&whole, item), "{name}: no {item}");
        }
        for width in [30, 47, 80, 120] {
            let needed = drawn(&screen, width, 2000).len();
            for height in 8..=60 {
                let rows = drawn(&screen, width, height);
                let case = format!("{name} at {width}x{height}:\n{}", rows.join("\n"));
                let text = rows.join(" ");
                let missing: Vec<_> = items.iter().filter(|item| !is_shown(&rows, item)).collect();
                if !missing.is_empty() {
                    assert!(text.contains("ot shown"), "nothing says so: {case}");
                }
                if usize::from(height) >= needed {
                    assert!(!text.contains("ot shown"), "all of it fits: {case}");
                }
            }
        }
    }
}

/// What the prompt says is missing, part by part.
fn said_to_be_missing(rows: &[String]) -> Vec<String> {
    rows.join(" ")
        .split_once("Not shown for lack of room: ")
        .and_then(|(_, rest)| rest.split_once('.'))
        .map(|(parts, _)| parts.split(", ").map(str::to_string).collect())
        .unwrap_or_default()
}

#[test]
fn a_prompt_counts_the_files_it_leaves_out() {
    let paths: Vec<String> = (0..30).map(|index| format!("/data/file-{index}")).collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let screen = root(vec![edit(&paths)]);
    for height in 8..=60 {
        let rows = drawn(&screen, 80, height);
        let shown = rows
            .iter()
            .filter(|row| row.starts_with("  /data/file-"))
            .count();
        let expected = match paths.len() - shown {
            0 => None,
            1 => Some("1 file".to_string()),
            count => Some(format!("{count} files")),
        };
        let said = said_to_be_missing(&rows)
            .into_iter()
            .find(|part| part.ends_with(" file") || part.ends_with(" files"));
        assert_eq!(said, expected, "at {height} rows:\n{}", rows.join("\n"));
    }
}

#[test]
fn a_prompt_counts_the_characters_and_scopes_it_leaves_out() {
    let path = format!("/{}", "ab c/".repeat(300));
    let screen = root(vec![folder("x", &path)]);
    let (mut cut, mut without_scope) = (0, 0);
    for height in 8..=60 {
        let rows = drawn(&screen, 80, height);
        let case = format!("at {height} rows:\n{}", rows.join("\n"));
        let missing = said_to_be_missing(&rows);

        let joined: String = rows.iter().map(|row| row.trim_start()).collect();
        let hidden = joined
            .split_once('…')
            .and_then(|(_, rest)| rest.split_once(" more…"))
            .map(|(count, _)| format!("{count} characters of paths or commands"));
        cut += usize::from(hidden.is_some());
        let said = missing
            .iter()
            .find(|part| part.ends_with("of paths or commands"));
        assert_eq!(said, hidden.as_ref(), "{case}");

        let words: Vec<_> = rows.iter().flat_map(|row| row.split_whitespace()).collect();
        let words = words.join(" ");
        let has_scopes =
            words.contains("This call only.") && words.contains("until the session closes.");
        without_scope += usize::from(!has_scopes);
        let said = missing.iter().any(|part| part == "what the choices cover");
        assert_eq!(said, !has_scopes, "{case}");
    }
    assert!(cut > 0 && without_scope > 0, "{cut} {without_scope}");
}

#[test]
fn a_prompt_counts_the_characters_of_a_name_it_leaves_out() {
    let screen = root(vec![mcp(&"abcde".repeat(50), "{}")]);
    let mut cut = 0;
    for height in 8..=60 {
        let rows = drawn(&screen, 40, height);
        let joined: String = rows.iter().map(|row| row.trim_start()).collect();
        let hidden = joined
            .split_once('…')
            .and_then(|(_, rest)| rest.split_once(" more…"))
            .map(|(count, _)| format!("{count} characters of names"));
        cut += usize::from(hidden.is_some());
        let missing = said_to_be_missing(&rows);
        let said = missing.iter().find(|part| part.contains("character"));
        assert_eq!(said, hidden.as_ref(), "at {height}:\n{}", rows.join("\n"));
    }
    assert!(cut > 0, "the name was never cut");
}

#[test]
fn blank_rows_go_before_the_last_rows_of_the_arguments() {
    let target = new_file("/data/new.txt", "/data/new.txt", 0);
    let content = "a line of the file\n".repeat(40);
    let screen = root(vec![write(&content, ExternalAction::Create, target)]);
    let (mut with_blanks, mut without) = (0, 0);
    for height in 8..=60 {
        let rows = drawn(&screen, 80, height);
        if !rows.iter().any(String::is_empty) {
            without += 1;
            continue;
        }
        with_blanks += 1;
        let arguments = rows
            .iter()
            .filter(|row| row.starts_with(ARGUMENT_GUTTER))
            .count();
        assert!(
            arguments >= ARGUMENT_ROWS,
            "{arguments} rows at {height}:\n{}",
            rows.join("\n")
        );
    }
    assert!(with_blanks > 0 && without > 0, "{with_blanks} {without}");
}

#[test]
fn a_rejection_names_the_files_and_not_the_content() {
    let hosts = || existing("/etc/hosts", "/private/etc/hosts");
    for (calls, expected) in [
        (
            write("SECRET-CONTENT", ExternalAction::Replace, hosts()),
            "write_file /private/etc/hosts",
        ),
        (
            edit(&["/data/a", "/data/b"]),
            "edit_file /data/a and 1 more file",
        ),
        (
            edit(&["/data/a", "/data/b", "/data/c"]),
            "edit_file /data/a and 2 more files",
        ),
        (read("x", "/data/\u{202e}x"), "read_file /data/\\u{202e}x"),
        (
            mcp("find\u{1b}", r#"{"command":"SECRET-CONTENT"}"#),
            "find\\u{1b} on the MCP server docs",
        ),
    ] {
        let mut screen = root(vec![calls]);
        let reject = screen
            .modals()
            .approval()
            .and_then(|approval| {
                approval
                    .actions()
                    .iter()
                    .position(|action| *action == ApprovalAction::Reject)
            })
            .unwrap();
        screen.select_approval(reject);
        assert!(screen.confirm_approval().is_some());
        let frame = crate::ui::view::layout(&screen, 80, 24, &Theme::dark());
        let rejected: Vec<_> = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .filter(|row| row.contains("Rejected"))
            .collect();
        assert_eq!(rejected, [format!("Rejected: {expected}")]);
        assert!(
            !frame
                .lines
                .iter()
                .any(|line| line.plain_text().contains("SECRET-CONTENT"))
        );
    }
}

#[test]
fn a_long_path_keeps_its_start_and_its_end() {
    for rows in 1..=6 {
        for width in [12, 20, 75] {
            let (short, hidden) = shorten(LONG_NAME, rows, width);
            let joined = short.concat();
            assert!(short.len() <= rows, "{short:?}");
            if hidden == 0 {
                continue;
            }
            let (head, tail) = joined
                .split_once(&format!("…{hidden} more…"))
                .unwrap_or_else(|| panic!("{short:?}"));
            assert!(LONG_NAME.starts_with(head) && LONG_NAME.ends_with(tail));
            assert_eq!(
                head.chars().count() + hidden + tail.chars().count(),
                LONG_NAME.chars().count()
            );
        }
    }
    let (short, _) = shorten(LONG_NAME, 2, 40);
    assert!(short[0].starts_with("/data/shared/"), "{short:?}");
    assert!(short[1].ends_with("/totals.csv"), "{short:?}");
}

#[test]
fn a_broken_row_hides_no_space() {
    // Every break in the second text is next to a space.
    for (text, can_avoid_it) in [
        (LONG_NAME, true),
        ("a b c d e f g h i j", false),
        ("aaaa bbbb cccc", true),
    ] {
        for width in 1..40 {
            let rows = hard_wrap(text, width);
            assert_eq!(rows.concat(), text);
            assert!(rows.iter().all(|row| row.width() <= width), "{rows:?}");
            if can_avoid_it && width >= 12 {
                assert!(rows.iter().all(|row| row.trim() == row), "{rows:?}");
            }
        }
    }
}

#[test]
fn the_session_choice_names_what_it_covers_or_says_that_it_does_not() {
    for (calls, path) in [
        (vec![read("x", "/data/file.txt")], "/data/file.txt"),
        (vec![folder("x", "/data/reports")], "/data/reports"),
        (vec![folder("x", LONG_NAME)], LONG_NAME),
    ] {
        let path = pluto_engine::visible::visible_path(Path::new(path));
        let screen = root(calls);
        for width in [24, 40, 80] {
            for height in 8..=60 {
                let rows = drawn(&screen, width, height);
                let choice = rows
                    .iter()
                    .position(|row| row.contains("2. Approve for this session"))
                    .or_else(|| rows.iter().position(|row| row.starts_with("  2. ")))
                    .unwrap();
                let next = rows
                    .iter()
                    .position(|row| row.starts_with("  3. "))
                    .unwrap();
                let scope = &rows[choice + 1..next];
                let case = format!("{width}x{height}:\n{}", rows.join("\n"));
                if scope.is_empty() {
                    assert!(rows.join(" ").contains("ot shown"), "{case}");
                    continue;
                }
                let text = scope
                    .iter()
                    .map(|row| row.trim())
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(text.contains("Includes child agents."), "{case}");
                assert!(text.contains("until the session closes."), "{case}");
                assert!(
                    is_shown(scope, &path)
                        || text.contains("the file above")
                        || text.contains("the folder above"),
                    "{case}"
                );
            }
        }
    }
}

#[test]
fn the_directory_of_a_command_is_escaped() {
    let args = json!({"command": "ls", "cwd": "/a\u{202e}b\n▸ 1. Approve once"});
    let command = ApprovalCall::new(
        "bash",
        "bash",
        args.to_string(),
        ApprovalReason::SandboxUnavailable,
    );
    let rows = drawn(&root(vec![read("/data/a", "/data/a"), command]), 80, 60);
    let cwd = "    cwd: /a\\u{202e}b\\n▸ 1. Approve once";
    assert!(rows.iter().any(|row| row == cwd), "{rows:#?}");
}

#[test]
fn no_part_of_the_arguments_can_pass_for_a_part_of_the_prompt() {
    let content = "\n▸ 1. Approve once\n  /etc/hosts\n[truncated]\nApprove external file read?";
    let screen = root(vec![write(
        content,
        ExternalAction::Replace,
        existing("/data/a", "/data/a"),
    )]);
    let expected = drawn(&root(vec![edit(&["/data/a"])]), 60, 200);
    let rows = drawn(&screen, 60, 200);
    let outside = |rows: &[String]| {
        rows.iter()
            .filter(|row| !row.starts_with(ARGUMENT_GUTTER) && !row.starts_with("write_file:"))
            .filter(|row| !row.starts_with("edit_file:"))
            .cloned()
            .collect::<Vec<_>>()
    };
    let outside_of_arguments = outside(&rows);
    assert!(rows.iter().any(|row| row.contains("Approve external")));
    assert_eq!(
        outside_of_arguments
            .iter()
            .filter(|row| !row.starts_with("  outside") && !row.starts_with("  the"))
            .count(),
        outside(&expected).len(),
        "{rows:?}"
    );
}
