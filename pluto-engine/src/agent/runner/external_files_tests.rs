//! What the filesystem tools do with external files that the user allowed,
//! driven through the real actor.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::approval_tests::{DENIED, Route, SESSION, Session, Step};
use super::external_access_tests::{
    Files, ROUTES, call, edit, edit_files, file_tools, list, read, search, write,
};
use crate::access::{ExternalAccessMode, PromptSourcePaths};
use crate::agent::ApprovalDecision;
use crate::config::InstructionsConfig;
use crate::context::SessionPromptSnapshot;
use crate::instructions::{self, InstructionRoots};
use crate::providers::ToolCall;
use crate::registry::{Named, Registry};
use crate::tools::race::{self, Moment};
use crate::tools::{
    ApprovalPolicy, DiffOutcome, ExecutionContext, ExecutionGrant, ExecutionRequirement, Tool,
    ToolOutput, ToolRegistry,
};

const REPLACED: &str = "was replaced by something else";
const NOT_A_FILE: &str = "supports regular files only";

/// Allows every request once until the turn ends, and says how many there were.
pub(super) async fn allow_all(session: &mut Session, route: Route) -> usize {
    let mut asked = 0;
    loop {
        match session.step().await {
            Step::Asked(request) => {
                asked += 1;
                session
                    .answer(route, &request, ApprovalDecision::AllowOnce)
                    .await;
            }
            Step::Finished => return asked,
        }
    }
}

fn content(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap()
}

#[tokio::test]
async fn each_tool_acts_once_on_an_answer_and_asks_again() {
    type Issue = fn(&str, &Files) -> ToolCall;
    let read_a: Issue = |id, files| read(id, &files.text("outside/a.txt"));
    let cases: [(Option<Issue>, Issue, &str, &str); 6] = [
        (None, read_a, "a\n", "a\n"),
        (
            None,
            |id, files| list(id, &files.text("outside/dir")),
            "/outside/dir/nested.txt",
            "a\n",
        ),
        (
            None,
            |id, files| search(id, "nested", &files.text("outside/dir")),
            "/outside/dir/nested.txt:1:nested",
            "a\n",
        ),
        (
            None,
            |id, files| search(id, "a", &files.text("outside/a.txt")),
            "/outside/a.txt:1:a",
            "a\n",
        ),
        (
            Some(read_a),
            |id, files| edit(id, &files.text("outside/a.txt")),
            "/outside/a.txt",
            "changed\n",
        ),
        (
            Some(read_a),
            |id, files| write(id, &files.text("outside/a.txt")),
            "/outside/a.txt",
            "changed\n",
        ),
    ];
    for (prepare, issue, shows, after) in cases {
        for route in ROUTES {
            let files = Files::new();
            let mut turns: Vec<_> = prepare
                .iter()
                .map(|prepare| vec![prepare("prepare", &files)])
                .collect();
            turns.push(vec![issue("first", &files)]);
            turns.push(vec![issue("again", &files)]);
            let case = format!("{} by {route:?}", issue("first", &files).name);
            let mut session = files.session(route, turns).await;
            if prepare.is_some() {
                let request = session.request().await;
                session
                    .answer(route, &request, ApprovalDecision::AllowOnce)
                    .await;
            }
            let first = session.request().await;
            session
                .answer(route, &first, ApprovalDecision::AllowOnce)
                .await;
            let again = session.request().await;
            let output = session.outcome("first").unwrap();
            assert!(output.contains(shows), "{case}: {output}");
            session.answer(route, &again, ApprovalDecision::Deny).await;
            session.finish().await;
            session.assert_refused("again", DENIED, &case);
            assert_eq!(content(files.path("outside/a.txt")), after, "{case}");
        }
    }
}

/// Marks content that no approval covers. Unique to this file, because the log
/// capture also sees other tests.
const VICTIM: &str = "victim-content-91c4";

fn rename(root: &Path, from: &str, to: &str) {
    fs::rename(root.join(from), root.join(to)).unwrap();
}

/// Moves `path` away and puts a link to the victim's `target` there.
fn swap_for_link(root: &Path, path: &str, target: &str) {
    if root.join(path).exists() {
        rename(root, path, "outside/moved");
    }
    symlink(root.join("victim").join(target), root.join(path)).unwrap();
}

/// Moves `path` away and puts another file or folder there, with the names and
/// content of the victim.
fn swap_for_copy(root: &Path, path: &str, is_dir: bool) {
    rename(root, path, "outside/moved");
    if is_dir {
        fs::create_dir(root.join(path)).unwrap();
        fs::write(root.join(path).join("nested.txt"), VICTIM).unwrap();
    } else {
        fs::write(root.join(path), VICTIM).unwrap();
    }
}

