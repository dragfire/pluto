//! What an approved external folder or a session read scope covers and what it
//! leaves out, driven through the real actor.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::approval_tests::{DENIED, REJECTED, Request, Route, Session, Step, stored_rows};
use super::external_access_tests::{
    Files, PROTECTED, ROUTES, call, edit, file_tools, list, read, search, write,
};
use super::external_files_tests::{allow_all, make_fifo};
use crate::access::{
    ExternalAccessMode, PromptSourcePaths, ReadScopeDisplay, protected_state_roots,
};
use crate::agent::ApprovalDecision;
use crate::identity::SubagentId;
use crate::providers::ToolCall;
use crate::skills::{self, SkillRoots};
use crate::tools::race::{self, Moment};
use crate::tools::sandbox::credential_paths;
use crate::tools::{ApprovalPolicy, ExecutionContext, ExecutionGrant, ExternalReadGrant};

fn context(files: &Files, display: ReadScopeDisplay) -> ExecutionContext {
    files
        .context(
            ExternalAccessMode::ScopedApprovalInteractive,
            ApprovalPolicy::Ask,
        )
        .with_read_scope_display(display)
}

async fn start(files: &Files, route: Route, turns: Vec<Vec<ToolCall>>) -> Session {
    let context = context(files, ReadScopeDisplay::Shown);
    files
        .session_in(&files.new_store(), route, context, turns)
        .await
}

/// A session for another agent that shares the scopes of `parent`.
async fn start_child(
    files: &Files,
    parent: &Session,
    route: Route,
    turns: Vec<Vec<ToolCall>>,
) -> Session {
    let id = SubagentId::generate().unwrap();
    let context = parent.runner.execution_context.child(id);
    files
        .session_in(&files.new_store(), route, context, turns)
        .await
}

fn shown_scope(request: &Request) -> Option<ExternalReadGrant> {
    let view = request.calls[0].external_files().unwrap();
    view.session_scope.clone()
}

/// Denies every request until the turn ends, and says which calls asked.
async fn deny_all(session: &mut Session, route: Route) -> Vec<String> {
    let mut asked = Vec::new();
    loop {
        match session.step().await {
            Step::Asked(request) => {
                asked.extend(request.calls.iter().map(|call| call.id.clone()));
                session
                    .answer(route, &request, ApprovalDecision::Deny)
                    .await;
            }
            Step::Finished => return asked,
        }
    }
}

/// A session whose first call was allowed for the session.
async fn with_scope(files: &Files, route: Route, first: ToolCall) -> Session {
    let mut session = start(files, route, vec![vec![first]]).await;
    let request = session.request().await;
    session
        .answer(route, &request, ApprovalDecision::AllowSession)
        .await;
    session.finish().await;
    session
}

