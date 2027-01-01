//! Requests for external files, made by the real filesystem tools and carried
//! by the real actor: what is asked, and which calls an answer reaches.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::approval_tests::{DENIED, Request, Route, SESSION, Session, Step};
use crate::access::ExternalAccessMode;
use crate::agent::{AgentState, ApprovalDecision, ExternalFilesView};
use crate::history::{History, SessionSelector};
use crate::providers::{ToolCall, ToolCallId};
use crate::registry::{Named, Registry};
use crate::tools::fs::{EditFileTool, ListDirectoryTool, ReadFileTool, WriteFileTool};
use crate::tools::search::SearchFilesTool;
use crate::tools::{
    ApprovalPolicy, ApprovalReason, ExecutionContext, ExecutionGrant, ExecutionPolicy,
    ExecutionRequirement, ExternalAction, ExternalOperation, GrantKey, HostApprovalReason, Tool,
    ToolOutput, ToolRegistry,
};

pub(super) const MISMATCH: &str = "is not what was approved";
pub(super) const PROTECTED: &str = "is inside a protected path";
const UNRESOLVED: &str = "Unable to resolve";

pub(super) const ROUTES: [Route; 3] = [Route::Batch, Route::PerCall, Route::Child];

/// `work` is the workspace, `shared` an extra read root, `private` protected,
/// `missing/Task` protected but not there yet, and `home` the home directory.
/// `outside` is none of these.
pub(super) struct Files {
    pub(super) root: PathBuf,
    _dir: TempDir,
}

impl Files {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for (path, text) in [
            ("home/notes.txt", "notes\n"),
            ("work/in.txt", "inside\n"),
            ("outside/a.txt", "a\n"),
            ("outside/b.txt", "b\n"),
            ("outside/dir/nested.txt", "nested\n"),
            ("outside/dir2/nested.txt", "nested 2\n"),
            ("shared/lib.txt", "lib\n"),
            ("private/secret.txt", "secret\n"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fs::create_dir(root.join("missing")).unwrap();
        fs::create_dir(root.join("stores")).unwrap();
        let files = Self { root, _dir: dir };
        files.link("work/link", "outside/a.txt");
        files.link("work/linkdir", "outside/dir");
        files.link("work/to_secret", "private/secret.txt");
        files.link("work/to_private", "private");
        files.link("work/dangling", "outside/nothing");
        files
    }

    pub(super) fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    pub(super) fn text(&self, relative: &str) -> String {
        self.path(relative).to_str().unwrap().to_string()
    }

    /// Point `link` at `target`, replacing what is there.
    pub(super) fn link(&self, link: &str, target: &str) {
        let link = self.path(link);
        if link.is_dir() && !link.is_symlink() {
            fs::remove_dir_all(&link).unwrap();
        } else if link.is_symlink() || link.exists() {
            fs::remove_file(&link).unwrap();
        }
        symlink(self.path(target), link).unwrap();
    }

    pub(super) fn context(
        &self,
        mode: ExternalAccessMode,
        policy: ApprovalPolicy,
    ) -> ExecutionContext {
        let execution_policy = ExecutionPolicy::default();
        execution_policy.set_approval(policy);
        ExecutionContext::with_policy(self.path("work"), execution_policy)
            .with_read_roots(vec![self.path("shared")])
            .with_protected_roots(vec![self.path("private"), self.path("missing/Task")])
            .with_home_dir(&self.path("home"))
            .with_external_access(mode)
    }

    pub(super) async fn session(&self, route: Route, turns: Vec<Vec<ToolCall>>) -> Session {
        self.session_with(
            route,
            ExternalAccessMode::ScopedApprovalInteractive,
            ApprovalPolicy::Ask,
            turns,
        )
        .await
    }

    async fn session_with(
        &self,
        route: Route,
        mode: ExternalAccessMode,
        policy: ApprovalPolicy,
        turns: Vec<Vec<ToolCall>>,
    ) -> Session {
        let context = self.context(mode, policy);
        self.session_in(&self.new_store(), route, context, turns)
            .await
    }

    pub(super) fn new_store(&self) -> PathBuf {
        tempfile::tempdir_in(self.path("stores")).unwrap().keep()
    }

    pub(super) async fn session_in(
        &self,
        store: &Path,
        route: Route,
        context: ExecutionContext,
        turns: Vec<Vec<ToolCall>>,
    ) -> Session {
        Session::launch(route, store, context, file_tools(), &[], turns).await
    }

    /// Everything on disk except the session stores.
    pub(super) fn snapshot(&self) -> BTreeMap<PathBuf, String> {
        Self::snapshot_of(&self.root)
    }

    pub(super) fn snapshot_of(root: &Path) -> BTreeMap<PathBuf, String> {
        fn visit(dir: &Path, seen: &mut BTreeMap<PathBuf, String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.ends_with("stores") {
                    continue;
                }
                let content = if path.is_symlink() {
                    format!("-> {}", fs::read_link(&path).unwrap().display())
                } else if path.is_dir() {
                    visit(&path, seen);
                    "directory".to_string()
                } else if path.is_file() {
                    fs::read_to_string(&path).unwrap()
                } else {
                    "special".to_string()
                };
                seen.insert(path, content);
            }
        }
        let mut seen = BTreeMap::new();
        visit(root, &mut seen);
        seen
    }
}