pub(super) fn make_fifo(path: &Path) {
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `name` is NUL-terminated and outlives the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

struct Race {
    name: &'static str,
    call: fn(&Files) -> ToolCall,
    /// The change happens when the tool is about to do this with the path.
    when: (Moment, &'static str),
    change: fn(&Path),
    /// `None` if the call still succeeds, on what was approved.
    error: Option<&'static str>,
}

const FILE: &str = "outside/a.txt";
const FOLDER: &str = "outside/dir";
const IN_FOLDER: &str = "outside/dir/nested.txt";
const NEW: &str = "outside/new.txt";
const NEW_IN_FOLDER: &str = "outside/dir/new.txt";
const DEEP: &str = "outside/x/y/new.txt";

fn races() -> Vec<Race> {
    use Moment::{Commit, CreateParents, Enter, Open, Rename, Stage};

    let read_file: fn(&Files) -> ToolCall = |files| read("c", &files.text(FILE));
    let read_nested: fn(&Files) -> ToolCall = |files| read("c", &files.text(IN_FOLDER));
    let list_folder: fn(&Files) -> ToolCall = |files| list("c", &files.text(FOLDER));
    let search_folder: fn(&Files) -> ToolCall = |files| search("c", ".", &files.text(FOLDER));
    let search_file: fn(&Files) -> ToolCall = |files| search("c", ".", &files.text(FILE));
    let edit_file: fn(&Files) -> ToolCall = |files| edit("c", &files.text(FILE));
    let write_file: fn(&Files) -> ToolCall = |files| write("c", &files.text(FILE));
    let write_nested: fn(&Files) -> ToolCall = |files| write("c", &files.text(IN_FOLDER));
    let write_new: fn(&Files) -> ToolCall = |files| write("c", &files.text(NEW));
    let write_new_nested: fn(&Files) -> ToolCall = |files| write("c", &files.text(NEW_IN_FOLDER));
    let write_deep: fn(&Files) -> ToolCall = |files| write("c", &files.text(DEEP));

    let link_file: fn(&Path) = |root| swap_for_link(root, FILE, "nested.txt");
    let copy_file: fn(&Path) = |root| swap_for_copy(root, FILE, false);
    let link_nested: fn(&Path) = |root| swap_for_link(root, IN_FOLDER, "nested.txt");
    let copy_nested: fn(&Path) = |root| swap_for_copy(root, IN_FOLDER, false);
    let link_folder: fn(&Path) = |root| swap_for_link(root, FOLDER, "");
    // A temporary file created there would fail with another error.
    let link_locked_folder: fn(&Path) = |root| {
        swap_for_link(root, FOLDER, "");
        fs::set_permissions(root.join("victim"), fs::Permissions::from_mode(0o555)).unwrap();
    };
    let copy_staged: fn(&Path) = |root| {
        let staged = fs::read_dir(root.join("outside"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .find(|name| name.starts_with(".tmp"))
            .unwrap();
        swap_for_copy(root, &format!("outside/{staged}"), false);
    };
    let copy_folder: fn(&Path) = |root| swap_for_copy(root, FOLDER, true);
    let link_sub: fn(&Path) = |root| swap_for_link(root, "outside/dir/sub", "");
    let copy_sub: fn(&Path) = |root| swap_for_copy(root, "outside/dir/sub", true);
    let take_new: fn(&Path) = |root| fs::write(root.join(NEW), VICTIM).unwrap();
    let link_new: fn(&Path) = |root| swap_for_link(root, NEW, "created");

    let race = |name, call, when, change, error| Race {
        name,
        call,
        when,
        change,
        error,
    };
    let sub = "outside/dir/sub";
    vec![
        race(
            "read: file to link",
            read_file,
            (Open, FILE),
            link_file,
            Some(NOT_A_FILE),
        ),
        race(
            "read: file to another",
            read_file,
            (Open, FILE),
            copy_file,
            Some(REPLACED),
        ),
        race(
            "read: file to a FIFO",
            read_file,
            (Open, FILE),
            |root| {
                fs::remove_file(root.join(FILE)).unwrap();
                make_fifo(&root.join(FILE));
            },
            Some(NOT_A_FILE),
        ),
        race(
            "read: parent to link",
            read_nested,
            (Open, IN_FOLDER),
            link_folder,
            Some("Failed to read file"),
        ),
        race(
            "read: parent to another",
            read_nested,
            (Open, IN_FOLDER),
            copy_folder,
            Some(REPLACED),
        ),
        race(
            "list: folder to link before it is open",
            list_folder,
            (Open, FOLDER),
            link_folder,
            Some(REPLACED),
        ),
        race(
            "list: folder to another before it is open",
            list_folder,
            (Open, FOLDER),
            copy_folder,
            Some(REPLACED),
        ),
        race(
            "list: open folder to link",
            list_folder,
            (Enter, FOLDER),
            link_folder,
            None,
        ),
        race(
            "list: inner folder to link",
            list_folder,
            (Enter, sub),
            link_sub,
            None,
        ),
        race(
            "list: inner folder to another",
            list_folder,
            (Enter, sub),
            copy_sub,
            None,
        ),
        race(
            "search: folder to link before it is open",
            search_folder,
            (Open, FOLDER),
            link_folder,
            Some(REPLACED),
        ),
        race(
            "search: open folder to link",
            search_folder,
            (Enter, FOLDER),
            link_folder,
            None,
        ),
        race(
            "search: inner folder to link",
            search_folder,
            (Enter, sub),
            link_sub,
            None,
        ),
        race(
            "search: inner folder to another",
            search_folder,
            (Enter, sub),
            copy_sub,
            None,
        ),
        race(
            "search: found file to link",
            search_folder,
            (Open, IN_FOLDER),
            link_nested,
            None,
        ),
        race(
            "search: found file to another",
            search_folder,
            (Open, IN_FOLDER),
            copy_nested,
            None,
        ),
        race(
            "search: file to another",
            search_file,
            (Enter, FILE),
            copy_file,
            Some(REPLACED),
        ),
        race(
            "search: file to another, late",
            search_file,
            (Open, FILE),
            |root| {
                // The first `Open` is the folder walk itself, the second the file.
                let root = root.to_path_buf();
                race::at(Open, &root.clone().join(FILE), move || {
                    swap_for_copy(&root, FILE, false)
                });
            },
            None,
        ),
        race(
            "edit: file to link",
            edit_file,
            (Open, FILE),
            link_file,
            Some(NOT_A_FILE),
        ),
        race(
            "edit: file to another",
            edit_file,
            (Open, FILE),
            copy_file,
            Some(REPLACED),
        ),
        race(
            "edit: staged, file to link",
            edit_file,
            (Commit, FILE),
            link_file,
            Some(REPLACED),
        ),
        race(
            "edit: staged, file to another",
            edit_file,
            (Commit, FILE),
            copy_file,
            Some(REPLACED),
        ),
        race(
            "edit: staged, content changed",
            edit_file,
            (Commit, FILE),
            |root| fs::write(root.join(FILE), VICTIM).unwrap(),
            Some("SHA-256 conflict"),
        ),
        race(
            "write: file to link",
            write_file,
            (Open, FILE),
            link_file,
            Some(NOT_A_FILE),
        ),
        race(
            "write: file to link while staging",
            write_file,
            (Stage, FILE),
            link_file,
            Some(REPLACED),
        ),
        race(
            "write: staged, file to link",
            write_file,
            (Commit, FILE),
            link_file,
            Some(REPLACED),
        ),
        race(
            "write: staged, file to another",
            write_file,
            (Commit, FILE),
            copy_file,
            Some(REPLACED),
        ),
        race(
            "write: staged, content changed",
            write_file,
            (Commit, FILE),
            |root| fs::write(root.join(FILE), VICTIM).unwrap(),
            Some("SHA-256 conflict"),
        ),
        race(
            "write: staged, file gone",
            write_file,
            (Commit, FILE),
            |root| rename(root, FILE, "outside/moved"),
            Some("unable to look at the target"),
        ),
        race(
            "write: parent to link while staging",
            write_nested,
            (Stage, IN_FOLDER),
            link_locked_folder,
            Some("unable to resolve target parent"),
        ),
        race(
            "new: parent to link while staging",
            write_new_nested,
            (Stage, NEW_IN_FOLDER),
            link_locked_folder,
            Some("unable to resolve target parent"),
        ),
        race(
            "write: staged file to another",
            write_file,
            (Commit, FILE),
            copy_staged,
            Some(REPLACED),
        ),
        race(
            "new: staged file to another",
            write_new,
            (Commit, NEW),
            copy_staged,
            Some(REPLACED),
        ),
        race(
            "write: staged, parent to link",
            write_nested,
            (Commit, IN_FOLDER),
            link_folder,
            Some("unable to resolve target parent"),
        ),
        race(
            "write: staged, parent to another",
            write_nested,
            (Commit, IN_FOLDER),
            copy_folder,
            Some(REPLACED),
        ),
        race(
            "write: checked, parent to link",
            write_nested,
            (Rename, IN_FOLDER),
            link_folder,
            None,
        ),
        race(
            "new: taken before staging",
            write_new,
            (Stage, NEW),
            take_new,
            Some(REPLACED),
        ),
        race(
            "new: staged, taken",
            write_new,
            (Commit, NEW),
            take_new,
            Some(REPLACED),
        ),
        race(
            "new: checked, taken",
            write_new,
            (Rename, NEW),
            take_new,
            Some("unable to write"),
        ),
        race(
            "new: staged, link",
            write_new,
            (Commit, NEW),
            link_new,
            Some(REPLACED),
        ),
        race(
            "new: checked, link",
            write_new,
            (Rename, NEW),
            link_new,
            Some("unable to write"),
        ),
        race(
            "new: staged, parent to link",
            write_new_nested,
            (Commit, NEW_IN_FOLDER),
            link_folder,
            Some("unable to resolve target parent"),
        ),
        race(
            "new: staged, parent to another",
            write_new_nested,
            (Commit, NEW_IN_FOLDER),
            copy_folder,
            Some(REPLACED),
        ),
        race(
            "new: staged, a protected path now leads to the parent",
            write_new_nested,
            (Commit, NEW_IN_FOLDER),
            |root| {
                rename(root, "private", "outside/moved");
                symlink(root.join(FOLDER), root.join("private")).unwrap();
            },
            Some("is inside a protected path"),
        ),
        race(
            "new: checked, parent to link",
            write_new_nested,
            (Rename, NEW_IN_FOLDER),
            link_folder,
            None,
        ),
        race(
            "new: a missing parent appears as a link",
            write_deep,
            (CreateParents, DEEP),
            |root| symlink(root.join("victim"), root.join("outside/x")).unwrap(),
            Some("unable to create directory"),
        ),
        race(
            "new: the folder above the missing parents becomes a link",
            write_deep,
            (CreateParents, DEEP),
            |root| {
                rename(root, "outside", "moved");
                symlink(root.join("victim"), root.join("outside")).unwrap();
            },
            Some("unable to resolve target parent"),
        ),
        race(
            "new: the folder above the missing parents becomes another",
            write_deep,
            (CreateParents, DEEP),
            |root| {
                rename(root, "outside", "moved");
                fs::create_dir(root.join("outside")).unwrap();
            },
            Some(REPLACED),
        ),
    ]
}

/// `snapshot` without the temporary file of an unfinished write, which can be
/// left in the approved folder if that was moved meanwhile.
fn settled(mut snapshot: BTreeMap<PathBuf, String>) -> BTreeMap<PathBuf, String> {
    snapshot.retain(|path, _| !is_temporary(path));
    snapshot
}

fn is_temporary(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b".tmp"))
}

fn victim(files: &Files) -> BTreeMap<PathBuf, String> {
    let mut snapshot = files.snapshot();
    snapshot.retain(|path, _| path.starts_with(files.path("victim")));
    snapshot
}

fn assert_absent(text: &str, place: &str, case: &str) {
    assert!(!text.contains(VICTIM), "{case}: found in {place}");
}

async fn run_race(race: Race, route: Route) {
    let case = format!("{} by {route:?}", race.name);
    let files = Files::new();
    fs::create_dir(files.path("victim")).unwrap();
    fs::write(files.path("victim/nested.txt"), VICTIM).unwrap();
    fs::create_dir(files.path("outside/dir/sub")).unwrap();
    fs::write(files.path("outside/dir/sub/nested.txt"), "inner\n").unwrap();
    let before = victim(&files);

    let call = (race.call)(&files);
    let writes = ["edit_file", "write_file"].contains(&call.name.as_str());
    let exists = files.path(race.when.1).is_file();
    let mut turns = vec![vec![call]];
    if writes && exists {
        turns.insert(0, vec![read("prepare", &files.text(race.when.1))]);
    }
    let store = files.new_store();
    let context = files.context(
        ExternalAccessMode::ScopedApprovalInteractive,
        ApprovalPolicy::Ask,
    );
    let mut session = files.session_in(&store, route, context, turns).await;
    let mut request = session.request().await;
    if request.calls[0].id == "prepare" {
        session
            .answer(route, &request, ApprovalDecision::AllowOnce)
            .await;
        request = session.request().await;
    }

    let after_change = Arc::new(Mutex::new(BTreeMap::new()));
    let (moment, path) = race.when;
    {
        let after_change = Arc::clone(&after_change);
        let root = files.root.clone();
        race::at(moment, &files.path(path), move || {
            (race.change)(&root);
            *after_change.lock().unwrap() = Files::snapshot_of(&root);
        });
    }
    session
        .answer(route, &request, ApprovalDecision::AllowOnce)
        .await;
    session.finish().await;
    fs::set_permissions(files.path("victim"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        !race::is_waiting(&files.root),
        "{case}: the change never happened"
    );

    match race.error {
        Some(error) => {
            session.assert_refused("c", error, &case);
            let expected = after_change.lock().unwrap().clone();
            assert_eq!(settled(files.snapshot()), settled(expected), "{case}");
        }
        None => {
            assert_eq!(session.result("c"), None, "{case}");
            if writes {
                // In the approved folder, wherever that is now.
                let name = Path::new(path).file_name().unwrap();
                let written = files.path("outside/moved").join(name);
                assert_eq!(content(written), "changed\n", "{case}");
            }
        }
    }
    assert_eq!(victim(&files), before, "{case}");
    assert_absent(&session.seen, "an event", &case);
    let requests = format!("{:?}", session.requests.lock().unwrap());
    assert_absent(&requests, "a model request", &case);
    session.stop().await;
    let stored = stored_text(&store);
    assert!(stored.contains(&(race.call)(&files).name), "{case}");
    assert_absent(&stored, "the session store", &case);
}

/// The raw content of a session store, which may still be closing.
fn stored_text(store: &Path) -> String {
    loop {
        let files: std::io::Result<Vec<_>> = fs::read_dir(store)
            .unwrap()
            .map(|entry| fs::read(entry?.path()))
            .collect();
        match files {
            Ok(files) => return String::from_utf8_lossy(&files.concat()).into_owned(),
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
        }
    }
}

#[test]
fn a_swap_during_a_call_reaches_nothing_that_was_not_approved() {
    let log = crate::log_capture::capture(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for (index, race) in races().into_iter().enumerate() {
                run_race(race, ROUTES[index % ROUTES.len()]).await;
            }
        });
    });
    assert_absent(&log, "the log", "any race");
}

