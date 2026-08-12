//! Offline measurement of the context optimisations against recorded sessions.
//!
//! The trim and the read ledger are deterministic functions of a conversation's
//! *shape* — role sequence, message sizes, tool-call linkage, and whether two
//! reads returned the same bytes. None of that needs the conversation's content,
//! so the corpus this measures is an anonymised fixture rather than a session
//! database: no home paths, no source, no transcripts, and a text file git can
//! diff instead of a binary blob it can only replace.
//!
//! Measure the current algorithms against the committed corpus:
//!
//! ```text
//! cargo test -p pluto-engine --lib replay -- --ignored --nocapture
//! ```
//!
//! Re-derive the corpus from your own database (rarely — only when the recorded
//! sessions no longer represent how the agent is used):
//!
//! ```text
//! PLUTO_REPLAY_DB=~/.pluto/pluto.db \
//!   cargo test -p pluto-engine --lib export_replay_corpus -- --ignored --nocapture
//! ```
//!
//! **What this measures and what it cannot.** Given the same conversation, it
//! measures how the request changes. It cannot measure the counterfactual: the
//! recorded sessions were produced *under the old algorithm*, so their re-reads
//! are already in the history. A session run under the new one diverges, and
//! mostly toward doing less work. The trim figures are a floor; the ledger
//! figure is an upper bound.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::context::{DEFAULT_MAX_HISTORY_BYTES, message_bytes, pinned_prompts, trim_history};
use crate::providers::{ToolCall, ToolCallId};
use crate::store::{HistoryStore, Message, Role, SqliteStore};

/// Where the committed corpus lives, relative to the crate root.
const CORPUS: &str = "tests/corpus/sessions.json";

// ---------------------------------------------------------------------------
// The corpus: a conversation's shape, with none of its content
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct Corpus {
    /// How the corpus was produced, so a stale one is recognisable as stale.
    provenance: String,
    sessions: Vec<CorpusSession>,
}

#[derive(Serialize, Deserialize)]
struct CorpusSession {
    /// Sequential, not the original session id — the id identified a real
    /// session on a real machine and is worth nothing here.
    id: String,
    messages: Vec<CorpusMessage>,
}

#[derive(Serialize, Deserialize)]
struct CorpusMessage {
    role: String,
    /// Byte length of the content, which is all `message_bytes` needs.
    content_len: usize,
    /// Truncated digest of the content. Present only on tool results, and only
    /// to answer "did these two reads return the same bytes" — the question the
    /// ledger asks. One-way and 8 hex characters wide, so it identifies nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_len: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<CorpusCall>,
}

#[derive(Serialize, Deserialize)]
struct CorpusCall {
    id: String,
    name: String,
    args_len: usize,
    /// The `absolute_path` a `read_file` asked for, pseudonymised. The mapping
    /// is stable within a session, so repeat reads of one file still look like
    /// repeat reads of one file — which is the whole point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    /// Whether the call carried `start_line`/`end_line`. Ranged reads sit
    /// outside the ledger, so the distinction has to survive.
    #[serde(default)]
    ranged: bool,
}

impl CorpusMessage {
    /// Rebuild a `Message` whose *size* matches the original exactly and whose
    /// content is filler. Every number this harness reports is a function of
    /// sizes and linkage, so the reconstruction is faithful where it counts.
    fn to_message(&self) -> Message {
        Message {
            role: match self.role.as_str() {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                "tool" => Role::Tool,
                _ => Role::System,
            },
            content: "x".repeat(self.content_len),
            tool_call_id: self.tool_call_id.clone(),
            tool_calls: self
                .tool_calls
                .iter()
                .map(|call| ToolCall {
                    id: ToolCallId::new(call.id.clone()),
                    name: call.name.clone(),
                    args: synthetic_args(call),
                })
                .collect(),
            reasoning: self.reasoning_len.map(|len| "r".repeat(len)),
            tool_status: None,
        }
    }
}