pub(super) fn file_tools() -> ToolRegistry {
    let mut tools: ToolRegistry = Registry::new();
    tools.add(Arc::new(ReadFileTool));
    tools.add(Arc::new(ListDirectoryTool));
    tools.add(Arc::new(SearchFilesTool));
    tools.add(Arc::new(EditFileTool));
    tools.add(Arc::new(WriteFileTool));
    tools
}

pub(super) fn call(id: &str, tool: &str, args: Value) -> ToolCall {
    ToolCall {
        id: ToolCallId::from(id),
        name: tool.to_string(),
        args: args.to_string().into(),
    }
}

pub(super) fn read(id: &str, path: &str) -> ToolCall {
    call(id, "read_file", json!({"absolute_path": path}))
}

pub(super) fn list(id: &str, path: &str) -> ToolCall {
    call(
        id,
        "list_directory",
        json!({"absolute_path": path, "max_depth": 8, "include_ignored": true}),
    )
}

pub(super) fn search(id: &str, pattern: &str, path: &str) -> ToolCall {
    call(
        id,
        "search_files",
        json!({"pattern": pattern, "path": path, "glob": "**/*"}),
    )
}

pub(super) fn write(id: &str, path: &str) -> ToolCall {
    call(
        id,
        "write_file",
        json!({"absolute_path": path, "content": "changed\n"}),
    )
}

fn edits() -> Value {
    json!([{"old_text": "a", "new_text": "changed"}])
}

/// Replaces the first `a` of a file.
pub(super) fn edit(id: &str, path: &str) -> ToolCall {
    call(
        id,
        "edit_file",
        json!({"absolute_path": path, "edits": edits()}),
    )
}

pub(super) fn edit_files(id: &str, paths: &[&str]) -> ToolCall {
    let files: Vec<_> = paths
        .iter()
        .map(|path| json!({"absolute_path": path, "edits": edits()}))
        .collect();
    call(id, "edit_file", json!({"files": files}))
}

/// Argument, raw text, canonical path, and whether it exists.
type Shown = (String, String, PathBuf, bool);

fn shown(view: &ExternalFilesView) -> Vec<Shown> {
    view.targets
        .iter()
        .map(|target| {
            (
                target.argument.to_string(),
                target.raw.clone(),
                target.path.clone(),
                target.exists,
            )
        })
        .collect()
}

/// Every external call the tools accept, and what the user must be told.
fn external_calls(files: &Files) -> Vec<(ToolCall, ExternalOperation, Vec<Shown>)> {
    use ExternalOperation::{Read, Write};

    let one = |argument: &str, raw: &str, path: &str, exists| {
        vec![(
            argument.to_string(),
            raw.to_string(),
            files.path(path),
            exists,
        )]
    };
    let path = "absolute_path";
    let (a, b, dir) = (
        files.text("outside/a.txt"),
        files.text("outside/b.txt"),
        files.text("outside/dir"),
    );
    let (new, deep) = (
        files.text("outside/new.txt"),
        files.text("outside/x/y/new.txt"),
    );
    let library = files.text("shared/lib.txt");
    let new_library = files.text("shared/new.txt");
    let linked = files.text("work/link");
    vec![
        (read("c", &a), Read, one(path, &a, "outside/a.txt", true)),
        (
            read("c", "link"),
            Read,
            one(path, "link", "outside/a.txt", true),
        ),
        (
            read("c", &linked),
            Read,
            one(path, &linked, "outside/a.txt", true),
        ),
        (
            read("c", "linkdir/nested.txt"),
            Read,
            one(path, "linkdir/nested.txt", "outside/dir/nested.txt", true),
        ),
        (read("c", &dir), Read, one(path, &dir, "outside/dir", true)),
        (read("c", "/"), Read, one(path, "/", "/", true)),
        (
            call("c", "list_directory", json!({"absolute_path": dir})),
            Read,
            one(path, &dir, "outside/dir", true),
        ),
        (
            call("c", "list_directory", json!({"absolute_path": "/"})),
            Read,
            one(path, "/", "/", true),
        ),
        (
            call(
                "c",
                "search_files",
                json!({"pattern": "a", "path": "linkdir"}),
            ),
            Read,
            one("path", "linkdir", "outside/dir", true),
        ),
        (edit("c", &a), Write, one(path, &a, "outside/a.txt", true)),
        (
            edit("c", &library),
            Write,
            one(path, &library, "shared/lib.txt", true),
        ),
        (
            call(
                "c",
                "edit_file",
                json!({"absolute_path": a, "edits": edits(), "preview": true}),
            ),
            Write,
            one(path, &a, "outside/a.txt", true),
        ),
        // Order, a repeated path, two names for one file, and a workspace
        // file, which is not listed.
        (
            edit_files("c", &[&b, "in.txt", &a, "link", &b]),
            Write,
            [
                (0, b.as_str(), "outside/b.txt"),
                (2, a.as_str(), "outside/a.txt"),
                (3, "link", "outside/a.txt"),
                (4, b.as_str(), "outside/b.txt"),
            ]
            .map(|(index, raw, path)| {
                (
                    format!("files[{index}].absolute_path"),
                    raw.to_string(),
                    files.path(path),
                    true,
                )
            })
            .to_vec(),
        ),
        (write("c", &a), Write, one(path, &a, "outside/a.txt", true)),
        (
            write("c", &new),
            Write,
            one(path, &new, "outside/new.txt", false),
        ),
        (
            write("c", &deep),
            Write,
            one(path, &deep, "outside/x/y/new.txt", false),
        ),
        (
            write("c", "linkdir/new.txt"),
            Write,
            one(path, "linkdir/new.txt", "outside/dir/new.txt", false),
        ),
        (
            write("c", &dir),
            Write,
            one(path, &dir, "outside/dir", true),
        ),
        (write("c", "/"), Write, one(path, "/", "/", true)),
        (
            write("c", &new_library),
            Write,
            one(path, &new_library, "shared/new.txt", false),
        ),
    ]
}