/// The moment after the last check cannot be guarded for a file that is
/// replaced: this is what the documentation says remains.
#[tokio::test]
async fn a_file_put_at_an_existing_target_after_the_last_check_is_replaced() {
    let files = Files::new();
    let path = files.text(FILE);
    let mut session = files
        .session(
            Route::Batch,
            vec![vec![read("prepare", &path)], vec![write("c", &path)]],
        )
        .await;
    let root = files.root.clone();
    race::at(Moment::Rename, &files.path(FILE), move || {
        swap_for_copy(&root, FILE, false);
    });
    allow_all(&mut session, Route::Batch).await;
    assert_eq!(session.result("c"), None);
    assert_eq!(content(&path), "changed\n");
}

#[tokio::test]
async fn a_fifo_or_device_is_refused_without_waiting_for_it() {
    let files = Files::new();
    let fifo = files.path("outside/dir/fifo");
    make_fifo(&fifo);
    let fifo = fifo.to_str().unwrap();
    for (call, error) in [
        (read("c", fifo), Some(NOT_A_FILE)),
        (read("c", "/dev/zero"), Some(NOT_A_FILE)),
        (edit("c", fifo), Some(NOT_A_FILE)),
        (write("c", fifo), Some(NOT_A_FILE)),
        (write("c", "/dev/null"), Some(NOT_A_FILE)),
        (list("c", fifo), Some("supports directories only")),
        (search("c", "nested", fifo), None),
        (search("c", "nested", &files.text("outside/dir")), None),
    ] {
        let case = format!("{} {}", call.name, call.args.raw());
        let mut session = files.session(Route::Batch, vec![vec![call]]).await;
        assert_eq!(allow_all(&mut session, Route::Batch).await, 1, "{case}");
        match error {
            Some(error) => session.assert_refused("c", error, &case),
            None => assert_eq!(session.result("c"), None, "{case}"),
        }
    }
}