/// Arguments of the recorded length, and — for `read_file` — of the recorded
/// shape, since `trim_history` parses them to decide which ledger entries to
/// forget.
fn synthetic_args(call: &CorpusCall) -> String {
    let Some(path) = &call.path else {
        return "x".repeat(call.args_len);
    };
    let mut args = serde_json::json!({ "absolute_path": path });
    if call.ranged {
        args["start_line"] = serde_json::json!(1);
        args["end_line"] = serde_json::json!(50);
    }
    let rendered = args.to_string();
    // Padded back to the recorded width. Arguments count toward `message_bytes`,
    // so a pseudonym shorter than the real path would quietly shrink every
    // assistant message that issued a read and skew the trim comparison — it
    // shifted "messages lost" by 13% at a 128 KB budget before this.
    let Some(slack) = call.args_len.checked_sub(rendered.len() + PAD_OVERHEAD) else {
        return rendered;
    };
    args["_pad"] = serde_json::json!("x".repeat(slack));
    args.to_string()
}

/// Bytes `{"_pad":""}` adds beyond its filler: the key, quotes, colon, comma.
const PAD_OVERHEAD: usize = 10;

// ---------------------------------------------------------------------------
// Export: session database -> corpus
// ---------------------------------------------------------------------------

/// Rebuild `tests/corpus/sessions.json` from a real session database.
///
/// Ignored and opt-in: it needs a database that only exists on a machine where
/// the agent has actually run, and it rewrites a committed fixture.
#[tokio::test]
#[ignore = "rebuilds the committed corpus; needs PLUTO_REPLAY_DB"]
async fn export_replay_corpus() {
    let raw = std::env::var("PLUTO_REPLAY_DB").expect("set PLUTO_REPLAY_DB to a pluto.db path");
    let store = SqliteStore::connect(&expand_home(&raw))
        .await
        .expect("open session database");
    let summaries = store.list_sessions().await.expect("list sessions");

    let mut sessions = Vec::new();
    let mut messages_seen = 0usize;
    for (index, summary) in summaries.iter().enumerate() {
        let history = store.load_history(&summary.id).await.expect("load history");
        if history.len() < 2 {
            continue;
        }
        messages_seen += history.len();
        // Per-session, so a path pseudonym cannot be correlated across sessions.
        let mut paths: HashMap<String, String> = HashMap::new();
        let messages = history
            .iter()
            .map(|message| anonymise(message, &mut paths))
            .collect();
        sessions.push(CorpusSession {
            id: format!("s{index:02}"),
            messages,
        });
    }

    let corpus = Corpus {
        provenance: format!(
            "shape of {} sessions / {messages_seen} messages; content replaced by filler of the \
             original length, paths pseudonymised per session, tool results identified by an \
             8-character digest so repeat reads remain detectable",
            sessions.len()
        ),
        sessions,
    };

    let path = corpus_path();
    std::fs::create_dir_all(path.parent().expect("corpus parent")).expect("create corpus dir");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&corpus).expect("serialise corpus"),
    )
    .expect("write corpus");
    println!(
        "wrote {} ({} KB)\n{}",
        path.display(),
        std::fs::metadata(&path)
            .map(|m| m.len() / 1024)
            .unwrap_or(0),
        corpus.provenance
    );
}

fn anonymise(message: &Message, paths: &mut HashMap<String, String>) -> CorpusMessage {
    let tool_calls = message
        .tool_calls
        .iter()
        .map(|call| {
            let parsed = serde_json::from_str::<serde_json::Value>(&call.args).ok();
            let ranged = parsed.as_ref().is_some_and(|args| {
                args.get("start_line").is_some() || args.get("end_line").is_some()
            });
            let path = parsed
                .as_ref()
                .and_then(|args| args.get("absolute_path"))
                .and_then(|value| value.as_str())
                .map(|real| {
                    let next = paths.len();
                    paths
                        .entry(real.to_string())
                        .or_insert_with(|| format!("path{next:03}"))
                        .clone()
                });
            CorpusCall {
                id: call.id.as_str().to_string(),
                name: call.name.clone(),
                args_len: call.args.len(),
                path,
                ranged,
            }
        })
        .collect();

    CorpusMessage {
        role: format!("{:?}", message.role).to_lowercase(),
        content_len: message.content.len(),
        content_hash: (message.role == Role::Tool).then(|| short_digest(&message.content)),
        reasoning_len: message.reasoning.as_ref().map(String::len),
        tool_call_id: message.tool_call_id.clone(),
        tool_calls,
    }
}