#[tokio::test]
async fn a_session_answer_is_offered_only_for_a_scope_that_the_user_sees() {
    let files = Files::new();
    fs::create_dir_all(files.path("home/docs")).unwrap();
    fs::create_dir_all(files.path("home/.ssh/keys")).unwrap();
    fs::write(files.path("home/.ssh/key"), "key").unwrap();
    make_fifo(&files.path("outside/fifo"));
    let file = |path: &str| {
        Some(ExternalReadGrant::File {
            canonical: files.path(path),
        })
    };
    let folder = |path: &str| {
        Some(ExternalReadGrant::DirSubtree {
            canonical_dir: files.path(path),
        })
    };
    let text = |path: &str| files.text(path);
    let cases = [
        (read("c", &text("outside/a.txt")), file("outside/a.txt")),
        (read("c", "link"), file("outside/a.txt")),
        (
            search("c", "a", &text("outside/a.txt")),
            file("outside/a.txt"),
        ),
        (list("c", &text("outside/dir")), folder("outside/dir")),
        (search("c", "a", "linkdir"), folder("outside/dir")),
        (list("c", &text("home/docs")), folder("home/docs")),
        (read("c", &text("home/notes.txt")), file("home/notes.txt")),
        (read("c", &text("outside/dir")), None),
        (read("c", &text("outside/fifo")), None),
        (search("c", "a", &text("outside/fifo")), None),
        (list("c", &text("home")), None),
        (search("c", "a", &text("home")), None),
        (list("c", files.root.to_str().unwrap()), None),
        (list("c", "/"), None),
        (search("c", "a", "/"), None),
        (list("c", &text("home/.ssh")), None),
        (list("c", &text("home/.ssh/keys")), None),
        (search("c", "a", &text("home/.ssh/key")), None),
        (read("c", &text("home/.ssh/key")), None),
        (write("c", &text("outside/a.txt")), None),
        (write("c", &text("outside/new.txt")), None),
        (edit("c", &text("outside/a.txt")), None),
        #[cfg(target_os = "macos")]
        (list("c", "/System"), None),
        #[cfg(target_os = "macos")]
        (list("c", "/System/Volumes/Data"), None),
        #[cfg(target_os = "macos")]
        (
            list("c", &format!("/System/Volumes/Data{}", text("home"))),
            None,
        ),
        #[cfg(target_os = "macos")]
        (
            read(
                "c",
                &format!("/System/Volumes/Data{}", text("home/.ssh/key")),
            ),
            None,
        ),
    ];
    for (index, (call, scope)) in cases.into_iter().enumerate() {
        let route = ROUTES[index % ROUTES.len()];
        for display in [ReadScopeDisplay::NotShown, ReadScopeDisplay::Shown] {
            let case = format!("{} {} {display:?}", call.name, call.args.raw());
            let context = context(&files, display);
            let mut session = files
                .session_in(&files.new_store(), route, context, vec![vec![call.clone()]])
                .await;
            let request = session.request().await;
            let expected = match display {
                ReadScopeDisplay::NotShown => None,
                ReadScopeDisplay::Shown => scope.clone(),
            };
            assert_eq!(shown_scope(&request), expected, "{case}");
            let choices: Vec<_> = request.calls[0].offer().choices().collect();
            let mut offered = vec![ApprovalDecision::AllowOnce, ApprovalDecision::Deny];
            if expected.is_some() {
                offered.insert(1, ApprovalDecision::AllowSession);
            }
            assert_eq!(choices, offered, "{case}");

            // Not offered is also refused, whatever a frontend sends.
            let refused = if expected.is_some() {
                ApprovalDecision::AllowWorkspace
            } else {
                ApprovalDecision::AllowSession
            };
            session.answer(route, &request, refused).await;
            session.finish().await;
            session.assert_refused("c", REJECTED, &case);
            session.assert_no_rules(&case);
        }
    }
}

#[tokio::test]
async fn a_session_scope_covers_reads_below_what_was_shown_and_nothing_else() {
    let files = Files::new();
    fs::create_dir(files.path("outside/dir/sub")).unwrap();
    fs::write(files.path("outside/dir/sub/deep.txt"), "nested deep\n").unwrap();
    fs::write(files.path("outside/a.txt.bak"), "a backup\n").unwrap();
    fs::create_dir(files.path("outside/dir/state")).unwrap();
    let text = |path: &str| files.text(path);
    let in_folder = [
        (read("nested", &text("outside/dir/nested.txt")), true),
        (read("deep", &text("outside/dir/sub/deep.txt")), true),
        (read("by_link", "linkdir/nested.txt"), true),
        (list("folder", &text("outside/dir")), true),
        (search("inner", "nested", &text("outside/dir/sub")), true),
        (
            search("file", "nested", &text("outside/dir/nested.txt")),
            true,
        ),
        (read("prefix", &text("outside/dir2/nested.txt")), false),
        (list("prefix_folder", &text("outside/dir2")), false),
        (read("beside", &text("outside/a.txt")), false),
        (list("above", &text("outside")), false),
        (write("write", &text("outside/dir/nested.txt")), false),
        (edit("edit", &text("outside/dir/nested.txt")), false),
        (write("new", &text("outside/dir/new.txt")), false),
    ];
    let of_file = [
        (read("itself", &text("outside/a.txt")), true),
        (read("by_link", "link"), true),
        (search("search", "a", &text("outside/a.txt")), true),
        (read("beside", &text("outside/b.txt")), false),
        (read("prefix", &text("outside/a.txt.bak")), false),
        (list("above", &text("outside")), false),
        (write("write", &text("outside/a.txt")), false),
    ];
    for route in ROUTES {
        for (first, calls) in [
            (list("first", &text("outside/dir")), &in_folder[..]),
            (search("first", "x", &text("outside/dir")), &in_folder[..]),
            (read("first", &text("outside/a.txt")), &of_file[..]),
            (search("first", "x", &text("outside/a.txt")), &of_file[..]),
        ] {
            let case = format!("{} {} by {route:?}", first.name, first.args.raw());
            let mut turns = vec![vec![first]];
            turns.extend(calls.iter().map(|(call, _)| vec![call.clone()]));
            let mut session = start(&files, route, turns).await;
            let request = session.request().await;
            session
                .answer(route, &request, ApprovalDecision::AllowSession)
                .await;
            let asked = deny_all(&mut session, route).await;
            let expected: Vec<_> = calls
                .iter()
                .filter(|(_, covered)| !covered)
                .map(|(call, _)| call.id.as_str().to_string())
                .collect();
            assert_eq!(asked, expected, "{case}");
            for (call, covered) in calls {
                let error = session.result(call.id.as_str());
                assert_eq!(error.is_none(), *covered, "{case}: {error:?}");
            }
            session.assert_no_rules(&case);
        }
    }
}