fn described(call: &ToolCall) -> String {
    format!("{} {}", call.name, call.args.raw())
}

fn assert_asks_for(request: &Request, operation: ExternalOperation, targets: &[Shown], case: &str) {
    assert_eq!(request.calls.len(), 1, "{case}");
    let waiting = &request.calls[0];
    assert_eq!(waiting.reason, ApprovalReason::from(operation), "{case}");
    let view = waiting.external_files().unwrap();
    assert_eq!(view.operation(), operation, "{case}");
    assert_eq!(shown(view), targets, "{case}");
}

#[tokio::test]
async fn a_request_says_what_the_call_would_do_with_what_is_there() {
    let files = Files::new();
    fs::create_dir(files.path("home/.ssh")).unwrap();
    fs::write(files.path("home/.ssh/key"), "key\n").unwrap();
    let write_as = |mode: &str, path: &str| {
        call(
            "c",
            "write_file",
            json!({"absolute_path": files.text(path), "content": "x", "mode": mode}),
        )
    };
    let preview = call(
        "c",
        "edit_file",
        json!({"absolute_path": files.text("outside/a.txt"), "edits": edits(), "preview": true}),
    );
    use ExternalAction::{Append, Create, Edit, PreviewEdit, ReadFile, ReadFolder, Replace};
    let (a, dir) = ("outside/a.txt", "outside/dir");
    for (call, action, missing_folders, is_credential) in [
        (read("c", &files.text(a)), ReadFile, 0, false),
        (read("c", &files.text("home/.ssh/key")), ReadFile, 0, true),
        // Refused by the tool, which reads files only.
        (read("c", &files.text(dir)), ReadFile, 0, false),
        (list("c", &files.text(dir)), ReadFolder, 0, false),
        (list("c", &files.text(a)), ReadFile, 0, false),
        (list("c", &files.text("home")), ReadFolder, 0, false),
        (list("c", &files.text("home/.ssh")), ReadFolder, 0, true),
        (search("c", "a", &files.text(dir)), ReadFolder, 0, false),
        (search("c", "a", &files.text(a)), ReadFile, 0, false),
        (write("c", &files.text(a)), Replace, 0, false),
        (write("c", &files.text("outside/new")), Create, 0, false),
        (write("c", &files.text("outside/x/y/new")), Create, 2, false),
        (write_as("overwrite", a), Replace, 0, false),
        (write_as("create", a), Create, 0, false),
        (write_as("create", "outside/x/new"), Create, 1, false),
        (write_as("append", a), Append, 0, false),
        (write_as("append", "outside/new"), Append, 0, false),
        (write_as("create", "home/.ssh/x/new"), Create, 1, true),
        (edit("c", &files.text(a)), Edit, 0, false),
        (preview, PreviewEdit, 0, false),
    ] {
        let case = described(&call);
        let mut session = files.session(Route::Batch, vec![vec![call]]).await;
        let request = session.request().await;
        let view = request.calls[0].external_files().unwrap();
        assert_eq!(view.action, action, "{case}");
        assert_eq!(view.targets[0].missing_folders, missing_folders, "{case}");
        assert_eq!(view.targets[0].is_credential, is_credential, "{case}");
        session
            .answer(Route::Batch, &request, ApprovalDecision::Deny)
            .await;
        session.finish().await;
    }
}