/// Eight hex characters of SHA-256: enough to tell two tool results apart,
/// far too little to recover either.
fn short_digest(content: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(content.as_bytes());
    format!("{digest:x}")[..8].to_string()
}

// ---------------------------------------------------------------------------
// Measurement
// ---------------------------------------------------------------------------

/// The trim as it stood before elision: drop whole messages from the front, in
/// `budget / 2` chunks, pinning the opening and newest prompts.
///
/// Inlined because it no longer exists in the codebase. It is the baseline the
/// measurement is against, and having both in one process is what makes the
/// comparison a comparison. Faithful to `trim_history` as of the commit before
/// elision landed.
fn trim_history_legacy(history: &mut Vec<Message>, budget: usize) -> usize {
    let total: usize = history.iter().map(message_bytes).sum();
    if total <= budget || history.is_empty() {
        return 0;
    }
    let chunk = (budget / 2).max(1);
    let target = (total - budget).div_ceil(chunk) * chunk;

    let mut dropped_bytes = 0usize;
    let mut start = 0usize;
    while start < history.len() && dropped_bytes < target {
        dropped_bytes += message_bytes(&history[start]);
        start += 1;
    }
    start = start.min(history.len() - 1);
    while start > 0 && history[start].role == Role::Tool {
        start -= 1;
    }
    if start == 0 {
        return 0;
    }
    let pinned = pinned_prompts(history, start);
    let dropped = start - pinned.len();
    history.drain(..start);
    for (offset, prompt) in pinned.into_iter().enumerate() {
        history.insert(offset, prompt);
    }
    dropped
}

/// Totals for one algorithm across every reconstructed request.
#[derive(Default)]
struct Totals {
    request_bytes: usize,
    messages_lost: usize,
    /// Reasoning traces still present in the request, summed over requests. The
    /// irreplaceable part of a conversation, and 1.2% of its bytes.
    reasoning_kept: usize,
}

/// What a session's requests would carry under `trim`.
///
/// A request happened before each assistant message, carrying everything before
/// it — so the prefix ending at each assistant message is one request. This
/// undercounts tool-call round-trips, and does so identically for both
/// algorithms, which is what a comparison needs.
fn replay(history: &[Message], mut trim: impl FnMut(&mut Vec<Message>) -> usize) -> Totals {
    let mut totals = Totals::default();
    for (index, message) in history.iter().enumerate() {
        if message.role != Role::Assistant {
            continue;
        }
        let mut request: Vec<Message> = history[..index].to_vec();
        totals.messages_lost += trim(&mut request);
        totals.request_bytes += request.iter().map(message_bytes).sum::<usize>();
        totals.reasoning_kept += request
            .iter()
            .filter(|message| message.reasoning.is_some())
            .count();
    }
    totals
}

/// Whole-file reads, how many the ledger would answer with a digest, and the
/// bytes that saves.
///
/// A whole-file `read_file` whose result digest matches the last one for the
/// same path is exactly the case the ledger short-circuits: same path, same
/// bytes, same sha256.
fn ledger_savings(session: &CorpusSession) -> (usize, usize, usize) {
    // Roughly the length of the unchanged-file notice that replaces the content.
    const NOTICE_BYTES: usize = 220;

    let reads: HashMap<&str, &CorpusCall> = session
        .messages
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .filter(|call| call.name == "read_file" && !call.ranged && call.path.is_some())
        .map(|call| (call.id.as_str(), call))
        .collect();

    let mut last_seen: HashMap<&str, &str> = HashMap::new();
    let (mut total, mut answered, mut saved) = (0usize, 0usize, 0usize);
    for message in session.messages.iter().filter(|m| m.role == "tool") {
        let Some(call) = message.tool_call_id.as_deref().and_then(|id| reads.get(id)) else {
            continue;
        };
        let (Some(path), Some(hash)) = (call.path.as_deref(), message.content_hash.as_deref())
        else {
            continue;
        };
        total += 1;
        if last_seen.get(path) == Some(&hash) {
            answered += 1;
            saved += message.content_len.saturating_sub(NOTICE_BYTES);
        }
        last_seen.insert(path, hash);
    }
    (total, answered, saved)
}