/// A scope holds a path, and every read looks up where its own path leads now.
#[tokio::test]
async fn a_scope_covers_a_path_and_not_what_was_there() {
    type Change = fn(&Files);
    let folder = "outside/dir";
    let nested = "outside/dir/nested.txt";
    let renamed: Change =
        |files| fs::rename(files.path("outside/dir"), files.path("outside/renamed")).unwrap();
    // Scope, change, later read, and whether it asks. `None` is a refusal.
    let cases: [(&str, Change, &str, Option<bool>); 8] = [
        (folder, |_| {}, nested, Some(false)),
        (folder, renamed, "outside/renamed/nested.txt", Some(true)),
        (
            folder,
            |files| {
                fs::rename(files.path("outside/dir"), files.path("outside/renamed")).unwrap();
                fs::rename(files.path("outside/dir2"), files.path("outside/dir")).unwrap();
            },
            nested,
            Some(false),
        ),
        (
            folder,
            |files| files.link("outside/dir", "outside/dir2"),
            nested,
            Some(true),
        ),
        (
            folder,
            |files| files.link("outside/dir", "private"),
            "outside/dir/secret.txt",
            None,
        ),
        (
            folder,
            |files| files.link("outside/dir/nested.txt", "outside/a.txt"),
            nested,
            Some(true),
        ),
        (
            "outside/a.txt",
            |files| files.link("outside/a.txt", "outside/b.txt"),
            "outside/a.txt",
            Some(true),
        ),
        (
            "outside/a.txt",
            |files| {
                fs::remove_file(files.path("outside/a.txt")).unwrap();
                fs::rename(files.path("outside/dir2"), files.path("outside/a.txt")).unwrap();
            },
            "outside/a.txt",
            Some(true),
        ),
    ];
    for (index, (scope, change, later, asks)) in cases.into_iter().enumerate() {
        let case = format!("case {index}: {scope} then {later}");
        let route = ROUTES[index % ROUTES.len()];
        let files = Files::new();
        let first = search("first", "x", &files.text(scope));
        let parent = with_scope(&files, route, first).await;
        change(&files);
        let use_path = if files.path(later).is_dir() {
            list
        } else {
            read
        };
        let turns = vec![vec![use_path("later", &files.text(later))]];
        let mut session = start_child(&files, &parent, route, turns).await;
        let asked = deny_all(&mut session, route).await;
        match asks {
            Some(true) => assert_eq!(asked, ["later"], "{case}"),
            Some(false) => {
                assert_eq!(asked, Vec::<String>::new(), "{case}");
                assert_eq!(session.result("later"), None, "{case}");
            }
            None => {
                assert_eq!(asked, Vec::<String>::new(), "{case}");
                session.assert_refused("later", PROTECTED, &case);
            }
        }
    }
}

#[tokio::test]
async fn agents_of_one_session_share_scopes_and_other_sessions_do_not() {
    let files = Files::new();
    let nested = || vec![vec![read("later", &files.text("outside/dir/nested.txt"))]];
    let store = files.new_store();
    let mut parent = files
        .session_in(
            &store,
            Route::Batch,
            context(&files, ReadScopeDisplay::Shown),
            vec![vec![list("first", &files.text("outside/dir"))]],
        )
        .await;
    let request = parent.request().await;
    parent
        .answer(Route::Batch, &request, ApprovalDecision::AllowSession)
        .await;
    parent.finish().await;

    let mut child = start_child(&files, &parent, Route::Child, nested()).await;
    assert_eq!(
        deny_all(&mut child, Route::Child).await,
        Vec::<String>::new()
    );
    assert_eq!(child.outcome("later"), Ok("nested\n"));

    // What a child was allowed holds for the rest of the session as well.
    let other = vec![vec![list("other", &files.text("outside/dir2"))]];
    let mut child = start_child(&files, &parent, Route::Child, other).await;
    let request = child.request().await;
    child
        .answer(Route::Child, &request, ApprovalDecision::AllowSession)
        .await;
    child.finish().await;
    let turns = vec![vec![read("later", &files.text("outside/dir2/nested.txt"))]];
    let mut sibling = start_child(&files, &parent, Route::Batch, turns).await;
    assert_eq!(
        deny_all(&mut sibling, Route::Batch).await,
        Vec::<String>::new()
    );

    let mut unrelated = start(&files, Route::Batch, nested()).await;
    assert_eq!(deny_all(&mut unrelated, Route::Batch).await, ["later"]);

    parent.stop().await;
    assert_eq!(stored_rows(&store).await, 0);
    let mut resumed = files
        .session_in(
            &store,
            Route::Batch,
            context(&files, ReadScopeDisplay::Shown),
            nested(),
        )
        .await;
    assert_eq!(deny_all(&mut resumed, Route::Batch).await, ["later"]);
}

