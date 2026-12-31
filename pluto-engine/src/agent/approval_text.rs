//! What an approval covers, in the words that every frontend shows. Nothing
//! here decides anything.

use std::path::Path;

use super::approval::{ApprovalCall, ExternalFileView, ExternalFilesView, McpToolView};
use crate::tools::{ExternalAction, ExternalReadGrant, NamespaceId};
use crate::visible::{
    non_ascii_characters, visible_argument, visible_json, visible_path, visible_text,
};

/// How many characters outside ASCII a note names before it only counts them.
const NAMED_CHARACTERS: usize = 6;

impl ExternalFilesView {
    /// What the call does, and to how many files.
    pub fn summary(&self) -> String {
        let files = match self.targets.len() {
            1 => "1 file".to_string(),
            count => format!("{count} files"),
        };
        match self.action {
            ExternalAction::ReadFile => format!("Reads {files} outside the workspace."),
            ExternalAction::ReadFolder => "Reads a folder outside the workspace.".to_string(),
            ExternalAction::Create => format!("Creates {files} outside the workspace."),
            ExternalAction::Replace => {
                format!("Replaces the whole content of {files} outside the workspace.")
            }
            ExternalAction::Append => {
                format!("Adds to the end of {files} outside the workspace.")
            }
            ExternalAction::Edit => format!("Edits {files} outside the workspace."),
            ExternalAction::PreviewEdit => format!(
                "Previews an edit of {files} outside the workspace: reads them and writes nothing."
            ),
        }
    }

    /// What any approval of the call covers beyond the path it names.
    pub fn coverage(&self) -> Option<&'static str> {
        match self.action {
            // Approval of a credential store by its own name covers it.
            ExternalAction::ReadFolder if self.targets.iter().any(|file| file.is_credential) => {
                Some(
                    "Covers everything inside the folder, with the credentials in it. Only \
                     Pluto's own data is left out.",
                )
            }
            ExternalAction::ReadFolder => Some(
                "Covers everything inside the folder except credential files and Pluto's own data.",
            ),
            ExternalAction::ReadFile
            | ExternalAction::Create
            | ExternalAction::Replace
            | ExternalAction::Append
            | ExternalAction::Edit
            | ExternalAction::PreviewEdit => None,
        }
    }
}

impl ExternalFileView {
    /// Where the path leads once every link is followed.
    pub fn shown_path(&self) -> String {
        visible_path(&self.path)
    }

    /// The path as the model wrote it, unless that is the same.
    pub fn shown_argument(&self) -> Option<String> {
        (self.path.as_os_str() != self.raw.as_str()).then(|| visible_argument(&self.raw))
    }

    /// What the user should know about the path that it does not show.
    pub fn notes(&self, action: ExternalAction) -> Vec<String> {
        let mut notes = Vec::new();
        match (self.exists, action) {
            (true, ExternalAction::Create) => {
                notes.push("exists already, and the call will not replace it".to_string());
            }
            (false, ExternalAction::Create) => notes.push(match self.missing_folders {
                0 => "new file".to_string(),
                1 => "new file in a new folder".to_string(),
                folders => format!("new file in {folders} new folders"),
            }),
            (false, _) => notes.push("does not exist yet".to_string()),
            (true, _) => {}
        }
        if self.is_credential {
            notes.push("holds credentials".to_string());
        }
        notes.extend(look_alikes(&self.shown_path()));
        notes
    }
}

impl ExternalReadGrant {
    pub fn path(&self) -> &Path {
        match self {
            Self::File { canonical } => canonical,
            Self::DirSubtree { canonical_dir } => canonical_dir,
        }
    }

    /// What allowing it for the session covers. `path` is [`Self::path`] as the
    /// frontend shows it.
    pub fn session_coverage(&self, path: &str) -> String {
        let inside = match self {
            Self::File { .. } => "",
            Self::DirSubtree { .. } => {
                " and everything inside it, except credential files and Pluto's own data"
            }
        };
        format!(
            "Every read of {path}{inside}. Includes child agents. Lasts until the session closes."
        )
    }
}

impl McpToolView {
    pub fn shown_server(&self) -> &str {
        self.server
            .as_ref()
            .map_or("(not known)", NamespaceId::as_str)
    }

    pub fn shown_tool(&self) -> String {
        visible_argument(&self.tool)
    }

    /// What the user should know about the call that the names do not show.
    pub fn notes(&self) -> Vec<String> {
        let mut notes = vec!["The server runs it outside Pluto's sandbox.".to_string()];
        notes.extend(look_alikes(&self.shown_tool()));
        notes
    }
}