#[tokio::test]
#[ignore = "measurement, not an assertion: run it to see the numbers"]
async fn replay_measures_the_context_optimisations() {
    let budget = std::env::var("PLUTO_REPLAY_BUDGET")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_MAX_HISTORY_BYTES);
    let corpus = load_corpus();

    let (mut old, mut new) = (Totals::default(), Totals::default());
    let (mut all_reads, mut all_answered, mut all_saved) = (0usize, 0usize, 0usize);
    let mut rows = Vec::new();

    for session in &corpus.sessions {
        let history: Vec<Message> = session
            .messages
            .iter()
            .map(CorpusMessage::to_message)
            .collect();
        let before = replay(&history, |request| trim_history_legacy(request, budget));
        let after = replay(&history, |request| trim_history(request, budget).dropped);
        let (reads, answered, saved) = ledger_savings(session);

        rows.push((
            session.id.clone(),
            history.len(),
            before.request_bytes,
            after.request_bytes,
            reads,
            answered,
        ));
        old.request_bytes += before.request_bytes;
        old.messages_lost += before.messages_lost;
        old.reasoning_kept += before.reasoning_kept;
        new.request_bytes += after.request_bytes;
        new.messages_lost += after.messages_lost;
        new.reasoning_kept += after.reasoning_kept;
        all_reads += reads;
        all_answered += answered;
        all_saved += saved;
    }

    println!("\ncorpus: {}", corpus.provenance);
    println!("budget: {} KB per request\n", budget / 1024);
    println!(
        "{:<8} {:>6} {:>11} {:>11} {:>8} {:>7} {:>8}",
        "session", "msgs", "before KB", "after KB", "delta", "reads", "cached"
    );
    for (id, messages, before, after, reads, answered) in &rows {
        if *before == 0 && *reads == 0 {
            continue;
        }
        let delta = if *before == 0 {
            0.0
        } else {
            100.0 - (*after as f64 / *before as f64) * 100.0
        };
        println!(
            "{id:<8} {messages:>6} {:>11} {:>11} {delta:>7.0}% {reads:>7} {answered:>8}",
            before / 1024,
            after / 1024,
        );
    }

    let trim_delta = if old.request_bytes == 0 {
        0.0
    } else {
        100.0 - (new.request_bytes as f64 / old.request_bytes as f64) * 100.0
    };
    println!("\n--- totals across {} sessions ---", rows.len());
    println!("request bytes before : {} KB", old.request_bytes / 1024);
    println!("request bytes after  : {} KB", new.request_bytes / 1024);
    println!("trim reduction       : {trim_delta:.1}%  <- expected to be ~0; see below");
    println!(
        "messages lost        : {} -> {}  ({:.0}% fewer)",
        old.messages_lost,
        new.messages_lost,
        100.0 - 100.0 * new.messages_lost as f64 / old.messages_lost.max(1) as f64
    );
    println!(
        "reasoning retained   : {} -> {}",
        old.reasoning_kept, new.reasoning_kept
    );
    println!(
        "\nwhole-file reads     : {all_reads}, of which unchanged repeats: {all_answered} ({:.0}%)",
        100.0 * all_answered as f64 / all_reads.max(1) as f64
    );
    println!(
        "ledger would save    : {} KB of resent tool output",
        all_saved / 1024
    );
    println!(
        "\nRequest size is not where elision pays, and this number says so: both\n\
         algorithms trim to the same budget, so both send about a budget's worth,\n\
         and a stub costs bytes where a dropped message costs none. What changes\n\
         is what those bytes ARE — the same request now carries the reasoning\n\
         trail instead of raw tool output. Direct byte savings are the ledger's."
    );
}

/// The corpus is a committed fixture, so a missing or unparseable one is a
/// broken checkout rather than a condition to handle.
fn load_corpus() -> Corpus {
    let path = corpus_path();
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&raw).expect("parse corpus")
}

fn corpus_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(CORPUS)
}

/// `~` expansion, so the documented command line works as written.
fn expand_home(raw: &str) -> String {
    match (raw.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => raw.to_string(),
    }
}