#[tokio::test]
async fn a_write_allowed_to_one_agent_is_not_allowed_to_its_child() {
    let files = Files::new();
    let new = files.text("outside/new.txt");
    let mut parent = start(&files, Route::Batch, vec![vec![write("c", &new)]]).await;
    assert_eq!(allow_all(&mut parent, Route::Batch).await, 1);
    fs::remove_file(&new).unwrap();
    let turns = vec![vec![write("c", &new)]];
    let mut child = start_child(&files, &parent, Route::Child, turns).await;
    assert_eq!(deny_all(&mut child, Route::Child).await, ["c"]);
    child.assert_refused("c", DENIED, "the child");
    assert!(!Path::new(&new).exists());
}

#[tokio::test]
async fn a_scope_is_not_told_to_the_model() {
    let files = Files::new();
    let mut session = start(
        &files,
        Route::Batch,
        vec![
            vec![list("first", &files.text("outside/dir"))],
            vec![read("later", &files.text("outside/dir/nested.txt"))],
        ],
    )
    .await;
    let request = session.request().await;
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowSession)
        .await;
    session.finish().await;
    let requests = session.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(request[0], requests[0][0]);
    }
}

#[tokio::test]
async fn one_answer_for_the_session_leaves_the_other_answers_of_a_response_alone() {
    let files = Files::new();
    let mut session = start(
        &files,
        Route::PerCall,
        vec![vec![
            list("allowed", &files.text("outside/dir")),
            read("denied", &files.text("outside/dir/nested.txt")),
        ]],
    )
    .await;
    let request = session.request().await;
    session
        .answer_call(&request, "allowed", ApprovalDecision::AllowSession)
        .await;
    session
        .answer_call(&request, "denied", ApprovalDecision::Deny)
        .await;
    session.finish().await;
    assert_eq!(session.result("allowed"), None);
    session.assert_refused("denied", DENIED, "the other call");
}

/// The actor skips the question for a covered read. Were the path swapped
/// before the call runs, only this check would be left.
#[tokio::test]
async fn a_call_nobody_was_asked_about_runs_only_if_a_scope_covers_it_then() {
    let files = Files::new();
    let first = list("first", &files.text("outside/dir"));
    let session = with_scope(&files, Route::Batch, first).await;
    for (call, runs) in [
        (read("c", &files.text("outside/dir/nested.txt")), true),
        (read("c", &files.text("outside/dir2/nested.txt")), false),
        (write("c", &files.text("outside/dir/new.txt")), false),
    ] {
        let case = format!("{} {}", call.name, call.args.raw());
        let result = session
            .runner
            .tools
            .execute_call(
                &call,
                &session.runner.execution_context,
                ExecutionGrant::sandboxed(),
            )
            .await;
        match result {
            Ok(_) => assert!(runs, "{case}"),
            Err(error) => {
                assert!(!runs, "{case}: {error}");
                assert_eq!(error.kind(), "external_approval_required", "{case}");
            }
        }
    }
    assert!(!files.path("outside/dir/new.txt").exists());
}

const SECRET: &str = "credential-content-3b7e";
const STORE_FOLDERS: [&str; 6] = [".ssh", ".aws", ".gnupg", ".config/gh", ".docker", ".kube"];

