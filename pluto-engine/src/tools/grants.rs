//! What a host-approval grant is *about*, and the rules that reuse one.
//!
//! A grant has to answer "does this new call fall under something the user
//! already approved?". Answering it from the tool name alone means approving
//! one `bash` call authorizes every later `bash` call, including ones the user
//! would have refused. Answering it from the raw argument string is worse: it
//! looks precise and is not, because a shell expands what it is given.
//!
//! So the *tool* produces a [`GrantKey`] describing what it is about to do, in
//! a form that can be compared. The runner never parses tool arguments.

use std::time::SystemTime;

use crate::tools::ApprovalReason;

/// The comparable identity of a call, for grant reuse.
///
/// Three variants because there are exactly three honest answers a tool can
/// give: "here are my arguments, compare them positionally", "I can only
/// promise this exact string means what it says", and "I cannot describe this
/// in a way that is safe to reuse".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantKey {
    /// Tokenized arguments, compared by prefix: a rule for `["cargo", "test"]`
    /// covers `cargo test --lib`.
    ///
    /// Only ever built from input that survived [`GrantKey::for_shell_command`]'s
    /// metacharacter rejection, because prefix comparison is exactly what a
    /// shell operator defeats — `cargo test && rm -rf /` tokenizes to a token
    /// list whose first two entries are `cargo` and `test`.
    Argv(Vec<String>),
    /// A string reusable only against an identical string. Never compared by
    /// prefix; see [`GrantKey::matches`].
    Exact(String),
    /// Not reusable. Matches nothing, and cannot found a rule.
    ///
    /// The default for every tool that has not opted in, so a tool that starts
    /// requiring host approval degrades to per-call approval rather than
    /// inheriting a match rule nobody designed for it.
    Opaque,
}

/// Characters that give a shell — `sh -c` on unix, `cmd.exe /C` on windows —
/// the power to run something other than the command that appears first.
///
/// Deliberately a rejection list over the whole string rather than a parser.
/// The question here is not "what does this command do", which is undecidable
/// without being a shell; it is "can positional comparison be trusted", and any
/// one of these is enough to answer no. Quotes and backslash are included even
/// though a tokenizer could handle them: excluding them means the surviving
/// input has exactly one whitespace-splitting, so the splitter cannot disagree
/// with the shell about token boundaries.
///
/// `^` and `%` are here for `cmd.exe` (escape and variable expansion), not for
/// `sh`. A key is compared against rules that may have been recorded on another
/// platform, so the union is the safe set.
const SHELL_METACHARACTERS: &[char] = &[
    ';', '&', '|', '<', '>', '(', ')', '$', '`', '"', '\'', '\\', '*', '?', '[', ']', '{', '}',
    '~', '!', '#', '^', '%', '\n', '\r',
];

impl GrantKey {
    /// Classify a shell command string.
    ///
    /// Returns [`GrantKey::Argv`] only when positional comparison is safe;
    /// otherwise [`GrantKey::Exact`], which reuses the approval for a byte
    /// identical command and nothing else.
    pub fn for_shell_command(command: &str) -> Self {
        let trimmed = command.trim();
        if trimmed.is_empty() {
            return Self::Opaque;
        }
        if trimmed.contains(SHELL_METACHARACTERS) {
            return Self::Exact(trimmed.to_string());
        }
        let argv: Vec<String> = trimmed.split_whitespace().map(str::to_string).collect();
        // `trimmed` is non-empty and metacharacter-free, so this holds; the
        // check is here so a future change to the trim/split pair cannot
        // produce an empty prefix, which would match every call.
        if argv.is_empty() {
            return Self::Opaque;
        }
        Self::Argv(argv)
    }

    /// Whether a rule keyed on `self` covers a call keyed on `call`.
    ///
    /// Variants never match across kinds, which is what makes it structurally
    /// impossible for an `Exact` rule to be prefix-compared: there is no arm
    /// that reads an `Exact` rule's contents as a token list.
    fn covers(&self, call: &Self) -> bool {
        match (self, call) {
            // An empty prefix would cover every call; `for_shell_command` never
            // produces one, and a stored rule that somehow holds one is refused
            // here rather than trusted.
            (Self::Argv(prefix), Self::Argv(argv)) => {
                !prefix.is_empty()
                    && argv.len() >= prefix.len()
                    && argv[..prefix.len()] == prefix[..]
            }
            (Self::Exact(rule), Self::Exact(call)) => rule == call,
            (Self::Opaque, _) | (_, Self::Opaque) => false,
            (Self::Argv(_), Self::Exact(_)) | (Self::Exact(_), Self::Argv(_)) => false,
        }
    }
}

/// How long a grant lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantScope {
    /// Until this process exits. Never written to storage.
    Session,
    /// Until `expires_at`, across restarts, within one workspace.
    Workspace { expires_at: SystemTime },
}