/// Why an allowed call can still fail: a target may not be a regular file, an
/// edit anchor may be missing or ambiguous, or an overwrite may find a conflict.
const TOOL_REFUSALS: [&str; 5] = [
    "supports regular files only",
    "old_text not found",
    "no revision evidence",
    "appears twice in files",
    "the root directory is not a regular file",
];

#[tokio::test]
async fn an_allowed_external_call_asks_for_its_exact_files_and_touches_nothing_else() {
    for index in 0..external_calls(&Files::new()).len() {
        let files = Files::new();
        let (call, operation, targets) = external_calls(&files).swap_remove(index);
        let route = ROUTES[index % ROUTES.len()];
        let case = format!("{} by {route:?}", described(&call));
        let lists_the_real_root = call.name == "list_directory" && targets[0].1 == "/";
        let before = files.snapshot();
        let mut session = files.session(route, vec![vec![call]]).await;
        let request = session.request().await;
        assert_asks_for(&request, operation, &targets, &case);
        if lists_the_real_root {
            continue;
        }
        session
            .answer(route, &request, ApprovalDecision::AllowOnce)
            .await;
        session.finish().await;
        if let Err(error) = session.outcome("c") {
            assert!(
                TOOL_REFUSALS.iter().any(|refusal| error.contains(refusal)),
                "{case}: {error}"
            );
        }
        session.assert_no_rules(&case);

        let after = files.snapshot();
        for path in before.keys().chain(after.keys()) {
            let is_named = targets.iter().any(|(_, _, target, exists)| {
                path == target || (!exists && target.starts_with(path))
            });
            let may_change = operation == ExternalOperation::Write && is_named;
            assert!(
                may_change || before.get(path) == after.get(path),
                "{case} changed {}",
                path.display()
            );
        }
    }
}

#[tokio::test]
async fn auto_approve_still_asks_about_every_external_call() {
    let files = Files::new();
    for (index, (call, operation, targets)) in external_calls(&files).into_iter().enumerate() {
        let route = ROUTES[index % ROUTES.len()];
        let case = format!("{} by {route:?}", described(&call));
        let mut session = files
            .session_with(
                route,
                ExternalAccessMode::ScopedApprovalInteractive,
                ApprovalPolicy::AutoApprove,
                vec![vec![call]],
            )
            .await;
        let request = session.request().await;
        assert_asks_for(&request, operation, &targets, &case);
        session
            .answer(route, &request, ApprovalDecision::Deny)
            .await;
        session.finish().await;
        session.assert_refused("c", DENIED, &case);
    }
}

/// The refusal text is spelled out, because it is what every runtime that a
/// user can start answers with.
#[tokio::test]
async fn where_nobody_can_be_asked_the_tools_refuse_as_before() {
    let files = Files::new();
    let before = files.snapshot();
    let workspace = files.text("work");
    for (index, (call, operation, targets)) in external_calls(&files).into_iter().enumerate() {
        let case = described(&call);
        let mut session = files
            .session_with(
                ROUTES[index % ROUTES.len()],
                ExternalAccessMode::RejectOutsideConfiguredRoots,
                ApprovalPolicy::AutoApprove,
                vec![vec![call]],
            )
            .await;
        session.finish().await;
        let raw = &targets[0].1;
        let expected = match operation {
            ExternalOperation::Read => format!(
                "Permission denied: '{raw}' resolves outside configured read roots and external \
                 read is not allowed by current runtime policy (workspace root '{workspace}')"
            ),
            ExternalOperation::Write => {
                format!("Permission denied: '{raw}' resolves outside workspace root '{workspace}'")
            }
        };
        assert_eq!(
            session.result("c"),
            Some(format!("tool execution failed: {expected}").as_str()),
            "{case}"
        );
        assert_eq!(files.snapshot(), before, "{case}");
    }
}

#[tokio::test]
async fn paths_that_need_no_approval_do_not_ask() {
    let files = Files::new();
    let mut session = files
        .session(
            Route::Batch,
            vec![
                vec![
                    read("workspace", "in.txt"),
                    read("shared", &files.text("shared/lib.txt")),
                    call("list", "list_directory", json!({})),
                    call("search", "search_files", json!({"pattern": "inside"})),
                    write("new", "made/new.txt"),
                ],
                // The calls of one response run at the same time, and this one
                // needs the read to be finished.
                vec![call(
                    "edit",
                    "edit_file",
                    json!({"absolute_path": "in.txt", "edits": [
                        {"old_text": "inside", "new_text": "edited"}
                    ]}),
                )],
            ],
        )
        .await;
    session.finish().await;
    for id in ["workspace", "shared", "list", "search", "new", "edit"] {
        assert_eq!(session.result(id), None, "{id}");
    }
    let text = |path| fs::read_to_string(files.path(path)).unwrap();
    assert_eq!(text("work/in.txt"), "edited\n");
    assert_eq!(text("work/made/new.txt"), "changed\n");
}

