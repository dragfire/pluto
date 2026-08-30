//! Pure per-path anchor-trust transitions.
//!
//! Kept separate from the tool for the same reason `agent::fsm` is kept
//! separate from task spawning: the legal transitions should be reviewable
//! without reading filesystem, ledger, or diagnostic code.
//!
//! An anchor is a claim about bytes on disk. This table is what decides whether
//! the session has grounds to believe such a claim before it is matched against
//! anything.
//!
//! ```text
//!   ┌──────────┐   a whole-file read, a write, or a   ┌────────────┐
//!   │ Unknown  │ ──────── completed edit ───────────► │   Seen{d}  │ ──┐
//!   └──────────┘                                      └────────────┘ ◄─┘
//!        ▲     │                                            │  a later record
//!        │     │  a ranged read that reached EOF       ┌────────────┐  supersedes
//!        │     └──── (revision recorded, bytes ──────► │Revision{d} │ ──┐
//!        │            never shown)                     └────────────┘ ◄─┘
//!        └──── the ledger has no entry (never read, or
//!              a history trim forgot the read)
//! ```
//!
//! `Seen` and `Revision` both reach [`Verdict::Trusted`] on a digest match.
//! That is a decision, not an oversight: anchors are content-addressed, so an
//! anchor a model formed inside a window either matches the whole file exactly
//! once or is refused as absent or ambiguous — unseen regions cannot be hit by
//! accident, and the digest still pins the revision. The two are kept apart so
//! the *rejection* path can say the file was only ever read as a window, and so
//! that a future change of mind here fails a test rather than passing silently.
//!
//! Two things are deliberately *not* states here.
//!
//! `Stale` is a property of one observation — what the file hashes to right now
//! versus what was recorded — not something the session durably is. Making it a
//! state would need a transition for "the file changed while nobody was
//! looking", which no code can observe. It is a [`Verdict`] instead.
//!
//! `Forgotten` is not an input. A history trim does drop ledger entries, but it
//! does so in `tools::context`, and reaching back into this module would point
//! the dependency the wrong way. The effect still arrives here, as `Unknown`:
//! the ledger simply has no entry. The first version of this file carried a
//! `Forgotten` variant that nothing constructed, and the compiler caught it.

/// What this session knows about one path's contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Trust {
    /// No read of any kind and no write: nothing to believe an anchor against.
    Unknown,
    /// The session has seen exactly the bytes hashing to `digest`.
    Seen { digest: String },
    /// The session knows the file hashes to `digest` but was never shown its
    /// bytes — a ranged read that reached end-of-file records exactly this.
    Revision { digest: String },
}

/// What the ledger recorded for a path, as a state.
///
/// There is deliberately no `transition` function beside this. With `Forgotten`
/// gone the only edge is "a record supersedes whatever came before", which is
/// just construction — a table asserting that would be ceremony, and the
/// interesting logic is all in [`verdict`].
impl Trust {
    /// `visible` is the ledger's own content-visibility flag; it is meaningless
    /// without a digest, so it is only read when one is present.
    pub(super) fn from_ledger(digest: Option<String>, visible: bool) -> Self {
        match (digest, visible) {
            (Some(digest), true) => Trust::Seen { digest },
            (Some(digest), false) => Trust::Revision { digest },
            (None, _) => Trust::Unknown,
        }
    }

    /// Whether the file's bytes were never shown, only hashed. Drives the extra
    /// sentence on anchor rejections: a model that only saw a window has no way
    /// to know its anchor collides with, or is missing from, the rest.
    pub(super) fn window_only(&self) -> bool {
        matches!(self, Trust::Revision { .. })
    }
}

/// Whether anchors may be matched against the file at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The session can vouch for the bytes the anchors describe.
    Trusted,
    /// Never read whole and never written: the anchors are invention.
    NeverRead,
    /// Read, but the file has moved since; the anchors describe bytes that
    /// are gone.
    Stale { read: String },
}

/// Judge one observation of the file against what the session knows.
///
/// `caller_verified` is set when an `expected_sha256` was supplied and already
/// matched. That is a stronger claim than the ledger's, and the only route open
/// to a caller whose reads never reached end-of-file and so recorded nothing at
/// all: those leave [`Trust::Unknown`], which no digest comparison can rescue.
pub(super) fn verdict(state: &Trust, found: &str, caller_verified: bool) -> Verdict {
    if caller_verified {
        return Verdict::Trusted;
    }
    let digest = match state {
        Trust::Unknown => return Verdict::NeverRead,
        Trust::Seen { digest } | Trust::Revision { digest } => digest,
    };
    if digest.eq_ignore_ascii_case(found) {
        Verdict::Trusted
    } else {
        Verdict::Stale {
            read: digest.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(digest: &str) -> Trust {
        Trust::Seen {
            digest: digest.to_string(),
        }
    }

    fn revision(digest: &str) -> Trust {
        Trust::Revision {
            digest: digest.to_string(),
        }
    }

    #[test]
    fn an_absent_ledger_entry_is_unknown_and_a_present_one_is_known() {
        assert_eq!(Trust::from_ledger(None, true), Trust::Unknown);
        assert_eq!(Trust::from_ledger(None, false), Trust::Unknown);
        assert_eq!(Trust::from_ledger(Some("aa".into()), true), known("aa"));
        assert_eq!(
            Trust::from_ledger(Some("aa".into()), false),
            revision("aa"),
            "a record whose bytes were never shown must not claim they were"
        );
    }

    /// The decision item 6 of `EDIT_TOOL_SMALL_MODEL_FRICTION.md` makes
    /// deliberate: a ranged read that pinned the revision authorizes an edit,
    /// because anchors are content-addressed and the digest still catches a
    /// concurrent change. A future change of mind must fail here.
    #[test]
    fn a_revision_only_record_authorizes_an_edit_but_still_goes_stale() {
        assert_eq!(verdict(&revision("aa"), "aa", false), Verdict::Trusted);
        assert_eq!(
            verdict(&revision("aa"), "bb", false),
            Verdict::Stale {
                read: "aa".to_string()
            }
        );
    }

    #[test]
    fn only_a_revision_only_record_is_window_only() {
        assert!(revision("aa").window_only());
        assert!(!known("aa").window_only());
        assert!(!Trust::Unknown.window_only());
    }

    #[test]
    fn a_verdict_needs_matching_bytes_not_merely_a_record() {
        assert_eq!(verdict(&Trust::Unknown, "aa", false), Verdict::NeverRead);
        assert_eq!(verdict(&known("aa"), "aa", false), Verdict::Trusted);
        assert_eq!(
            verdict(&known("aa"), "bb", false),
            Verdict::Stale {
                read: "aa".to_string()
            }
        );
    }

    /// Digests are hexadecimal, and the two sides reach this comparison from
    /// different formatters — one from the read path, one from the caller.
    #[test]
    fn digest_comparison_ignores_hexadecimal_case() {
        assert_eq!(verdict(&known("ABCD"), "abcd", false), Verdict::Trusted);
    }

    /// A caller-supplied digest that already matched is stronger evidence than
    /// the ledger, so it overrides both failing verdicts.
    #[test]
    fn a_verified_caller_digest_overrides_an_unknown_or_stale_ledger() {
        assert_eq!(verdict(&Trust::Unknown, "aa", true), Verdict::Trusted);
        assert_eq!(verdict(&known("aa"), "bb", true), Verdict::Trusted);
    }
}