/// A previously granted approval, and what it covers.
///
/// `reason` is part of the identity, not a label. [`ApprovalReason`] variants
/// are different privilege levels: `SandboxUnavailable` means "this would have
/// been sandboxed but no runner exists", and `ExplicitHostRequest` means "the
/// model asked to skip the sandbox". Approving the former must never authorize
/// the latter for the same command, so the reason is compared like the key is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRule {
    tool: String,
    reason: ApprovalReason,
    key: GrantKey,
    scope: GrantScope,
}

impl PermissionRule {
    /// Build the rule an approval decision founds, or `None` when the reason
    /// allows no rule or the call cannot be described reusably.
    ///
    /// Returning `Option` rather than a rule with an `Opaque` key keeps a
    /// permanently unmatchable row out of storage: such a rule would be
    /// indistinguishable, to anyone reading `/permissions`, from one that works.
    pub fn from_call(
        tool: impl Into<String>,
        reason: ApprovalReason,
        key: GrantKey,
        scope: GrantScope,
    ) -> Option<Self> {
        if key == GrantKey::Opaque || !reason.may_found_rule() {
            return None;
        }
        Some(Self {
            tool: tool.into(),
            reason,
            key,
            scope,
        })
    }

    pub fn tool(&self) -> &str {
        &self.tool
    }

    pub fn reason(&self) -> ApprovalReason {
        self.reason
    }

    pub fn key(&self) -> &GrantKey {
        &self.key
    }

    pub fn scope(&self) -> GrantScope {
        self.scope
    }

    /// Whether the rule has outlived its scope. Session rules never expire on
    /// their own; the process ending is their expiry.
    pub fn is_expired(&self, now: SystemTime) -> bool {
        match self.scope {
            GrantScope::Session => false,
            GrantScope::Workspace { expires_at } => expires_at <= now,
        }
    }

    /// Builds what [`Self::from_call`] refuses, to reach the matcher's own check.
    #[cfg(test)]
    pub(crate) fn unchecked(
        tool: impl Into<String>,
        reason: ApprovalReason,
        key: GrantKey,
        scope: GrantScope,
    ) -> Self {
        Self {
            tool: tool.into(),
            reason,
            key,
            scope,
        }
    }