/// Fills the home directory with every credential store, Pluto's own state,
/// and files that a folder approval does cover.
fn fill_home(files: &Files) -> Vec<PathBuf> {
    let home = files.path("home");
    let put = |path: PathBuf, text: String| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let mut stores: Vec<PathBuf> = credential_paths(&home).collect();
    for store in &stores {
        let is_folder = STORE_FOLDERS.iter().any(|name| store.ends_with(name));
        let file = if is_folder {
            store.join("inner/key")
        } else {
            store.clone()
        };
        put(file, format!("needle {SECRET}"));
    }
    stores.extend(protected_state_roots(&home));
    put(home.join(".pluto/auth.json"), format!("needle {SECRET}"));
    for path in [
        "notes.txt",
        ".hidden.txt",
        ".config/ok.txt",
        ".cargo/config.toml",
        "docs/.ssh/ok.txt",
        "docs/.netrc",
    ] {
        put(home.join(path), "needle visible".to_string());
    }
    let links = home.join("links");
    fs::create_dir(&links).unwrap();
    symlink(home.join(".ssh"), links.join("to_folder")).unwrap();
    symlink(home.join(".netrc"), links.join("to_file")).unwrap();
    symlink(home.join(".pluto"), links.join("to_pluto")).unwrap();
    fs::hard_link(home.join(".netrc"), links.join("same_file")).unwrap();
    stores
}

fn home_context(files: &Files) -> ExecutionContext {
    let mut protected = protected_state_roots(&files.path("home"));
    protected.push(files.path("private"));
    context(files, ReadScopeDisplay::Shown).with_protected_roots(protected)
}

/// The paths in the result of a listing or a search.
fn paths_in(output: &str) -> Vec<PathBuf> {
    let result: Value = serde_json::from_str(output).unwrap();
    let entries = result.get("entries").or(result.get("matches")).unwrap();
    entries
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            let entry = entry.as_str().unwrap();
            let end = entry.find(['\t', ':']).unwrap_or(entry.len());
            PathBuf::from(entry[..end].trim_end_matches('/'))
        })
        .collect()
}

fn is_marked_incomplete(output: &str) -> bool {
    output.contains("credential files")
}

/// Runs one call that must ask, allows it, and gives its result.
async fn allowed(files: &Files, context: ExecutionContext, call: ToolCall) -> String {
    let id = call.id.as_str().to_string();
    let case = format!("{} {}", call.name, call.args.raw());
    let mut session = files
        .session_in(&files.new_store(), Route::Batch, context, vec![vec![call]])
        .await;
    assert_eq!(allow_all(&mut session, Route::Batch).await, 1, "{case}");
    match session.outcome(&id) {
        Ok(output) => output.to_string(),
        Err(error) => panic!("{case}: {error}"),
    }
}

fn assert_left_out(output: &str, root: &Path, stores: &[PathBuf], case: &str) {
    assert!(!output.contains(SECRET), "{case}: {output}");
    for path in paths_in(output) {
        // Shown under the second name of the folder, if that was asked for.
        let path = match path.strip_prefix("/System/Volumes/Data") {
            Ok(rest) => Path::new("/").join(rest),
            Err(_) => path,
        };
        let lower = PathBuf::from(path.to_str().unwrap().to_lowercase());
        assert!(
            !stores
                .iter()
                .any(|store| { lower.starts_with(store.to_str().unwrap().to_lowercase()) }),
            "{case}: {}",
            path.display()
        );
    }
    let holds_store = stores.iter().any(|store| store.starts_with(root));
    assert_eq!(
        is_marked_incomplete(output),
        holds_store,
        "{case}: {output}"
    );
}