#[tokio::test]
async fn a_call_that_can_never_run_fails_without_a_prompt() {
    let files = Files::new();
    fs::write(files.path("outside/plain"), "x").unwrap();
    files.link("outside/loose", "outside/nothing");
    let outside = files.text("outside/a.txt");
    let nothing = files.text("outside/nothing");
    let secret = files.text("private/secret.txt");
    let cases = [
        (call("c", "read_file", json!({})), "missing field"),
        (
            call(
                "c",
                "read_file",
                json!({"absolute_path": outside, "start_line": 0}),
            ),
            "start_line must be",
        ),
        (
            call(
                "c",
                "list_directory",
                json!({"absolute_path": "/", "max_depth": 9}),
            ),
            "max_depth must not",
        ),
        (
            call("c", "search_files", json!({"pattern": "", "path": "/"})),
            "pattern must not be empty",
        ),
        (
            call(
                "c",
                "write_file",
                json!({"absolute_path": outside, "content": "", "expected_sha256": "x"}),
            ),
            "64 hexadecimal",
        ),
        (
            call("c", "edit_file", json!({"files": []})),
            "files must not be empty",
        ),
        (
            call(
                "c",
                "edit_file",
                json!({"absolute_path": outside, "edits": edits(), "expected_sha256": "x"}),
            ),
            "64 hexadecimal",
        ),
        (read("c", ""), "path must not be empty"),
        (read("c", "../outside/a.txt"), "parent traversal"),
        (
            write("c", &files.text("work/../outside/a.txt")),
            "parent traversal",
        ),
        (
            edit_files("c", &[&outside, "../outside/b.txt"]),
            "parent traversal",
        ),
        (read("c", &nothing), UNRESOLVED),
        (edit("c", &nothing), UNRESOLVED),
        (edit_files("c", &[&outside, &nothing]), UNRESOLVED),
        // The link would send a write to `outside/nothing`.
        (write("c", &files.text("outside/loose")), UNRESOLVED),
        (write("c", &files.text("outside/loose/new.txt")), UNRESOLVED),
        (write("c", &files.text("outside/plain/new.txt")), UNRESOLVED),
        (read("c", &secret), PROTECTED),
        (read("c", "to_secret"), PROTECTED),
        (read("c", "to_private/secret.txt"), PROTECTED),
        (
            call(
                "c",
                "list_directory",
                json!({"absolute_path": files.text("private")}),
            ),
            PROTECTED,
        ),
        (
            call(
                "c",
                "search_files",
                json!({"pattern": "s", "path": "to_private"}),
            ),
            PROTECTED,
        ),
        (edit("c", &secret), PROTECTED),
        (edit_files("c", &[&outside, "to_secret"]), PROTECTED),
        (write("c", &secret), PROTECTED),
        (write("c", "to_private/new.txt"), PROTECTED),
        (write("c", &files.text("private/x/new.txt")), PROTECTED),
        (write("c", &files.text("missing/Task")), PROTECTED),
        (write("c", &files.text("missing/Task/x")), PROTECTED),
        // The directory does not exist, so nothing on disk corrects the case.
        (write("c", &files.text("missing/tASK/x")), PROTECTED),
        // The long s and the Kelvin sign, which macOS treats as `s` and `k`.
        #[cfg(target_os = "macos")]
        (write("c", &files.text("missing/Ta\u{17f}k/x")), PROTECTED),
        #[cfg(target_os = "macos")]
        (write("c", &files.text("missing/Tas\u{212a}/x")), PROTECTED),
        #[cfg(target_os = "macos")]
        (read("c", &files.text("PRIVATE/Secret.txt")), PROTECTED),
        // The same directory under a path that canonicalization keeps.
        #[cfg(target_os = "macos")]
        (
            read("c", &format!("/System/Volumes/Data{secret}")),
            PROTECTED,
        ),
        #[cfg(target_os = "macos")]
        (
            write(
                "c",
                &format!("/System/Volumes/Data{}", files.text("missing/task/x")),
            ),
            PROTECTED,
        ),
    ];
    #[cfg(target_os = "macos")]
    assert!(Path::new(&format!("/System/Volumes/Data{secret}")).exists());

    let before = files.snapshot();
    for (index, (call, why)) in cases.into_iter().enumerate() {
        let case = described(&call);
        let route = ROUTES[index % ROUTES.len()];
        let mut session = files.session(route, vec![vec![call]]).await;
        match session.step().await {
            Step::Finished => session.assert_refused("c", why, &case),
            Step::Asked(request) => panic!("{case} asked: {request:?}"),
        }
    }
    assert_eq!(files.snapshot(), before);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_macos_alias_of_a_path_is_shown_as_the_real_path() {
    let files = Files::new();
    let upper = files.text("OUTSIDE/A.TXT");
    for (call, path) in [
        (read("c", &upper), files.path("outside/a.txt")),
        (write("c", &upper), files.path("outside/a.txt")),
        (
            call("c", "list_directory", json!({"absolute_path": "/tmp"})),
            PathBuf::from("/private/tmp"),
        ),
        (
            write("c", "/tmp/pluto-no-such-directory/x"),
            PathBuf::from("/private/tmp/pluto-no-such-directory/x"),
        ),
    ] {
        let case = described(&call);
        let mut session = files.session(Route::Batch, vec![vec![call]]).await;
        let request = session.request().await;
        let view = request.calls[0].external_files().unwrap();
        assert_eq!(view.targets[0].path, path, "{case}");
    }
}

/// The other name of `path` that a macOS firmlink gives it.
#[cfg(target_os = "macos")]
fn second_name(path: &Path) -> PathBuf {
    Path::new("/System/Volumes/Data").join(path.strip_prefix("/").unwrap())
}

/// Reading a configured root needs no approval, so nothing else would stop
/// these calls.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_protected_folder_is_refused_under_its_second_name_in_every_mode() {
    let files = Files::new();
    fs::create_dir(files.path("shared/state")).unwrap();
    fs::write(files.path("shared/state/key"), "protected needle").unwrap();
    fs::write(files.path("shared/lib.txt"), "open needle").unwrap();
    let shared = second_name(&files.path("shared"));
    let text = |path: &str| shared.join(path).to_str().unwrap().to_string();
    let root = shared.to_str().unwrap();
    let before = files.snapshot();
    for mode in [
        ExternalAccessMode::RejectOutsideConfiguredRoots,
        ExternalAccessMode::ScopedApprovalInteractive,
    ] {
        let context = files
            .context(mode, ApprovalPolicy::AutoApprove)
            .with_read_roots(vec![shared.clone()])
            .with_protected_roots(vec![
                files.path("shared/state"),
                files.path("work/.missing"),
            ]);
        let calls = vec![
            read("key", &text("state/key")),
            list("state", &text("state")),
            search("in_state", "needle", &text("state")),
            write("missing", ".MISSING/new.txt"),
            read("open", &text("lib.txt")),
            list("list", root),
            search("search", "needle", root),
        ];
        let mut session = files
            .session_in(&files.new_store(), Route::Batch, context, vec![calls])
            .await;
        session.finish().await;
        let case = format!("{mode:?}");
        for id in ["key", "state", "in_state", "missing"] {
            session.assert_refused(id, PROTECTED, &case);
        }
        assert_eq!(session.outcome("open"), Ok("open needle"), "{case}");
        for id in ["list", "search"] {
            let output = session.outcome(id).unwrap();
            assert!(output.contains("lib.txt"), "{case}: {output}");
            assert!(!output.contains("state"), "{case}: {output}");
        }
    }
    assert_eq!(files.snapshot(), before);
}

