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
//!   │ Unknown  │ ──────── completed edit ───────────► │  Known{d}  │ ──┐
//!   └──────────┘                                      └────────────┘ ◄─┘
//!        ▲                                                  │  a later record
//!        └──── the ledger has no entry (never read, or ─────┘  supersedes
//!              a history trim forgot the read)
//! ```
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
    /// No whole-file read and no write: nothing to believe an anchor against.
    Unknown,
    /// The session has seen exactly the bytes hashing to `digest`.
    Known { digest: String },
}

/// What the ledger recorded for a path, as a state.
///
/// There is deliberately no `transition` function beside this. With `Forgotten`
/// gone the only edge is "a record supersedes whatever came before", which is
/// just construction — a table asserting that would be ceremony, and the
/// interesting logic is all in [`verdict`].
impl Trust {
    pub(super) fn from_ledger(digest: Option<String>) -> Self {
        match digest {
            Some(digest) => Trust::Known { digest },
            None => Trust::Unknown,
        }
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
/// matched. That is a stronger claim than the ledger's and the only route open
/// to a caller working from ranged reads, which deliberately never record: a
/// window says nothing about the rest of the file, but a whole-file digest the
/// caller can state does.
pub(super) fn verdict(state: &Trust, found: &str, caller_verified: bool) -> Verdict {
    if caller_verified {
        return Verdict::Trusted;
    }
    match state {
        Trust::Unknown => Verdict::NeverRead,
        Trust::Known { digest } if digest.eq_ignore_ascii_case(found) => Verdict::Trusted,
        Trust::Known { digest } => Verdict::Stale {
            read: digest.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(digest: &str) -> Trust {
        Trust::Known {
            digest: digest.to_string(),
        }
    }

    #[test]
    fn an_absent_ledger_entry_is_unknown_and_a_present_one_is_known() {
        assert_eq!(Trust::from_ledger(None), Trust::Unknown);
        assert_eq!(Trust::from_ledger(Some("aa".into())), known("aa"));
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