#[tokio::test]
async fn an_approved_folder_leaves_out_credentials_and_pluto_state() {
    let files = Files::new();
    let stores = fill_home(&files);
    symlink(files.path("home"), files.path("work/to_home")).unwrap();
    let home = files.text("home");
    // Case only matters where the file system ignores it.
    #[cfg(target_os = "macos")]
    for (from, to) in [
        (".ssh", ".SSH"),
        (".netrc", ".NetRC"),
        (".config/gh", ".config/GH"),
    ] {
        let home = files.path("home");
        fs::rename(home.join(from), home.join("renaming")).unwrap();
        fs::rename(home.join("renaming"), home.join(to)).unwrap();
    }

    let mut roots = vec![
        (home.clone(), files.path("home")),
        ("to_home".to_string(), files.path("home")),
        (files.text("home/.config"), files.path("home/.config")),
        (files.text("home/.cargo"), files.path("home/.cargo")),
        (files.text("home/links"), files.path("home/links")),
        (files.text("home/docs"), files.path("home/docs")),
    ];
    if cfg!(target_os = "macos") {
        roots.push((format!("/System/Volumes/Data{home}"), files.path("home")));
        roots.push((home.to_uppercase(), files.path("home")));
    }
    for (raw, root) in roots {
        for include_ignored in [false, true] {
            let call = call(
                "c",
                "list_directory",
                json!({"absolute_path": raw, "max_depth": 8, "include_ignored": include_ignored}),
            );
            let case = format!("list {raw}, include_ignored {include_ignored}");
            let output = allowed(&files, home_context(&files), call).await;
            // The hard link in `links` is a store by its other name.
            let mut stores = stores.clone();
            stores.push(files.path("home/links/same_file"));
            assert_left_out(&output, &root, &stores, &case);
            if include_ignored && root == files.path("home") {
                let shown = paths_in(&output);
                for visible in [
                    "notes.txt",
                    ".hidden.txt",
                    ".config/ok.txt",
                    ".cargo/config.toml",
                    "docs/.ssh/ok.txt",
                    "docs/.netrc",
                    "links/to_folder",
                ] {
                    assert!(
                        shown.iter().any(|path| path.ends_with(visible)),
                        "{case}: {visible} is missing from {output}"
                    );
                }
                assert!(
                    !shown.iter().any(|path| path.ends_with("same_file")),
                    "{case}"
                );
            }
        }
        for glob in [
            None,
            Some("**/*"),
            Some("**/key"),
            Some(".ssh/**"),
            Some("**/.netrc"),
            Some("**/same_file"),
            Some("**/auth.json"),
            Some("!notes.txt"),
        ] {
            let call = call(
                "c",
                "search_files",
                json!({"pattern": "needle", "path": raw, "glob": glob}),
            );
            let case = format!("search {raw} for {glob:?}");
            let output = allowed(&files, home_context(&files), call).await;
            assert!(!output.contains(SECRET), "{case}: {output}");
            if glob == Some("**/*") {
                let mut stores = stores.clone();
                stores.push(files.path("home/links/same_file"));
                assert_left_out(&output, &root, &stores, &case);
                assert!(
                    output.contains("needle visible") || root.ends_with("links"),
                    "{case}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_credential_store_named_directly_asks_and_is_then_read() {
    let files = Files::new();
    let stores = fill_home(&files);
    for store in credential_paths(&files.path("home")) {
        let path = store.to_str().unwrap();
        let mut calls = vec![search("c", "needle", path)];
        if store.is_dir() {
            calls.push(list("c", path));
            calls.push(search("c", "needle", &format!("{path}/inner")));
            calls.push(read("c", &format!("{path}/inner/key")));
        } else {
            calls.push(read("c", path));
        }
        for call in calls {
            let case = format!("{} {}", call.name, call.args.raw());
            let shows = if call.name == "list_directory" {
                "inner/key"
            } else {
                SECRET
            };
            let output = allowed(&files, home_context(&files), call).await;
            assert!(output.contains(shows), "{case}: {output}");
        }
    }

    // Pluto's own state has no approval at all.
    let turns = vec![vec![
        read("file", &files.text("home/.pluto/auth.json")),
        list("folder", &files.text("home/.pluto")),
    ]];
    let mut session = files
        .session_in(
            &files.new_store(),
            Route::Batch,
            home_context(&files),
            turns,
        )
        .await;
    session.finish().await;
    session.assert_refused("file", PROTECTED, "a state file");
    session.assert_refused("folder", PROTECTED, "the state folder");
    assert!(stores.contains(&files.path("home/.pluto")));
}

#[tokio::test]
async fn a_folder_scope_never_answers_for_the_credentials_in_it() {
    let files = Files::new();
    let stores = fill_home(&files);
    let text = |path: &str| files.text(path);
    let protected = files.path("home/.config/state");
    fs::create_dir(&protected).unwrap();
    fs::write(protected.join("secret"), SECRET).unwrap();
    let context = home_context(&files);
    let mut roots = context.protected_roots().to_vec();
    roots.push(protected);
    let context = context.with_protected_roots(roots);
    let turns = vec![
        vec![list("first", &text("home/.config"))],
        vec![read("ok", &text("home/.config/ok.txt"))],
        vec![search("rest", "needle", &text("home/.config"))],
        vec![read("key", &text("home/.config/gh/inner/key"))],
        vec![list("store", &text("home/.config/gh"))],
        vec![search("in_store", "needle", &text("home/.config/gh/inner"))],
        vec![write("write", &text("home/.config/gh/inner/key"))],
        vec![read("state", &text("home/.config/state/secret"))],
        #[cfg(target_os = "macos")]
        vec![read("case", &text("home/.config/GH/inner/KEY"))],
    ];
    let mut session = files
        .session_in(&files.new_store(), Route::Batch, context, turns)
        .await;
    let request = session.request().await;
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowSession)
        .await;
    let mut asked = Vec::new();
    while let Step::Asked(request) = session.step().await {
        assert_eq!(shown_scope(&request), None);
        asked.push(request.calls[0].id.clone());
        session
            .answer(Route::Batch, &request, ApprovalDecision::Deny)
            .await;
    }
    let mut expected = vec!["key", "store", "in_store", "write"];
    if cfg!(target_os = "macos") {
        expected.push("case");
    }
    assert_eq!(asked, expected);
    session.assert_refused("state", PROTECTED, "a protected folder in the scope");
    assert_eq!(session.outcome("ok"), Ok("needle visible"));
    for id in ["first", "rest"] {
        let output = session.outcome(id).unwrap();
        assert_left_out(output, &files.path("home/.config"), &stores, id);
    }
    assert!(!session.seen.contains(SECRET));
}

/// The usual layout of a repository for settings files.
#[tokio::test]
async fn a_credential_store_that_is_a_link_is_also_left_out_where_it_leads() {
    let files = Files::new();
    fill_home(&files);
    fs::create_dir(files.path("home/dotfiles")).unwrap();
    fs::write(files.path("home/dotfiles/ok.txt"), "needle visible").unwrap();
    for (store, kept_in) in [
        ("home/.aws", "home/dotfiles/aws"),
        ("home/.npmrc", "home/dotfiles/npmrc"),
    ] {
        fs::rename(files.path(store), files.path(kept_in)).unwrap();
        symlink(files.path(kept_in), files.path(store)).unwrap();
    }
    let dotfiles = files.text("home/dotfiles");
    let turns = vec![
        vec![list("list", &dotfiles)],
        vec![search("search", "needle", &dotfiles)],
        vec![read("folder", &format!("{dotfiles}/aws/inner/key"))],
        vec![read("file", &format!("{dotfiles}/npmrc"))],
        vec![read("by_store", &files.text("home/.npmrc"))],
    ];
    let mut session = files
        .session_in(
            &files.new_store(),
            Route::Batch,
            home_context(&files),
            turns,
        )
        .await;
    let request = session.request().await;
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowSession)
        .await;
    assert_eq!(
        deny_all(&mut session, Route::Batch).await,
        ["folder", "file", "by_store"]
    );
    for id in ["list", "search"] {
        let output = session.outcome(id).unwrap();
        assert_eq!(
            paths_in(output),
            [files.path("home/dotfiles/ok.txt")],
            "{id}"
        );
        assert!(is_marked_incomplete(output), "{id}");
    }
}

#[tokio::test]
async fn a_credential_store_created_during_a_walk_is_left_out() {
    let files = Files::new();
    let config = files.path("home/.config");
    fs::create_dir(&config).unwrap();
    fs::write(config.join("ok.txt"), "needle visible").unwrap();
    for tool in ["list", "search"] {
        let path = files.text("home");
        let call = match tool {
            "list" => list("c", &path),
            _ => search("c", "needle", &path),
        };
        let store = config.join("gh");
        race::at(Moment::Enter, &config, move || {
            fs::create_dir(&store).unwrap();
            fs::write(store.join("key"), format!("needle {SECRET}")).unwrap();
        });
        let output = allowed(&files, home_context(&files), call).await;
        assert!(!race::is_waiting(&files.root), "{tool}");
        assert!(output.contains("ok.txt"), "{tool}: {output}");
        assert!(!output.contains(".config/gh"), "{tool}: {output}");
        assert!(is_marked_incomplete(&output), "{tool}: {output}");
        fs::remove_dir_all(config.join("gh")).unwrap();
    }
}

/// An ignore file is read without being asked for, so it must not reach what
/// the approval of the folder does not cover, or wait for a writer.
#[tokio::test]
async fn an_ignore_file_that_is_a_link_a_fifo_or_a_credential_is_not_used() {
    type Make = fn(&Files, &Path);
    let makes: [Make; 4] = [
        |files, path| symlink(files.path("private/rules"), path).unwrap(),
        |_, path| make_fifo(path),
        |files, path| fs::hard_link(files.path("home/.npmrc"), path).unwrap(),
        |_, path| fs::write(path, "nested.txt\n").unwrap(),
    ];
    for (index, make) in makes.into_iter().enumerate() {
        let files = Files::new();
        for rules in ["private/rules", "home/.npmrc"] {
            fs::write(files.path(rules), "nested.txt\n").unwrap();
        }
        make(&files, &files.path("outside/dir/.ignore"));
        let call = call(
            "c",
            "list_directory",
            json!({"absolute_path": files.text("outside/dir")}),
        );
        let output = allowed(&files, home_context(&files), call).await;
        let is_plain_file = index == 3;
        assert_eq!(
            output.contains("nested.txt"),
            !is_plain_file,
            "case {index}: {output}"
        );
    }
}

/// A skill opens through its own tools and a cache once it is configured.
/// Neither makes the path readable.
#[tokio::test]
async fn a_skill_or_a_dependency_cache_is_not_readable_by_its_path() {
    let files = Files::new();
    let skill = files.path("home/.claude/skills/foo/SKILL.md");
    let cache = files.path("home/.cargo/registry/src/crate-1.0/lib.rs");
    for (path, text) in [
        (
            &skill,
            "---\nname: foo\ndescription: A skill.\n---\nSteps.\n",
        ),
        (&cache, "a crate\n"),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let loaded = skills::load(&SkillRoots {
        workspace: files.path("work"),
        extra_roots: Vec::new(),
        protected: Vec::new(),
        sources: PromptSourcePaths {
            pluto_home: None,
            home_dir: Some(files.path("home")),
        },
    });
    let mut tools = file_tools();
    crate::tools::skills::register(&mut tools, &Arc::new(loaded.catalog));
    let turns = vec![vec![
        call("tool", "load_skill", json!({"name": "foo"})),
        read("skill", skill.to_str().unwrap()),
        read("cache", cache.to_str().unwrap()),
    ]];
    let context = context(&files, ReadScopeDisplay::Shown);
    let mut session =
        Session::launch(Route::Batch, &files.new_store(), context, tools, &[], turns).await;
    assert_eq!(
        deny_all(&mut session, Route::Batch).await,
        ["skill", "cache"]
    );
    assert!(session.outcome("tool").unwrap().contains("Steps."));
}

/// Neither the workspace nor a configured read root changes what it allows
/// because a credential store lies in it.
#[tokio::test]
async fn a_configured_root_still_allows_the_credentials_in_it() {
    let files = Files::new();
    fill_home(&files);
    let context = home_context(&files).with_read_roots(vec![files.path("home/.config")]);
    let turns = vec![vec![
        read("key", &files.text("home/.config/gh/inner/key")),
        search("search", "needle", &files.text("home/.config")),
    ]];
    let mut session = files
        .session_in(&files.new_store(), Route::Batch, context, turns)
        .await;
    session.finish().await;
    for id in ["key", "search"] {
        assert!(session.outcome(id).unwrap().contains(SECRET), "{id}");
    }
}

#[tokio::test]
async fn without_a_home_directory_no_folder_is_read_and_no_scope_is_offered() {
    let files = Files::new();
    let context = ExecutionContext::with_test_policy(files.path("work"))
        .with_external_access(ExternalAccessMode::ScopedApprovalInteractive)
        .with_read_scope_display(ReadScopeDisplay::Shown);
    let turns = vec![
        vec![list("list", &files.text("outside/dir"))],
        vec![search("search", "a", &files.text("outside/dir"))],
        vec![read("read", &files.text("outside/a.txt"))],
    ];
    let mut session = files
        .session_in(&files.new_store(), Route::Batch, context, turns)
        .await;
    let request = session.request().await;
    assert_eq!(request.calls[0].id, "read");
    assert_eq!(shown_scope(&request), None);
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowOnce)
        .await;
    session.finish().await;
    for id in ["list", "search"] {
        session.assert_refused(id, "there is no home directory", id);
    }
    assert_eq!(session.outcome("read"), Ok("a\n"));
}

#[tokio::test]
async fn a_walk_says_that_it_left_out_folders_it_could_not_read() {
    let files = Files::new();
    let locked = files.path("outside/dir/locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("nested.txt"), "nested\n").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // One walk keeps 100 folders open, the first of them its root.
    let last_open = files.path("outside/dir2").join(vec!["d"; 99].join("/"));
    let too_deep = last_open.join("d");
    fs::create_dir_all(&too_deep).unwrap();
    for folder in [&last_open, &too_deep] {
        fs::write(folder.join("f"), "nested\n").unwrap();
    }

    let search_in = async |path: &str| {
        let context = context(&files, ReadScopeDisplay::Shown);
        allowed(&files, context, search("c", "nested", &files.text(path))).await
    };
    let locked_output = search_in("outside/dir").await;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let deep_output = search_in("outside/dir2").await;

    assert_eq!(
        paths_in(&locked_output),
        [files.path("outside/dir/nested.txt")]
    );
    assert!(is_marked_incomplete(&locked_output));
    let found = paths_in(&deep_output);
    assert!(found.contains(&last_open.join("f")), "{deep_output}");
    assert!(!found.contains(&too_deep.join("f")), "{deep_output}");
    assert!(is_marked_incomplete(&deep_output));
}