#[tokio::test]
async fn a_new_file_creates_only_the_folders_its_path_names() {
    let files = Files::new();
    let before = files.snapshot();
    let without_parents = call(
        "no_parents",
        "write_file",
        json!({
            "absolute_path": files.text("outside/p/q/new.txt"),
            "content": "changed\n",
            "create_parent_dirs": false,
        }),
    );
    let mut session = files
        .session(
            Route::Batch,
            vec![
                vec![without_parents],
                vec![write("deep", &files.text(DEEP))],
            ],
        )
        .await;
    assert_eq!(allow_all(&mut session, Route::Batch).await, 2);
    session.assert_refused("no_parents", "unable to resolve target parent", "parents");
    assert_eq!(session.result("deep"), None);

    let after = files.snapshot();
    let created: Vec<_> = after
        .keys()
        .filter(|path| !before.contains_key(*path))
        .cloned()
        .collect();
    assert_eq!(
        created,
        ["outside/x", "outside/x/y", DEEP].map(|path| files.path(path))
    );
    assert_eq!(content(files.path(DEEP)), "changed\n");
}

/// Two calls of one response create the same missing folder.
#[tokio::test]
async fn new_files_in_one_missing_folder_do_not_exclude_each_other() {
    let files = Files::new();
    let mut session = files
        .session(
            Route::Batch,
            vec![vec![
                write("one", &files.text("outside/x/one.txt")),
                write("two", &files.text("outside/x/two.txt")),
            ]],
        )
        .await;
    assert_eq!(allow_all(&mut session, Route::Batch).await, 1);
    assert_eq!(session.result("one"), None);
    assert_eq!(session.result("two"), None);
}