/// The arguments of one call, cut to a size that a prompt can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentPreview {
    pub text: String,
    /// How much of the whole text `text` leaves out at its end.
    pub missing_bytes: usize,
}

impl ArgumentPreview {
    const MAX_BYTES: usize = 4096;
}

impl ApprovalCall {
    /// The arguments as the tool reads them: of two equal keys only the last
    /// one counts.
    pub fn argument_preview(&self) -> ArgumentPreview {
        let mut text = match serde_json::from_str(&self.args) {
            Ok(value) => visible_json(&value),
            Err(_) => visible_text(&self.args),
        };
        let whole = text.len();
        text.truncate(text.floor_char_boundary(ArgumentPreview::MAX_BYTES));
        ArgumentPreview {
            missing_bytes: whole - text.len(),
            text,
        }
    }
}

/// Names each character that could be mistaken for an ASCII one.
fn look_alikes(shown: &str) -> Option<String> {
    let characters = non_ascii_characters(shown);
    if characters.is_empty() {
        return None;
    }
    let named = characters
        .iter()
        .take(NAMED_CHARACTERS)
        .map(|character| {
            let shown = visible_text(character.encode_utf8(&mut [0; 4]));
            format!("{shown} U+{:04X}", u32::from(*character))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let more = match characters.len().saturating_sub(NAMED_CHARACTERS) {
        0 => String::new(),
        more => format!(", and {more} more"),
    };
    Some(format!("not ASCII: {named}{more}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::PathArgument;

    fn file(raw: &str, path: &str) -> ExternalFileView {
        ExternalFileView {
            argument: PathArgument::Named("path"),
            raw: raw.to_string(),
            path: path.into(),
            exists: true,
            missing_folders: 0,
            is_credential: false,
        }
    }

    fn view(action: ExternalAction, targets: Vec<ExternalFileView>) -> ExternalFilesView {
        ExternalFilesView {
            action,
            targets,
            session_scope: None,
        }
    }

    #[test]
    fn the_summary_says_what_happens_to_how_many_files() {
        for (action, one, two) in [
            (
                ExternalAction::ReadFile,
                "Reads 1 file outside the workspace.",
                "Reads 2 files outside the workspace.",
            ),
            (
                ExternalAction::Create,
                "Creates 1 file outside the workspace.",
                "Creates 2 files outside the workspace.",
            ),
            (
                ExternalAction::Replace,
                "Replaces the whole content of 1 file outside the workspace.",
                "Replaces the whole content of 2 files outside the workspace.",
            ),
            (
                ExternalAction::Append,
                "Adds to the end of 1 file outside the workspace.",
                "Adds to the end of 2 files outside the workspace.",
            ),
            (
                ExternalAction::Edit,
                "Edits 1 file outside the workspace.",
                "Edits 2 files outside the workspace.",
            ),
        ] {
            let target = || file("/a", "/a");
            assert_eq!(view(action, vec![target()]).summary(), one);
            assert_eq!(view(action, vec![target(), target()]).summary(), two);
        }
        let preview = view(ExternalAction::PreviewEdit, vec![file("/a", "/a")]);
        assert!(preview.summary().ends_with("writes nothing."));
    }

    #[test]
    fn only_a_folder_covers_more_than_its_path() {
        let folder = |is_credential| {
            let target = ExternalFileView {
                is_credential,
                ..file("/a", "/a")
            };
            view(ExternalAction::ReadFolder, vec![target])
        };
        let coverage = folder(false).coverage().unwrap();
        assert!(coverage.contains("except credential files and Pluto's own data"));
        let coverage = folder(true).coverage().unwrap();
        assert!(
            coverage.contains("with the credentials in it"),
            "{coverage}"
        );
        assert!(!coverage.contains("except credential"), "{coverage}");

        let read = view(ExternalAction::ReadFile, vec![file("/a", "/a")]);
        assert_eq!(read.coverage(), None);
    }

    #[test]
    fn the_argument_is_shown_whenever_its_text_differs() {
        assert_eq!(file("/a/b", "/a/b").shown_argument(), None);
        for raw in ["/a/b/", "/a//b", "/a/./b", "link", "/A/b"] {
            assert_eq!(
                file(raw, "/a/b").shown_argument().as_deref(),
                Some(raw),
                "equal paths are not equal texts"
            );
        }
    }

    #[test]
    fn notes_say_what_the_path_does_not_show() {
        let new = |missing_folders| ExternalFileView {
            exists: false,
            missing_folders,
            ..file("/a", "/a")
        };
        for (target, action, notes) in [
            (file("/a", "/a"), ExternalAction::Replace, vec![]),
            (new(0), ExternalAction::Create, vec!["new file"]),
            (
                new(1),
                ExternalAction::Create,
                vec!["new file in a new folder"],
            ),
            (
                new(3),
                ExternalAction::Create,
                vec!["new file in 3 new folders"],
            ),
            (new(0), ExternalAction::Append, vec!["does not exist yet"]),
            (
                file("/a", "/a"),
                ExternalAction::Create,
                vec!["exists already, and the call will not replace it"],
            ),
            (
                ExternalFileView {
                    is_credential: true,
                    ..file("/a", "/\u{430}")
                },
                ExternalAction::ReadFile,
                vec!["holds credentials", "not ASCII: а U+0430"],
            ),
        ] {
            assert_eq!(target.notes(action), notes, "{action:?}");
        }
    }

    #[test]
    fn a_note_names_a_few_characters_and_counts_the_rest() {
        let note = look_alikes("/\u{430}\u{431}\u{432}\u{433}\u{434}\u{435}\u{436}\u{437}");
        assert_eq!(
            note.as_deref(),
            Some(
                "not ASCII: а U+0430, б U+0431, в U+0432, г U+0433, д U+0434, е U+0435, \
                 and 2 more"
            )
        );
    }

    fn mcp_call(tool: &str, arguments: &str) -> ApprovalCall {
        let server = "docs".parse().unwrap();
        ApprovalCall::for_mcp_tool("call", "mcp__docs__x", arguments, server, tool)
    }

    #[test]
    fn an_mcp_call_names_its_server_and_the_name_the_server_uses() {
        let call = mcp_call("find it\u{1b}[2J\u{202e}\u{430}", "{}");
        let view = call.mcp_tool().unwrap();
        assert_eq!(view.shown_server(), "docs");
        assert_eq!(view.shown_tool(), "\"find it\\u{1b}[2J\\u{202e}\u{430}\"");
        assert_eq!(
            view.notes(),
            [
                "The server runs it outside Pluto's sandbox.",
                "not ASCII: \u{430} U+0430"
            ]
        );
    }

    #[test]
    fn a_preview_shows_what_is_sent_and_how_much_is_missing() {
        let preview = |arguments: &str| mcp_call("x", arguments).argument_preview();
        let shown = preview(r#"{"b":"\u001b[2J\u202e","a":{"d":1,"c":2},"b":"last"}"#);
        assert_eq!(
            shown.text,
            "{\n  \"a\": {\n    \"c\": 2,\n    \"d\": 1\n  },\n  \"b\": \"last\"\n}"
        );
        assert_eq!(shown.missing_bytes, 0);
        let shown = preview(r#"{"a":"\u001b\u202e\n"}"#).text;
        assert_eq!(shown, "{\n  \"a\": \"\\u001b\\u202e\\n\"\n}");
        // The tool refuses these, but the user still reads no raw character.
        assert_eq!(preview("{\u{1b}[2J").text, "{\\u{1b}[2J");

        let around = preview(r#"{"a":""}"#).text.len();
        for (length, missing) in [
            (4096 - around, 0),
            (4097 - around, 1),
            (100_000, 95_904 + around),
        ] {
            let shown = preview(&format!("{{\"a\":\"{}\"}}", "x".repeat(length)));
            assert_eq!(shown.missing_bytes, missing);
            assert_eq!(shown.text.len(), 4096.min(around + length));
        }
        let shown = preview(&format!("{{\"a\":\"{}\"}}", "é".repeat(5000)));
        assert!(shown.text.ends_with('é'));
        assert_eq!(shown.text.len() + shown.missing_bytes, around + 10_000);
    }

    #[test]
    fn a_session_answer_names_what_it_covers_and_for_how_long() {
        let folder = ExternalReadGrant::DirSubtree {
            canonical_dir: "/a".into(),
        };
        let file = ExternalReadGrant::File {
            canonical: "/a".into(),
        };
        for (scope, inside) in [(&folder, true), (&file, false)] {
            let text = scope.session_coverage(&visible_path(scope.path()));
            assert!(text.starts_with("Every read of /a"), "{text}");
            assert!(text.contains("child agents"), "{text}");
            assert!(text.contains("until the session closes"), "{text}");
            assert_eq!(text.contains("everything inside it"), inside, "{text}");
            assert_eq!(text.contains("except credential files"), inside, "{text}");
        }
    }
}