#[tokio::test]
async fn a_change_between_prompt_and_execution_is_refused() {
    type Issue = fn(&Files) -> ToolCall;
    type Change = fn(&Files);
    let cases: Vec<(&str, Issue, Change, &str)> = vec![
        (
            "another file takes the name of the file to read",
            |files| read("c", &files.text("outside/a.txt")),
            |files| fs::rename(files.path("outside/b.txt"), files.path("outside/a.txt")).unwrap(),
            MISMATCH,
        ),
        (
            "another file takes the name of the file to write",
            |files| write("c", &files.text("outside/a.txt")),
            |files| fs::rename(files.path("outside/b.txt"), files.path("outside/a.txt")).unwrap(),
            MISMATCH,
        ),
        (
            "another folder takes the name of the folder to list",
            |files| list("c", &files.text("outside/dir")),
            |files| {
                fs::rename(files.path("outside/dir"), files.path("outside/old")).unwrap();
                fs::rename(files.path("outside/dir2"), files.path("outside/dir")).unwrap();
            },
            MISMATCH,
        ),
        (
            "the folder to search becomes a link",
            |files| search("c", "nested", &files.text("outside/dir")),
            |files| files.link("outside/dir", "outside/dir2"),
            MISMATCH,
        ),
        (
            "the folder to search becomes a link to a protected folder",
            |files| search("c", "secret", &files.text("outside/dir")),
            |files| files.link("outside/dir", "private"),
            PROTECTED,
        ),
        (
            "a link leads to another file",
            |_| read("c", "link"),
            |files| files.link("work/link", "outside/b.txt"),
            MISMATCH,
        ),
        (
            "a link leads into the workspace",
            |_| read("c", "link"),
            |files| files.link("work/link", "work/in.txt"),
            MISMATCH,
        ),
        (
            "a workspace file leads outside",
            |files| edit_files("c", &["in.txt", &files.text("outside/a.txt")]),
            |files| files.link("work/in.txt", "outside/b.txt"),
            MISMATCH,
        ),
        (
            "a link leads to a protected file",
            |_| read("c", "link"),
            |files| files.link("work/link", "private/secret.txt"),
            PROTECTED,
        ),
        (
            "the new file appears",
            |files| write("c", &files.text("outside/new.txt")),
            |files| fs::write(files.path("outside/new.txt"), "raced").unwrap(),
            MISMATCH,
        ),
        (
            "a link appears where the new file goes",
            |files| write("c", &files.text("outside/new.txt")),
            |files| files.link("outside/new.txt", "outside/a.txt"),
            MISMATCH,
        ),
        (
            "a dangling link appears where the new file goes",
            |files| write("c", &files.text("outside/new.txt")),
            |files| files.link("outside/new.txt", "outside/nothing"),
            UNRESOLVED,
        ),
        (
            "the file to overwrite disappears",
            |files| write("c", &files.text("outside/a.txt")),
            |files| fs::remove_file(files.path("outside/a.txt")).unwrap(),
            MISMATCH,
        ),
        (
            "the file to read disappears",
            |files| read("c", &files.text("outside/a.txt")),
            |files| fs::remove_file(files.path("outside/a.txt")).unwrap(),
            UNRESOLVED,
        ),
        (
            "the parent of an existing file becomes a link",
            |files| write("c", &files.text("outside/dir/nested.txt")),
            |files| files.link("outside/dir", "outside/dir2"),
            MISMATCH,
        ),
        (
            "the parent of a new file becomes a link",
            |files| write("c", &files.text("outside/dir/new.txt")),
            |files| files.link("outside/dir", "outside/dir2"),
            MISMATCH,
        ),
        (
            "the parent becomes a link to a protected directory",
            |files| write("c", &files.text("outside/dir/new.txt")),
            |files| files.link("outside/dir", "private"),
            PROTECTED,
        ),
    ];
    for (index, (case, call, change, why)) in cases.into_iter().enumerate() {
        let route = ROUTES[index % ROUTES.len()];
        let files = Files::new();
        let mut session = files.session(route, vec![vec![call(&files)]]).await;
        let request = session.request().await;
        change(&files);
        let changed = files.snapshot();
        session
            .answer(route, &request, ApprovalDecision::AllowOnce)
            .await;
        session.finish().await;
        session.assert_refused("c", why, case);
        assert_eq!(files.snapshot(), changed, "{case}");
    }
}