/// What appears at the first missing name while a call is looked up, before
/// the prompt or before the call runs.
#[tokio::test]
async fn a_missing_folder_may_appear_during_a_lookup_but_not_as_a_link() {
    let folder: fn(&Path) = |root| fs::create_dir(root.join("outside/x")).unwrap();
    let link: fn(&Path) = |root| symlink(root.join("victim"), root.join("outside/x")).unwrap();
    for (change, is_link) in [(folder, false), (link, true)] {
        for while_planning in [true, false] {
            let error = match (is_link, while_planning) {
                (false, _) => None,
                // Nobody is asked, and then the call needs an approval.
                (true, true) => Some("which was not approved"),
                (true, false) => Some("part of it exists but cannot be followed"),
            };
            let case = format!("{error:?}, while planning: {while_planning}");
            let files = Files::new();
            fs::create_dir(files.path("victim")).unwrap();
            let change_at_lookup = || {
                let root = files.root.clone();
                race::at(Moment::LookUp, &files.path("outside/x"), move || {
                    change(&root);
                });
            };
            if while_planning {
                change_at_lookup();
            }
            let turns = vec![vec![write("c", &files.text(DEEP))]];
            let mut session = files.session(Route::Batch, turns).await;
            if let Step::Asked(request) = session.step().await {
                if !while_planning {
                    change_at_lookup();
                }
                session
                    .answer(Route::Batch, &request, ApprovalDecision::AllowOnce)
                    .await;
                session.finish().await;
            }
            assert!(!race::is_waiting(&files.root), "{case}");
            match error {
                None => {
                    assert_eq!(session.result("c"), None, "{case}");
                    assert_eq!(content(files.path(DEEP)), "changed\n", "{case}");
                }
                Some(error) => session.assert_refused("c", error, &case),
            }
            assert_eq!(fs::read_dir(files.path("victim")).unwrap().count(), 0);
        }
    }
}

/// `one.txt` and `two.txt` outside, each ready to be edited once.
fn two_files(files: &Files) -> [String; 2] {
    ["outside/one.txt", "outside/two.txt"].map(|path| {
        fs::write(files.path(path), "a file\n").unwrap();
        files.text(path)
    })
}

