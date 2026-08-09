//! Offline measurement of the context optimisations against recorded sessions.
//!
//! The trim and the read ledger are deterministic functions of a conversation,
//! and a session database holds real conversations. So the before/after can be
//! measured by replaying them — no provider, no tokens, no cost.
//!
//! Run it against your own database:
//!
//! ```text
//! PLUTO_REPLAY_DB=~/.pluto/pluto.db \
//!   cargo test -p pluto-engine --lib replay -- --ignored --nocapture
//! ```
//!
//! **What this does and does not measure.** It measures the mechanical byte
//! change: given the same conversation, how much smaller is the request. It
//! cannot measure the counterfactual — the recorded sessions were produced
//! *under the old algorithm*, so their re-reads are already in the history. A
//! session run under the new one would diverge, and mostly in the direction of
//! doing less work. Read the numbers as a floor, not an estimate.

use std::collections::HashMap;

use super::{DEFAULT_MAX_HISTORY_BYTES, message_bytes, pinned_prompts, trim_history};
use crate::store::{HistoryStore, Message, Role, SqliteStore};

/// The trim as it stood before elision: drop whole messages from the front, in
/// `budget / 2` chunks, pinning the opening and newest prompts.
///
/// Kept here rather than imported because it no longer exists in the codebase —
/// it is the baseline this measurement is against, and inlining it is what lets
/// the comparison run in one process. Faithful to `trim_history` as of the
/// commit before elision landed.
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
    /// Reasoning traces still present in the request, summed over requests.
    /// The irreplaceable part of a conversation, and 1.2% of its bytes.
    reasoning_kept: usize,
}

/// Bytes a request would carry under `trim`, summed over every LLM call in the
/// session.
///
/// A request happened before each assistant message, carrying everything before
/// it — so the prefix ending at each assistant message is one request. This
/// undercounts tool-call round-trips slightly and does so identically for both
/// algorithms, which is what matters for a comparison.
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

/// Bytes the read ledger would have saved.
///
/// A whole-file `read_file` whose result is byte-identical to the last result
/// for the same path is exactly the case the ledger answers with a digest: same
/// path, same content, so the same sha256. Ranged reads are excluded, matching
/// the tool.
fn ledger_savings(history: &[Message]) -> (usize, usize, usize) {
    // Roughly the length of the unchanged-file notice that replaces the content.
    const NOTICE_BYTES: usize = 220;

    let mut calls: HashMap<String, String> = HashMap::new();
    for message in history {
        for call in &message.tool_calls {
            if call.name == "read_file" {
                calls.insert(call.id.as_str().to_string(), call.args.clone());
            }
        }
    }

    let mut last_seen: HashMap<String, String> = HashMap::new();
    let (mut reads, mut answered, mut saved) = (0usize, 0usize, 0usize);
    for message in history.iter().filter(|m| m.role == Role::Tool) {
        let Some(args) = message.tool_call_id.as_deref().and_then(|id| calls.get(id)) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(args) else {
            continue;
        };
        if parsed.get("start_line").is_some() || parsed.get("end_line").is_some() {
            continue;
        }
        let Some(path) = parsed.get("absolute_path").and_then(|p| p.as_str()) else {
            continue;
        };
        reads += 1;
        if last_seen.get(path) == Some(&message.content) {
            answered += 1;
            saved += message.content.len().saturating_sub(NOTICE_BYTES);
        }
        last_seen.insert(path.to_string(), message.content.clone());
    }
    (reads, answered, saved)
}

#[tokio::test]
#[ignore = "requires PLUTO_REPLAY_DB pointing at a real session database"]
async fn replay_measures_the_context_optimisations() {
    let Ok(raw_path) = std::env::var("PLUTO_REPLAY_DB") else {
        panic!("set PLUTO_REPLAY_DB to a pluto.db path");
    };
    let path = shellexpand(&raw_path);
    let budget = std::env::var("PLUTO_REPLAY_BUDGET")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_MAX_HISTORY_BYTES);

    let store = SqliteStore::connect(&path)
        .await
        .expect("open session database");
    let sessions = store.list_sessions().await.expect("list sessions");

    let (mut old, mut new) = (Totals::default(), Totals::default());
    let (mut all_reads, mut all_answered, mut all_saved) = (0usize, 0usize, 0usize);
    let mut rows = Vec::new();

    for summary in &sessions {
        let history = store.load_history(&summary.id).await.expect("load history");
        if history.len() < 2 {
            continue;
        }
        let before = replay(&history, |request| trim_history_legacy(request, budget));
        let after = replay(&history, |request| trim_history(request, budget).dropped);
        let (reads, answered, saved) = ledger_savings(&history);

        rows.push((
            summary.id.clone(),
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

    println!("\nbudget: {} KB per request\n", budget / 1024);
    println!(
        "{:<10} {:>6} {:>12} {:>12} {:>8} {:>7} {:>8}",
        "session", "msgs", "before KB", "after KB", "delta", "reads", "cached"
    );
    for (id, messages, before, after, reads, answered) in &rows {
        let delta = if *before == 0 {
            0.0
        } else {
            100.0 - (*after as f64 / *before as f64) * 100.0
        };
        println!(
            "{:<10} {:>6} {:>12} {:>12} {:>7.0}% {:>7} {:>8}",
            &id[..8.min(id.len())],
            messages,
            before / 1024,
            after / 1024,
            delta,
            reads,
            answered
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
        "\nRequest size is not where elision pays, and this number says so: both\n\
         algorithms trim to the same budget, so both send about a budget's worth.\n\
         Elision can even send slightly more, because a stub costs bytes where a\n\
         dropped message costs none. What changes is what those bytes ARE — the\n\
         same request now carries the reasoning trail instead of raw tool output.\n\
         Direct byte savings come from the read ledger below."
    );
    println!(
        "\nwhole-file reads     : {all_reads}, of which unchanged repeats: {all_answered} ({:.0}%)",
        100.0 * all_answered as f64 / all_reads.max(1) as f64
    );
    println!(
        "ledger would save    : {} KB of tool output",
        all_saved / 1024
    );
    println!(
        "\nFloor, not an estimate: these sessions were recorded under the old\n\
         algorithm, so their re-reads are already in the history. A session run\n\
         under the new one diverges, and mostly toward doing less work."
    );
}

/// `~` expansion, so the documented command line works as written.
fn shellexpand(raw: &str) -> String {
    match raw.strip_prefix("~/") {
        Some(rest) => match std::env::var("HOME") {
            Ok(home) => format!("{home}/{rest}"),
            Err(_) => raw.to_string(),
        },
        None => raw.to_string(),
    }
}