#[tokio::test]
async fn an_answer_covers_only_its_own_call_and_only_once() {
    for route in [Route::PerCall, Route::Child] {
        let case = format!("{route:?}");
        let files = Files::new();
        let a = files.text("outside/a.txt");
        let b = files.text("outside/b.txt");
        let mut session = files
            .session(
                route,
                vec![
                    vec![read("a", &a), write("b", &b), read("inside", "in.txt")],
                    vec![read("again", &a)],
                ],
            )
            .await;
        let request = session.request().await;
        let ids: Vec<_> = request.calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"], "{case}");
        let answers = vec![
            ("a", ApprovalDecision::AllowOnce),
            ("b", ApprovalDecision::Deny),
        ];
        if route == Route::Child {
            session.answer_child(&request.id, answers).await;
        } else {
            for (id, decision) in answers {
                session.answer_call(&request, id, decision).await;
            }
        }

        let again = session.request().await;
        assert_eq!(session.outcome("a"), Ok("a\n"), "{case}");
        session.assert_refused("b", DENIED, &case);
        assert_eq!(session.result("inside"), None, "{case}");
        session.answer(route, &again, ApprovalDecision::Deny).await;
        session.finish().await;
        session.assert_refused("again", DENIED, &case);
        session.assert_no_rules(&case);
    }
}

/// Both requests have the same call id, so an approval stored by id would
/// reach the second one.
#[tokio::test]
async fn a_late_answer_does_not_approve_a_newer_request() {
    for route in [Route::Batch, Route::PerCall] {
        let case = format!("{route:?}");
        let files = Files::new();
        let mut session = files
            .session(
                route,
                vec![
                    vec![read("reused", &files.text("outside/a.txt"))],
                    vec![read("reused", &files.text("outside/b.txt"))],
                ],
            )
            .await;
        let first = session.request().await;
        session.answer(route, &first, ApprovalDecision::Deny).await;
        let second = session.request().await;
        assert_eq!(first.id, second.id, "{case}");
        let view = second.calls[0].external_files().unwrap();
        assert_eq!(view.targets[0].path, files.path("outside/b.txt"), "{case}");

        session
            .answer(route, &first, ApprovalDecision::AllowOnce)
            .await;
        session.answer(route, &second, ApprovalDecision::Deny).await;
        session.finish().await;
        assert_eq!(session.errors("reused"), [DENIED, DENIED], "{case}");
    }
}