    /// Whether this rule authorizes the described call. A rule for a reason
    /// that may not found one never does.
    pub fn matches(&self, tool: &str, reason: ApprovalReason, key: &GrantKey) -> bool {
        reason.may_found_rule()
            && self.tool == tool
            && self.reason == reason
            && self.key.covers(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn argv(tokens: &[&str]) -> GrantKey {
        GrantKey::Argv(tokens.iter().map(|token| token.to_string()).collect())
    }

    fn session_rule(tool: &str, reason: ApprovalReason, key: GrantKey) -> PermissionRule {
        PermissionRule::from_call(tool, reason, key, GrantScope::Session).expect("non-opaque key")
    }

    #[test]
    fn a_rule_is_founded_and_matched_only_for_a_reason_that_allows_it() {
        for reason in crate::tools::ALL_APPROVAL_REASONS.iter().copied() {
            let allowed = match reason {
                ApprovalReason::ExplicitHostRequest
                | ApprovalReason::SandboxUnavailable
                | ApprovalReason::ExternalNetworkRequest => true,
                ApprovalReason::McpToolCall
                | ApprovalReason::ExternalFileRead
                | ApprovalReason::ExternalFileWrite => false,
            };
            let key = argv(&["cargo", "test"]);
            let founded =
                PermissionRule::from_call("bash", reason, key.clone(), GrantScope::Session);
            assert_eq!(founded.is_some(), allowed, "{reason:?}");
            let rule = PermissionRule::unchecked("bash", reason, key.clone(), GrantScope::Session);
            assert_eq!(rule.matches("bash", reason, &key), allowed, "{reason:?}");
        }
    }

    #[test]
    fn a_plain_command_tokenizes_for_prefix_matching() {
        assert_eq!(
            GrantKey::for_shell_command("cargo test --lib"),
            argv(&["cargo", "test", "--lib"])
        );
        assert_eq!(
            GrantKey::for_shell_command("  cargo   test  "),
            argv(&["cargo", "test"])
        );
    }

    #[test]
    fn an_empty_command_is_opaque() {
        assert_eq!(GrantKey::for_shell_command(""), GrantKey::Opaque);
        assert_eq!(GrantKey::for_shell_command("   "), GrantKey::Opaque);
    }

    /// The defect this whole module exists for: a shell operator lets a command
    /// keep a benign prefix while doing something else entirely.
    #[test]
    fn a_shell_operator_defeats_prefix_matching_so_it_never_tokenizes() {
        for command in [
            "cargo test && rm -rf /",
            "cargo test; rm -rf /",
            "cargo test | tee out",
            "cargo test $(rm -rf /)",
            "cargo test `rm -rf /`",
            "cargo test > /etc/passwd",
            "cargo test &",
        ] {
            assert_eq!(
                GrantKey::for_shell_command(command),
                GrantKey::Exact(command.trim().to_string()),
                "{command:?} must not become a prefix-matchable argv"
            );
        }

        let rule = session_rule(
            "bash",
            ApprovalReason::ExplicitHostRequest,
            GrantKey::for_shell_command("cargo test"),
        );
        assert!(!rule.matches(
            "bash",
            ApprovalReason::ExplicitHostRequest,
            &GrantKey::for_shell_command("cargo test && rm -rf /")
        ));
    }

    /// Globs and `~` are shell expansions, so `rm *` is not the command it
    /// appears to be either.
    #[test]
    fn expansions_are_not_tokenized() {
        for command in ["rm *", "ls ~", "cat file?", "echo {a,b}", "ls [ab]"] {
            assert!(
                matches!(GrantKey::for_shell_command(command), GrantKey::Exact(_)),
                "{command:?} expands before execution and must not tokenize"
            );
        }
    }

    #[test]
    fn a_prefix_rule_covers_longer_commands_but_not_shorter_ones() {
        let rule = session_rule(
            "bash",
            ApprovalReason::SandboxUnavailable,
            argv(&["cargo", "test"]),
        );
        let matches = |command: &str| {
            rule.matches(
                "bash",
                ApprovalReason::SandboxUnavailable,
                &GrantKey::for_shell_command(command),
            )
        };

        assert!(matches("cargo test"), "the exact command must match");
        assert!(matches("cargo test --lib"), "a longer command must match");
        assert!(!matches("cargo"), "a shorter command must not match");
        assert!(!matches("cargo build"), "a sibling must not match");
        assert!(
            !matches("cargotest"),
            "token boundaries must be respected, not string prefixes"
        );
    }

    #[test]
    fn an_exact_rule_is_never_prefix_matched() {
        let rule = session_rule(
            "bash",
            ApprovalReason::ExplicitHostRequest,
            GrantKey::Exact("cargo test && ./deploy.sh".to_string()),
        );
        let matches = |command: &str| {
            rule.matches(
                "bash",
                ApprovalReason::ExplicitHostRequest,
                &GrantKey::for_shell_command(command),
            )
        };

        assert!(matches("cargo test && ./deploy.sh"));
        assert!(!matches("cargo test && ./deploy.sh --force"));
        assert!(!matches("cargo test"));
    }

    /// The two reasons are privilege levels. Approving a command because no
    /// sandbox was available must not authorize the model asking to skip the
    /// sandbox for the same command.
    #[test]
    fn a_rule_does_not_cross_approval_reasons() {
        let rule = session_rule(
            "bash",
            ApprovalReason::SandboxUnavailable,
            argv(&["cargo", "test"]),
        );
        let key = GrantKey::for_shell_command("cargo test");

        assert!(rule.matches("bash", ApprovalReason::SandboxUnavailable, &key));
        assert!(!rule.matches("bash", ApprovalReason::ExplicitHostRequest, &key));
    }

    #[test]
    fn a_rule_does_not_cross_tools() {
        let rule = session_rule(
            "bash",
            ApprovalReason::SandboxUnavailable,
            argv(&["cargo", "test"]),
        );
        assert!(!rule.matches(
            "run_command",
            ApprovalReason::SandboxUnavailable,
            &GrantKey::for_shell_command("cargo test")
        ));
    }

    #[test]
    fn opaque_never_matches_in_either_direction() {
        let rule = session_rule(
            "bash",
            ApprovalReason::SandboxUnavailable,
            argv(&["cargo", "test"]),
        );
        assert!(!rule.matches(
            "bash",
            ApprovalReason::SandboxUnavailable,
            &GrantKey::Opaque
        ));

        assert!(
            PermissionRule::from_call(
                "bash",
                ApprovalReason::SandboxUnavailable,
                GrantKey::Opaque,
                GrantScope::Session,
            )
            .is_none(),
            "an opaque call must not found a rule"
        );
    }

    /// An empty prefix would cover every call. `for_shell_command` cannot
    /// produce one, but a decoded storage row could.
    #[test]
    fn an_empty_prefix_covers_nothing() {
        let rule = session_rule(
            "bash",
            ApprovalReason::SandboxUnavailable,
            GrantKey::Argv(Vec::new()),
        );
        assert!(!rule.matches(
            "bash",
            ApprovalReason::SandboxUnavailable,
            &GrantKey::for_shell_command("cargo test")
        ));
    }

    #[test]
    fn session_rules_do_not_expire_and_workspace_rules_do() {
        let now = SystemTime::now();
        let session = session_rule(
            "bash",
            ApprovalReason::SandboxUnavailable,
            argv(&["cargo", "test"]),
        );
        assert!(!session.is_expired(now + Duration::from_secs(86_400 * 365)));

        let workspace = PermissionRule::from_call(
            "bash",
            ApprovalReason::SandboxUnavailable,
            argv(&["cargo", "test"]),
            GrantScope::Workspace {
                expires_at: now + Duration::from_secs(60),
            },
        )
        .expect("non-opaque key");
        assert!(!workspace.is_expired(now));
        assert!(workspace.is_expired(now + Duration::from_secs(61)));
        // The boundary is inclusive: a grant is dead at its expiry instant.
        assert!(workspace.is_expired(now + Duration::from_secs(60)));
    }
}