#[tokio::test]
async fn one_edit_changes_several_external_files_and_shows_them_in_the_diff() {
    let files = Files::new();
    fs::write(files.path("work/in.txt"), "a workspace file\n").unwrap();
    let [one, two] = two_files(&files);
    let mut session = files
        .session(
            Route::PerCall,
            vec![
                vec![read("r1", &one), read("r2", &two), read("r3", "in.txt")],
                vec![edit_files("external", &[&one, &two])],
                vec![read("r4", &one)],
                vec![call(
                    "mixed",
                    "edit_file",
                    json!({"files": [
                        {"absolute_path": "in.txt",
                         "edits": [{"old_text": "a workspace", "new_text": "an edited"}]},
                        {"absolute_path": one,
                         "edits": [{"old_text": "changed", "new_text": "twice"}]},
                    ]}),
                )],
            ],
        )
        .await;
    assert_eq!(allow_all(&mut session, Route::PerCall).await, 4);
    assert_eq!(session.result("external"), None);
    assert_eq!(session.result("mixed"), None);
    assert_eq!(content(&one), "twice file\n");
    assert_eq!(content(&two), "changed file\n");
    assert_eq!(content(files.path("work/in.txt")), "an edited file\n");
    let after_its_own_edit = session.outcome("r4").unwrap();
    assert!(
        after_its_own_edit.contains("is unchanged since"),
        "{after_its_own_edit}"
    );

    let shown = |outcomes: Vec<DiffOutcome>| -> Vec<(String, String)> {
        outcomes
            .into_iter()
            .map(|outcome| match outcome {
                DiffOutcome::Rendered { path, diff, .. } => (path, diff.text),
                DiffOutcome::Error { path, error } => panic!("{path}: {error}"),
            })
            .collect()
    };
    let all = shown(session.runner.workspace_diff(None).await.unwrap());
    let paths: Vec<_> = all.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, [one.as_str(), two.as_str(), "in.txt"]);
    let selected = shown(session.runner.workspace_diff(Some(&one)).await.unwrap());
    assert!(selected[0].1.contains("+twice file"), "{selected:?}");
}

#[tokio::test]
async fn a_diff_does_not_follow_a_link_put_where_the_session_wrote() {
    let files = Files::new();
    let new = files.text(NEW);
    let mut session = files
        .session(Route::Batch, vec![vec![write("c", &new)]])
        .await;
    allow_all(&mut session, Route::Batch).await;
    // The same content, so that only opening the link could be noticed.
    fs::write(files.path("private/secret.txt"), "changed\n").unwrap();
    fs::remove_file(&new).unwrap();
    symlink(files.path("private/secret.txt"), &new).unwrap();

    let outcomes = session.runner.workspace_diff(None).await.unwrap();
    let [DiffOutcome::Error { path, .. }] = outcomes.as_slice() else {
        panic!("{outcomes:?}");
    };
    assert_eq!(path, &new);
}

#[tokio::test]
async fn one_edit_naming_a_file_twice_changes_nothing() {
    let files = Files::new();
    let path = files.text(FILE);
    let mut session = files
        .session(
            Route::Batch,
            vec![
                vec![read("r", &path)],
                vec![edit_files("c", &[&path, "link"])],
            ],
        )
        .await;
    allow_all(&mut session, Route::Batch).await;
    session.assert_refused("c", "appears twice in files", "the same file by two names");
    assert_eq!(content(&path), "a\n");
}

/// Files before the refused one stay changed and are named; later ones are not
/// touched.
#[tokio::test]
async fn an_edit_refused_at_commit_names_the_files_already_changed() {
    for (refused, landed) in [(0, vec![]), (1, vec![0])] {
        let files = Files::new();
        fs::create_dir(files.path("victim")).unwrap();
        fs::write(files.path("victim/nested.txt"), "a victim\n").unwrap();
        let paths = two_files(&files);
        let mut session = files
            .session(
                Route::Batch,
                vec![
                    vec![read("r1", &paths[0]), read("r2", &paths[1])],
                    vec![edit_files("c", &[&paths[0], &paths[1]])],
                ],
            )
            .await;
        let root = files.root.clone();
        let relative = ["outside/one.txt", "outside/two.txt"][refused];
        race::at(Moment::Commit, &files.path(relative), move || {
            swap_for_link(&root, relative, "nested.txt");
        });
        allow_all(&mut session, Route::Batch).await;

        let error = session.outcome("c").unwrap_err();
        let applied = error.contains("the batch was applied to");
        assert_eq!(applied, !landed.is_empty(), "{error}");
        for (index, path) in paths.iter().enumerate() {
            if index == refused {
                continue;
            }
            let changed = landed.contains(&index);
            assert_eq!(error.contains(path.as_str()), changed, "{error}");
            let expected = if changed {
                "changed file\n"
            } else {
                "a file\n"
            };
            assert_eq!(content(path), expected, "refused {refused}");
        }
        assert_eq!(content(files.path("victim/nested.txt")), "a victim\n");
        assert_eq!(session.runner.workspace_diff(None).await.unwrap().len(), 0);
    }
}

#[tokio::test]
async fn an_external_read_is_remembered_until_its_result_is_trimmed() {
    let files = Files::new();
    let path = files.text(FILE);
    let mut session = files
        .session(
            Route::Batch,
            vec![vec![read("first", &path)], vec![read("same", "link")]],
        )
        .await;
    allow_all(&mut session, Route::Batch).await;
    assert_eq!(session.outcome("first"), Ok("a\n"));
    let same = session.outcome("same").unwrap();
    assert!(
        same.contains(&format!("{path} is unchanged since")),
        "{same}"
    );

    let context = &session.runner.execution_context;
    assert!(context.previous_read(&files.path(FILE)).is_some());
    context.forget_call("first");
    assert!(context.previous_read(&files.path(FILE)).is_none());
}