#[tokio::test]
async fn cancelling_drops_the_request_and_a_later_answer_is_ignored() {
    let files = Files::new();
    let a = files.text("outside/a.txt");
    let mut session = files
        .session(
            Route::Batch,
            vec![vec![read("first", &a)], vec![read("second", &a)]],
        )
        .await;
    let cancelled = session.request().await;
    session.runner.cancel().await.unwrap();
    session.finish().await;
    session
        .answer(Route::Batch, &cancelled, ApprovalDecision::AllowOnce)
        .await;

    session.runner.prompt("again".to_string()).await.unwrap();
    let open = session.request().await;
    assert_eq!(open.calls[0].id, "second");
    session
        .answer(Route::Batch, &cancelled, ApprovalDecision::AllowOnce)
        .await;
    session
        .answer(Route::Batch, &open, ApprovalDecision::Deny)
        .await;
    session.finish().await;
    session.assert_refused("second", DENIED, "the open request");
}

#[tokio::test]
async fn a_session_paused_at_an_external_request_resumes_as_interrupted() {
    let files = Files::new();
    let start = |call| {
        let context = files.context(
            ExternalAccessMode::ScopedApprovalInteractive,
            ApprovalPolicy::Ask,
        );
        let store = files.path("stores");
        let files = &files;
        async move {
            files
                .session_in(&store, Route::Batch, context, vec![vec![call]])
                .await
        }
    };
    let mut session = start(read("paused", "link")).await;
    let request = session.request().await;
    let state = session.store.get_state(SESSION).await.unwrap();
    assert!(matches!(state, AgentState::AwaitingApproval { .. }));
    let stored = serde_json::to_string(&state).unwrap();
    assert!(stored.contains("link"), "{stored}");
    assert!(
        !stored.contains("a.txt"),
        "the resolved path was stored: {stored}"
    );
    // Aborting stands in for a killed process; shutdown would settle it.
    session.root.take().unwrap().abort();
    drop(session);

    let store = History::connect(files.path("stores/pluto.db"))
        .await
        .unwrap();
    let resumed = store
        .resume(SessionSelector::Id(SESSION.to_string()))
        .await
        .unwrap();
    assert!(
        resumed
            .entries
            .into_iter()
            .any(|entry| { entry.into_message().content.contains("process ended") })
    );
    assert_eq!(store.get_state(SESSION).await.unwrap(), AgentState::Idle);
    drop(store);

    let mut session = start(read("newer", "link")).await;
    let newer = session.request().await;
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowOnce)
        .await;
    session
        .answer(Route::Batch, &newer, ApprovalDecision::Deny)
        .await;
    session.finish().await;
    session.assert_refused("newer", DENIED, "the late answer");
}

/// Needs whatever the test last set, and records that it ran.
#[derive(Debug)]
struct Shifting {
    needs: Arc<Mutex<Option<HostApprovalReason>>>,
    ran: Arc<Mutex<usize>>,
}

impl Named for Shifting {
    fn name(&self) -> &'static str {
        "shifting"
    }
}

#[async_trait::async_trait]
impl Tool for Shifting {
    fn description(&self) -> &str {
        "its requirement changes"
    }

    fn schema(&self) -> Value {
        json!({"type": "function", "function": {"name": "shifting", "parameters": {}}})
    }

    fn execution_requirement(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        Ok(self
            .needs
            .lock()
            .unwrap()
            .map_or(ExecutionRequirement::Sandboxed, |reason| {
                ExecutionRequirement::HostApproval(reason)
            }))
    }

    fn grant_key(&self, _raw_args: &str) -> GrantKey {
        GrantKey::Exact("shifting".to_string())
    }

    async fn execute(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        *self.ran.lock().unwrap() += 1;
        Ok("ran".to_string().into())
    }
}

#[tokio::test]
async fn a_host_approval_covers_only_the_reason_the_user_saw() {
    use HostApprovalReason::{ExplicitHostRequest, SandboxUnavailable};

    for route in ROUTES {
        for (after, runs) in [
            (Some(SandboxUnavailable), true),
            (Some(ExplicitHostRequest), false),
            (None, false),
        ] {
            let case = format!("{after:?} by {route:?}");
            let dir = tempfile::tempdir().unwrap();
            let needs = Arc::new(Mutex::new(Some(SandboxUnavailable)));
            let ran = Arc::new(Mutex::new(0));
            let mut tools: ToolRegistry = Registry::new();
            tools.add(Arc::new(Shifting {
                needs: Arc::clone(&needs),
                ran: Arc::clone(&ran),
            }));
            let mut session = Session::launch(
                route,
                dir.path(),
                ExecutionContext::with_test_policy(dir.path().to_path_buf()),
                tools,
                &[],
                vec![vec![call("c", "shifting", json!({}))]],
            )
            .await;
            let request = session.request().await;
            *needs.lock().unwrap() = after;
            session
                .answer(route, &request, ApprovalDecision::AllowOnce)
                .await;
            session.finish().await;
            assert_eq!(*ran.lock().unwrap(), usize::from(runs), "{case}");
            if runs {
                assert_eq!(session.result("c"), None, "{case}");
            } else {
                session.assert_refused("c", MISMATCH, &case);
            }
        }
    }
}
