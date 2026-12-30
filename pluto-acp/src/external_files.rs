//! How a client shows a request for files outside the workspace.
//!
//! The protocol calls the title and the option names text for the user, so the
//! action, the paths, and what each option covers are in those. A client may
//! also show the content and the locations, which say it at length.

use agent_client_protocol::schema::v1::{
    ContentBlock, TextContent, ToolCallContent, ToolCallLocation, ToolKind,
};
use pluto_engine::agent::{ApprovalCall, ExternalFilesView};
use pluto_engine::tools::ExternalOperation;
use pluto_engine::visible::{visible_path, visible_text};

pub(crate) const ALLOW_ONCE_NAME: &str = "Allow once";
pub(crate) const ALLOW_SESSION_NAME: &str = "Allow for this session";

/// The parts of a tool call that tell which files it is about.
#[derive(Debug)]
pub(crate) struct ExternalCallFields {
    pub(crate) title: String,
    pub(crate) kind: ToolKind,
    pub(crate) content: Vec<ToolCallContent>,
    pub(crate) locations: Vec<ToolCallLocation>,
}

impl ExternalCallFields {
    /// `None` for a call that asks for something else.
    pub(crate) fn of(call: &ApprovalCall) -> Option<Self> {
        let files = call.external_files()?;
        Some(Self {
            title: title(&call.name, files),
            kind: match files.operation() {
                ExternalOperation::Read => ToolKind::Read,
                ExternalOperation::Write => ToolKind::Edit,
            },
            content: vec![ToolCallContent::from(ContentBlock::Text(TextContent::new(
                content(files),
            )))],
            // JSON has no way to name a path that is not UTF-8, and one such
            // path would stop the whole request.
            locations: files
                .targets
                .iter()
                .filter(|file| file.path.to_str().is_some())
                .map(|file| ToolCallLocation::new(file.path.clone()))
                .collect(),
        })
    }
}

/// The name of the option that allows only this call.
pub(crate) fn once_name(files: &ExternalFilesView) -> String {
    let what = match files.operation() {
        ExternalOperation::Read => "read",
        ExternalOperation::Write => "write",
    };
    let coverage = files
        .coverage()
        .map(|coverage| format!(" {coverage}"))
        .unwrap_or_default();
    format!("{ALLOW_ONCE_NAME}. This {what} only.{coverage}")
}

/// The name of the option that allows more than this call, or `None` if there
/// is nothing more to allow.
pub(crate) fn session_name(files: &ExternalFilesView) -> Option<String> {
    let scope = files.session_scope.as_ref()?;
    let coverage = scope.session_coverage(&visible_path(scope.path()));
    Some(format!("{ALLOW_SESSION_NAME}. {coverage}"))
}

fn title(tool: &str, files: &ExternalFilesView) -> String {
    let summary = files.summary();
    let summary = summary.trim_end_matches('.');
    let paths: Vec<_> = files
        .targets
        .iter()
        .map(|file| code(&file.shown_path()))
        .collect();
    format!("{}: {summary}: {}", visible_text(tool), paths.join(", "))
}

fn content(files: &ExternalFilesView) -> String {
    let mut text = files.summary();
    text.push('\n');
    for file in &files.targets {
        text.push_str(&format!("\n- {}", code(&file.shown_path())));
        if let Some(argument) = file.shown_argument() {
            text.push_str(&format!("\n  - asked for: {}", code(&argument)));
        }
        for note in file.notes(files.action) {
            text.push_str(&format!("\n  - {note}"));
        }
    }
    text.push_str(&format!("\n\n{}", once_name(files)));
    if let Some(scope) = &files.session_scope {
        let coverage = scope.session_coverage(&code(&visible_path(scope.path())));
        text.push_str(&format!("\n\n{ALLOW_SESSION_NAME}. {coverage}"));
    }
    text
}