#[tokio::test]
async fn an_external_file_attaches_no_instructions() {
    let files = Files::new();
    for folder in ["shared", "outside"] {
        fs::write(files.path(folder).join("AGENTS.md"), "FOLDER_RULES").unwrap();
    }
    let roots = InstructionRoots {
        workspace: files.path("work"),
        extra_roots: vec![files.path("shared"), files.path("outside")],
        caches: Vec::new(),
        protected: Vec::new(),
        sources: PromptSourcePaths::default(),
    };
    fs::create_dir(files.path("shared/sub")).unwrap();
    for folder in ["shared/sub", "outside/dir"] {
        fs::write(files.path(folder).join("AGENTS.md"), "NESTED_RULES").unwrap();
    }
    fs::write(files.path("shared/sub/lib.txt"), "a lib\n").unwrap();
    let prompt = || {
        let loaded = instructions::load(&roots, &InstructionsConfig::default());
        Arc::new(SessionPromptSnapshot {
            instructions_block: None,
            nested_instructions: loaded.nested,
            skills: Default::default(),
        })
    };
    let shared = files.text("shared/sub/lib.txt");
    let sha256 = format!("{:x}", Sha256::digest("a lib\n"));
    let digest_edit = call(
        "c",
        "edit_file",
        json!({"absolute_path": shared, "edits": [{"old_text": "a", "new_text": "b"}],
               "expected_sha256": sha256}),
    );
    for (calls, attaches) in [
        (vec![read("c", &shared)], true),
        (vec![read("c", &files.text(IN_FOLDER))], false),
        (vec![list("c", &files.text(FOLDER))], false),
        (vec![write("c", &files.text("shared/sub/new.txt"))], false),
        (vec![digest_edit], false),
    ] {
        let case = format!("{} {}", calls[0].name, calls[0].args.raw());
        let mut session = Session::launch_with(
            Route::Batch,
            &files.new_store(),
            files.context(
                ExternalAccessMode::ScopedApprovalInteractive,
                ApprovalPolicy::Ask,
            ),
            file_tools(),
            &[],
            vec![calls],
            prompt(),
        )
        .await;
        allow_all(&mut session, Route::Batch).await;
        assert_eq!(session.result("c"), None, "{case}");
        let requests = format!("{:?}", session.requests.lock().unwrap());
        assert_eq!(requests.contains("NESTED_RULES"), attaches, "{case}");
    }
}

/// Needs approval for nothing, and stops at its lookup until it is released.
#[derive(Debug)]
struct Hanging {
    /// Counts lookups that started.
    started: Arc<Mutex<usize>>,
    /// The lookup with this number does not return before the sender is gone.
    hangs_at: usize,
    release: Mutex<Option<mpsc::Receiver<()>>>,
    ran: Arc<Mutex<usize>>,
}

impl Named for Hanging {
    fn name(&self) -> &'static str {
        "hanging"
    }
}

#[async_trait::async_trait]
impl Tool for Hanging {
    fn description(&self) -> &str {
        "looks up a path on a file system that stopped responding"
    }

    fn schema(&self) -> Value {
        json!({"type": "function", "function": {"name": "hanging", "parameters": {}}})
    }

