//! Checked root-record reports for the Program Status Protocol (OSC 7501).

use base64::{Engine as _, engine::general_purpose::STANDARD};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Permission,
    Question,
    Auth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Working,
    Blocked(Kind),
    Done,
    Error,
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EncodeError {
    #[error("app must contain 1 to 32 ASCII letters, digits, underscores, dots, pluses or hyphens")]
    InvalidApp,
    #[error("message exceeds 2048 UTF-8 bytes")]
    MessageTooLong,
    #[error("message contains a control character")]
    ControlCharacter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    bytes: String,
    clear: String,
}

impl Report {
    pub fn new(state: State, app: &str, message: Option<&str>) -> Result<Self, EncodeError> {
        if app.is_empty()
            || app.len() > 32
            || !app
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte))
        {
            return Err(EncodeError::InvalidApp);
        }
        if let Some(message) = message {
            if message.len() > 2048 {
                return Err(EncodeError::MessageTooLong);
            }
            if message.chars().any(char::is_control) {
                return Err(EncodeError::ControlCharacter);
            }
        }
        let name = match state {
            State::Idle => "idle",
            State::Working => "working",
            State::Blocked(_) => "blocked",
            State::Done => "done",
            State::Error => "error",
            State::Clear => "clear",
        };
        let mut bytes = format!("\x1b]7501;state={name}");
        if let State::Blocked(kind) = state {
            bytes.push_str(":kind=");
            bytes.push_str(match kind {
                Kind::Permission => "permission",
                Kind::Question => "question",
                Kind::Auth => "auth",
            });
        }
        bytes.push_str(":app=");
        bytes.push_str(app);
        if let Some(message) = message {
            bytes.push_str(":msg=");
            STANDARD.encode_string(message, &mut bytes);
        }
        bytes.push_str("\x1b\\");
        Ok(Self {
            bytes,
            clear: format!("\x1b]7501;state=clear:app={app}\x1b\\"),
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.as_bytes()
    }

    pub(crate) fn clear_bytes(&self) -> &[u8] {
        self.clear.as_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_bytes_for_every_state_and_kind() {
        for (state, pairs) in [
            (State::Idle, "idle"),
            (State::Working, "working"),
            (State::Done, "done"),
            (State::Error, "error"),
            (State::Clear, "clear"),
            (State::Blocked(Kind::Permission), "blocked:kind=permission"),
            (State::Blocked(Kind::Question), "blocked:kind=question"),
            (State::Blocked(Kind::Auth), "blocked:kind=auth"),
        ] {
            assert_eq!(
                Report::new(state, "test", None).unwrap().as_bytes(),
                format!("\x1b]7501;state={pairs}:app=test\x1b\\").as_bytes()
            );
        }
    }

    #[test]
    fn base64_padding_and_utf8_are_exact() {
        for (message, encoded) in [
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("", ""),
            ("é", "w6k="),
        ] {
            assert_eq!(
                Report::new(State::Working, "a_1.+-", Some(message))
                    .unwrap()
                    .as_bytes(),
                format!("\x1b]7501;state=working:app=a_1.+-:msg={encoded}\x1b\\").as_bytes()
            );
        }
    }

    #[test]
    fn limits_include_utf8_bytes_and_all_control_characters() {
        assert!(
            Report::new(State::Idle, &"a".repeat(32), Some(&"é".repeat(1024)))
                .unwrap()
                .as_bytes()
                .len()
                < 4096
        );
        for app in ["", "a:b", "a;b", "a b", "é", "a\n", &"a".repeat(33)] {
            assert_eq!(
                Report::new(State::Idle, app, None),
                Err(EncodeError::InvalidApp)
            );
        }
        assert_eq!(
            Report::new(State::Idle, "a", Some(&"a".repeat(2049))),
            Err(EncodeError::MessageTooLong)
        );
        for code in (0..=31).chain(127..=159) {
            let message = char::from_u32(code).unwrap().to_string();
            assert_eq!(
                Report::new(State::Idle, "a", Some(&message)),
                Err(EncodeError::ControlCharacter)
            );
        }
    }
}