/// A Markdown code span, so that no part of `text` turns into a link or into
/// other markup.
fn code(text: &str) -> String {
    let longest_run = text
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest_run + 1);
    if longest_run == 0 {
        format!("{fence}{text}{fence}")
    } else {
        format!("{fence} {text} {fence}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_engine::agent::ExternalFileView;
    use pluto_engine::tools::{ExternalAction, ExternalReadGrant, PathArgument};

    fn file(raw: &str, path: &str) -> ExternalFileView {
        ExternalFileView {
            argument: PathArgument::Named("absolute_path"),
            raw: raw.to_string(),
            path: path.into(),
            exists: true,
            missing_folders: 0,
            is_credential: false,
        }
    }

    fn call(name: &str, files: ExternalFilesView) -> ApprovalCall {
        ApprovalCall::for_external_files("id", name, "{}", files)
    }

    fn shown(call: &ApprovalCall) -> (ExternalCallFields, String) {
        let fields = ExternalCallFields::of(call).unwrap();
        let [ToolCallContent::Content(content)] = fields.content.as_slice() else {
            panic!("{:?}", fields.content);
        };
        let ContentBlock::Text(text) = &content.content else {
            panic!("{content:?}");
        };
        let text = text.text.clone();
        (fields, text)
    }

    #[test]
    fn a_folder_read_says_what_each_option_covers() {
        let files = ExternalFilesView {
            action: ExternalAction::ReadFolder,
            targets: vec![file("reports-link", "/data/reports")],
            session_scope: Some(ExternalReadGrant::DirSubtree {
                canonical_dir: "/data/reports".into(),
            }),
        };
        let (fields, text) = shown(&call("list_directory", files.clone()));
        assert_eq!(
            fields.title,
            "list_directory: Reads a folder outside the workspace: `/data/reports`"
        );
        assert_eq!(fields.kind, ToolKind::Read);
        assert_eq!(fields.locations, [ToolCallLocation::new("/data/reports")]);
        assert_eq!(
            text,
            "Reads a folder outside the workspace.\n\n\
             - `/data/reports`\n  - asked for: `reports-link`\n\n\
             Allow once. This read only. Covers everything inside the folder except credential \
             files and Pluto's own data.\n\n\
             Allow for this session. Every read of `/data/reports` and everything inside it, \
             except credential files and Pluto's own data. Includes child agents. Lasts until \
             the session closes."
        );
        assert_eq!(
            session_name(&files).unwrap(),
            "Allow for this session. Every read of /data/reports and everything inside it, \
             except credential files and Pluto's own data. Includes child agents. Lasts until \
             the session closes."
        );
    }

    #[test]
    fn a_write_names_every_file_and_no_session() {
        let files = ExternalFilesView {
            action: ExternalAction::Edit,
            targets: vec![file("/a", "/a"), file("/b", "/b"), file("/c", "/c")],
            session_scope: None,
        };
        let (fields, text) = shown(&call("edit_file", files.clone()));
        assert_eq!(
            fields.title,
            "edit_file: Edits 3 files outside the workspace: `/a`, `/b`, `/c`"
        );
        assert_eq!(fields.kind, ToolKind::Edit);
        assert_eq!(fields.locations.len(), 3);
        assert!(text.ends_with("- `/a`\n- `/b`\n- `/c`\n\nAllow once. This write only."));
        assert_eq!(session_name(&files), None);
    }

    #[test]
    fn a_path_cannot_become_markup() {
        assert_eq!(code("/a/[b](c)*_"), "`/a/[b](c)*_`");
        assert_eq!(code("/a`b"), "`` /a`b ``");
        assert_eq!(code("`/a``b"), "``` `/a``b ```");
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_text_does_not_stop_the_request() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let mut bytes = file("x", "/x");
        bytes.path = OsStr::from_bytes(b"/a/\xff").into();
        let files = ExternalFilesView {
            action: ExternalAction::ReadFile,
            targets: vec![bytes, file("/b", "/b")],
            session_scope: None,
        };
        let (fields, _) = shown(&call("read_file", files));
        assert!(fields.title.contains("`/a/\\xff`"), "{}", fields.title);
        assert_eq!(fields.locations, [ToolCallLocation::new("/b")]);
        serde_json::to_string(&fields.locations).unwrap();
    }

    #[test]
    fn a_call_that_asks_for_something_else_is_left_alone() {
        let reason = pluto_engine::tools::ApprovalReason::SandboxUnavailable;
        let call = ApprovalCall::new("id", "bash", "{}", reason);
        assert!(ExternalCallFields::of(&call).is_none());
    }
}
