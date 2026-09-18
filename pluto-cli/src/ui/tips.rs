//! Session-stable tips, selected before header content reaches the renderer.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tip {
    #[default]
    Commands,
    Models,
    Themes,
    Resume,
}

impl Tip {
    pub(crate) fn for_session(session_id: &str) -> Self {
        const TIPS: [Tip; 4] = [Tip::Commands, Tip::Models, Tip::Themes, Tip::Resume];
        // Session IDs are random UUIDs. A fixed hash keeps the choice stable
        // across redraws and resumes without depending on platform hash seeds.
        let hash = session_id.bytes().fold(2_166_136_261_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
        });
        TIPS[hash as usize % TIPS.len()]
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Commands => "/ for commands",
            Self::Models => "/model to switch models",
            Self::Themes => "/theme to change your theme",
            Self::Resume => "/resume to return to a session",
        }
    }
}