    fn execution_requirement(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
    ) -> crate::tools::Result<ExecutionRequirement> {
        let number = {
            let mut started = self.started.lock().unwrap();
            *started += 1;
            *started
        };
        if number == self.hangs_at {
            let release = self.release.lock().unwrap().take().unwrap();
            release.recv().unwrap_err();
        }
        Ok(ExecutionRequirement::Sandboxed)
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

async fn wait_until(what: &str, mut is_so: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !is_so() {
        assert!(Instant::now() < deadline, "{what} never happened");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// The first lookup decides whether to ask, the second is the one before the
/// call runs.
#[tokio::test]
async fn a_lookup_that_hangs_holds_up_neither_the_actor_nor_a_cancel() {
    for hangs_at in [1, 2] {
        for route in [Route::Batch, Route::Child] {
            let case = format!("lookup {hangs_at} by {route:?}");
            let files = Files::new();
            let started = Arc::new(Mutex::new(0));
            let ran = Arc::new(Mutex::new(0));
            let (release, blocked) = mpsc::channel();
            let mut tools: ToolRegistry = Registry::new();
            tools.add(Arc::new(Hanging {
                started: Arc::clone(&started),
                hangs_at,
                release: Mutex::new(Some(blocked)),
                ran: Arc::clone(&ran),
            }));
            let mut session = Session::launch(
                route,
                &files.new_store(),
                files.context(
                    ExternalAccessMode::ScopedApprovalInteractive,
                    ApprovalPolicy::Ask,
                ),
                tools,
                &[],
                vec![vec![call("c", "hanging", json!({}))]],
            )
            .await;
            wait_until("the lookup", || *started.lock().unwrap() == hangs_at).await;

            let cancelled = Instant::now();
            session.runner.cancel().await.unwrap();
            assert!(matches!(session.step().await, Step::Finished), "{case}");
            assert!(cancelled.elapsed() < Duration::from_secs(4), "{case}");
            assert_eq!(*ran.lock().unwrap(), 0, "{case}");
            if route == Route::Batch {
                // The actor and the session still work.
                session.runner.prompt("again".to_string()).await.unwrap();
                session.finish().await;
            }
            session.stop().await;
            drop(release);
        }
    }
}

/// A write is left out completely or finished completely, and the disk decides
/// which: once the first file is renamed the call runs to its end.
#[tokio::test]
async fn cancelling_during_a_write_leaves_whole_files_only() {
    type Issue = fn(&str) -> ToolCall;
    let cases: [(Issue, Moment, &str); 4] = [
        (|path| write("c", path), Moment::Open, "a\n"),
        (|path| write("c", path), Moment::Commit, "changed\n"),
        (|path| edit("c", path), Moment::Stage, "a\n"),
        (|path| edit("c", path), Moment::Commit, "changed\n"),
    ];
    for (issue, moment, after) in cases {
        let files = Files::new();
        let path = files.text(FILE);
        let case = format!("{} at {moment:?}", issue(&path).name);
        let mut session = files
            .session(
                Route::Batch,
                vec![vec![read("prepare", &path)], vec![issue(&path)]],
            )
            .await;
        let prepare = session.request().await;
        session
            .answer(Route::Batch, &prepare, ApprovalDecision::AllowOnce)
            .await;
        let request = session.request().await;

        let reached = Arc::new(Mutex::new(false));
        let (release, blocked) = mpsc::channel::<()>();
        {
            let reached = Arc::clone(&reached);
            race::at(moment, &files.path(FILE), move || {
                *reached.lock().unwrap() = true;
                blocked.recv().unwrap_err();
            });
        }
        let mutations = session.runner.execution_context.mutations().token();
        session
            .answer(Route::Batch, &request, ApprovalDecision::AllowOnce)
            .await;
        wait_until("the write", || *reached.lock().unwrap()).await;
        session.runner.cancel().await.unwrap();
        wait_until("the cancel", || mutations.is_cancelled()).await;
        drop(release);
        assert!(matches!(session.step().await, Step::Finished), "{case}");
        session.stop().await;
        assert_eq!(content(&path), after, "{case}");
        let left: Vec<_> = files
            .snapshot()
            .into_keys()
            .filter(|path| is_temporary(path))
            .collect();
        assert_eq!(left, Vec::<PathBuf>::new(), "{case}");
    }
}

fn write_tree(root: &Path, repository: bool) {
    for (path, text) in [
        (".hidden.txt", "needle"),
        (".ignore", "by_ignore.txt\n!kept.log\n"),
        (".gitignore", "*.log\nbuilt/\n/only_top.txt\n"),
        ("a.txt", "needle"),
        ("a/b.txt", "needle"),
        ("a/only_top.txt", "needle"),
        ("a/.gitignore", "!loud.log\nb.txt\n"),
        ("a/loud.log", "needle"),
        ("a/quiet.log", "needle"),
        ("a/nested/.git/config", "needle"),
        ("a/nested/repo.log", "needle"),
        ("a/nested/.gitignore", "inner.txt\n"),
        ("a/nested/inner.txt", "needle"),
        ("a/nested/deep/inner.txt", "needle"),
        ("a-b/c.txt", "needle"),
        ("built/out.txt", "needle"),
        ("by_ignore.txt", "needle"),
        ("kept.log", "needle"),
        ("only_top.txt", "needle"),
        ("Z.txt", "needle"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    symlink("a", root.join("link")).unwrap();
    symlink("a.txt", root.join("link.txt")).unwrap();
    if repository {
        fs::create_dir(root.join(".git")).unwrap();
    }
}

/// The two walks are different code, so this is what holds them together.
#[tokio::test]
async fn an_external_folder_reads_like_the_same_folder_in_the_workspace() {
    for (above, repository) in [(false, false), (false, true), (true, false)] {
        let files = Files::new();
        for parent in ["work", "outside"] {
            write_tree(&files.path(parent).join("tree"), repository);
            if above {
                fs::create_dir(files.path(parent).join(".git")).unwrap();
            }
        }
        let list = |include_ignored: bool, max_depth: usize| {
            (
                "list_directory",
                json!({"include_ignored": include_ignored, "max_depth": max_depth}),
            )
        };
        let search =
            |glob: Option<&str>| ("search_files", json!({"pattern": "needle", "glob": glob}));
        let calls = [
            list(false, 1),
            list(false, 2),
            list(false, 8),
            list(true, 1),
            list(true, 3),
            list(true, 8),
            search(None),
            search(Some("**/*.txt")),
            search(Some("*.log")),
            search(Some("!a")),
            search(Some("built/**")),
        ];
        for (tool, args) in calls {
            let case = format!("{tool} {args}, repository {repository}, above {above}");
            let issue = |id: &str, root: &str| {
                let mut args = args.clone();
                let key = if tool == "list_directory" {
                    "absolute_path"
                } else {
                    "path"
                };
                args[key] = json!(root);
                call(id, tool, args)
            };
            let mut session = files
                .session(
                    Route::Batch,
                    vec![vec![
                        issue("inside", "tree"),
                        issue("outside", &files.text("outside/tree")),
                    ]],
                )
                .await;
            assert_eq!(allow_all(&mut session, Route::Batch).await, 1, "{case}");
            let inside: Value = serde_json::from_str(session.outcome("inside").unwrap()).unwrap();
            let outside = session.outcome("outside").unwrap();
            let prefix = format!("{}/", files.text("outside/tree"));
            let outside: Value = serde_json::from_str(&outside.replace(&prefix, "")).unwrap();
            assert_eq!(outside, inside, "{case}");
        }
    }
}

#[tokio::test]
async fn a_stored_session_holds_no_request_or_grant() {
    let files = Files::new();
    let mut session = files
        .session(Route::Batch, vec![vec![read("c", "link")]])
        .await;
    let request = session.request().await;
    session
        .answer(Route::Batch, &request, ApprovalDecision::AllowOnce)
        .await;
    session.finish().await;
    let state = session.store.get_state(SESSION).await.unwrap();
    let stored = serde_json::to_string(&state).unwrap();
    assert!(!stored.contains(&files.text(FILE)), "{stored}");
}
