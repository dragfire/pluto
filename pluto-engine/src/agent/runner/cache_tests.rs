//! What the provider prompt cache relies on, driven through the runner loop.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::agent::AgentEvent;
use crate::config::{CompactionMode, InstructionsConfig};
use crate::context::ContextAssembler;
use crate::history::History;
use crate::instructions::runner_tests::{Harness, Step, Workspace};
use crate::store::{Message, Role, assert_extends, first_divergence, msg_bytes};

/// The request without its trailing plan message, and that message.
fn split_plan(request: &[Message]) -> (&[Message], Option<&str>) {
    match request.split_last() {
        Some((last, rest)) if !rest.is_empty() && last.role == Role::System => {
            (rest, Some(&last.content))
        }
        _ => (request, None),
    }
}

fn assert_append_only(requests: &[Vec<Message>]) {
    for (index, pair) in requests.windows(2).enumerate() {
        let (previous, _) = split_plan(&pair[0]);
        let (next, _) = split_plan(&pair[1]);
        assert_extends(previous, next, &format!("request {}", index + 1));
        assert!(next.len() > previous.len(), "request {}", index + 1);
    }
}

fn assert_keys_sorted(value: &Value) {
    match value {
        Value::Object(map) => {
            let keys: Vec<&String> = map.keys().collect();
            assert!(keys.is_sorted(), "unsorted schema keys: {keys:?}");
            map.values().for_each(assert_keys_sorted);
        }
        Value::Array(items) => items.iter().for_each(assert_keys_sorted),
        _ => {}
    }
}

fn stubs(request: &[Message]) -> usize {
    request
        .iter()
        .filter(|message| message.content.contains("elided to fit the request budget"))
        .count()
}

#[tokio::test]
async fn untrimmed_turns_append_under_a_fixed_system_message_and_tools_field() {
    let ws = Workspace::new();
    ws.write("AGENTS.md", "ROOT_BEFORE")
        .write("a/AGENTS.md", "NESTED_BEFORE")
        .write("a/one.txt", "one")
        .write("a/two.txt", "two")
        .write("b/AGENTS.md", "LATER_BEFORE")
        .write("b/one.txt", "three");
    let mut harness = Harness::plain(&ws).await;

    harness.call(vec![ws.read("a/one.txt")]).await;
    ws.write("AGENTS.md", "ROOT_AFTER")
        .write("a/AGENTS.md", "NESTED_AFTER");
    harness
        .turn(vec![
            Step::Calls(vec![ws.read("a/two.txt")]),
            Step::Calls(vec![ws.read("b/one.txt"), ws.read("a/one.txt")]),
            Step::Text,
        ])
        .await;
    ws.write("b/AGENTS.md", "LATER_AFTER");
    harness.call(vec![ws.read("b/one.txt")]).await;

    let requests = harness.requests();
    assert_eq!(requests.len(), 7);
    assert_append_only(&requests);

    let last = requests.last().unwrap();
    assert!(last[0].content.contains("ROOT_BEFORE"));
    let sent = String::from_utf8(msg_bytes(last)).unwrap();
    assert!(sent.contains("NESTED_BEFORE") && sent.contains("LATER_BEFORE"));
    assert!(!sent.contains("_AFTER"), "{sent}");

    let tools = harness.tool_payloads();
    assert_eq!(tools.len(), requests.len());
    for (index, payload) in tools.iter().enumerate() {
        assert_eq!(
            String::from_utf8_lossy(payload),
            String::from_utf8_lossy(&tools[0]),
            "tools field of request {index}"
        );
    }
    let schemas: Vec<Value> = serde_json::from_slice(&tools[0]).unwrap();
    assert!(!schemas.is_empty());
    schemas.iter().for_each(assert_keys_sorted);
    let names: Vec<&str> = schemas
        .iter()
        .map(|schema| schema["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.is_sorted(), "{names:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_plan_change_moves_only_the_tail_system_message() {
    let ws = Workspace::new();
    ws.write("file.txt", "x");
    let mut harness = Harness::plain(&ws).await;
    let plan = |items: &[&str]| {
        let items: Vec<Value> = items
            .iter()
            .map(|content| json!({ "content": content, "status": "pending" }))
            .collect();
        Step::Calls(vec![("update_plan", json!({ "items": items }))])
    };

    harness
        .turn(vec![
            Step::Calls(vec![ws.read("file.txt")]),
            plan(&["first step"]),
            plan(&["second step"]),
            Step::Calls(vec![ws.read("file.txt")]),
            plan(&[]),
            Step::Text,
        ])
        .await;

    let requests = harness.requests();
    let expected = [
        None,
        None,
        Some("first step"),
        Some("second step"),
        Some("second step"),
        None,
    ];
    assert_eq!(requests.len(), expected.len());
    for (index, (request, expected)) in requests.iter().zip(expected).enumerate() {
        let (history, plan) = split_plan(request);
        match expected {
            Some(item) => assert!(
                plan.is_some_and(|plan| plan.contains(item)),
                "request {index}: {plan:?}"
            ),
            None => assert_eq!(plan, None, "request {index}"),
        }
        // System message, prompt, then one call and one result per earlier step.
        assert_eq!(history.len(), 2 + 2 * index, "request {index}");
        assert_eq!(
            request.iter().filter(|m| m.role == Role::System).count(),
            1 + usize::from(expected.is_some()),
            "request {index}"
        );
    }
    assert_append_only(&requests);
    harness.shutdown().await;
}

#[tokio::test]
async fn compaction_keeps_the_system_message_and_requests_append_again_after_it() {
    let ws = Workspace::new();
    for i in 0..10 {
        ws.write(&format!("big{i}.txt"), "filler line\n".repeat(500));
    }
    ws.write("small.txt", "x");
    let mut harness = Harness::new(
        ws.context(),
        ws.snapshot(&InstructionsConfig::default()),
        Some(48 * 1024),
        CompactionMode::Summarize,
    )
    .await;
    let compactions = |harness: &Harness| {
        harness
            .seen_events
            .iter()
            .filter(|event| matches!(event, AgentEvent::ContextCompacted { .. }))
            .count()
    };

    for i in 0..10 {
        harness.call(vec![ws.read(&format!("big{i}.txt"))]).await;
        if compactions(&harness) > 0 {
            break;
        }
    }
    harness.call(vec![ws.read("small.txt")]).await;
    harness.call(vec![ws.read("small.txt")]).await;

    assert_eq!(compactions(&harness), 1);
    let requests = harness.requests();
    let checkpointed = requests
        .iter()
        .position(|request| {
            request
                .iter()
                .any(|m| m.content.starts_with("## Task and constraints"))
        })
        .expect("the fixture must compact");
    assert!(
        requests.len() - checkpointed > 4,
        "requests must follow the checkpoint"
    );
    for request in &requests {
        assert_eq!(request[0], requests[0][0]);
        assert_eq!(stubs(request), 0, "the fixture must compact, not trim");
    }
    assert_append_only(&requests[..checkpointed]);
    assert!(
        first_divergence(&requests[checkpointed - 1], &requests[checkpointed])
            .is_some_and(|index| index > 0)
    );
    assert_append_only(&requests[checkpointed..]);
    harness.shutdown().await;
}

/// The same script run unbounded and under a budget, so each budgeted request
/// can be attributed to the trim that produced it.
struct Trimmed {
    requests: Vec<Vec<Message>>,
    /// Messages the trim elided or dropped, per request.
    touched: Vec<usize>,
}

async fn trimmed_session(turns: usize) -> Trimmed {
    const BUDGET: usize = 32 * 1024;
    let ws = Workspace::new();
    for i in 0..turns * 10 {
        ws.write(&format!("f{i:03}.txt"), "filler line\n".repeat(150));
    }
    let snapshot = ws.snapshot(&InstructionsConfig::default());
    let mut runs = Vec::new();
    for (budget, mode) in [
        (None, CompactionMode::Off),
        (Some(BUDGET), CompactionMode::Trim),
    ] {
        let mut harness = Harness::new(ws.context(), Arc::clone(&snapshot), budget, mode).await;
        for turn in 0..turns {
            let steps = (0..10)
                .map(|i| Step::Calls(vec![ws.read(&format!("f{:03}.txt", turn * 10 + i))]))
                .chain([Step::Text])
                .collect();
            harness.turn(steps).await;
        }
        runs.push(harness.requests());
        harness.shutdown().await;
    }
    let requests = runs.pop().unwrap();
    let untrimmed = runs.pop().unwrap();
    assert_append_only(&untrimmed);
    assert_eq!(requests.len(), untrimmed.len());

    let touched = requests
        .iter()
        .zip(untrimmed)
        .enumerate()
        .map(|(index, (request, mut whole))| {
            let system = whole.remove(0);
            let prepared = ContextAssembler {
                system_message: &system.content,
                budget: Some(BUDGET),
                plan: None,
            }
            .assemble(whole);
            assert_extends(
                &prepared.messages,
                request,
                &format!("request {index} against its own trim"),
            );
            assert_eq!(prepared.messages.len(), request.len());
            prepared.touched()
        })
        .collect();
    Trimmed { requests, touched }
}

/// Where each request stops repeating the one before it.
fn rewrites(requests: &[Vec<Message>]) -> Vec<(usize, usize)> {
    requests
        .windows(2)
        .enumerate()
        .filter_map(|(index, pair)| first_divergence(&pair[0], &pair[1]).map(|at| (index + 1, at)))
        .collect()
}

#[tokio::test]
async fn while_elision_suffices_a_trim_rewrites_in_steps_and_the_prefix_holds_between() {
    let Trimmed { requests, touched } = trimmed_session(3).await;

    let rewrites = rewrites(&requests);

    assert!(rewrites.len() >= 2, "{rewrites:?}");
    for &(index, at) in &rewrites {
        assert!(at > 1, "request {index} rewrote message {at}");
        assert!(touched[index] > 0, "request {index} was not trimmed");
        assert!(stubs(&requests[index]) > stubs(&requests[index - 1]));
    }
    for pair in rewrites.windows(2) {
        assert!(pair[1].0 - pair[0].0 >= 7, "{rewrites:?}");
    }
    assert!(touched.last() > Some(&0));
}

/// Existing behavior, and a cost: once eliding every eligible result no longer
/// reaches the trim target, each newly elidable result shrinks the amount that
/// has to be dropped, so the window start moves back and dropped messages
/// return. A fix to the trim is expected to fail this test.
#[tokio::test]
async fn once_elision_is_exhausted_most_requests_rewrite_from_the_second_message() {
    let Trimmed { requests, touched } = trimmed_session(12).await;
    let late = requests.len() - 40;

    let rewritten: Vec<_> = rewrites(&requests[late..]);

    // Request sizes follow the temporary path, so leave a margin for the steps
    // where eliding alone still reaches the target.
    let from_second = rewritten.iter().filter(|&&(_, at)| at == 2).count();
    assert!(from_second >= 30, "{rewritten:?}");
    assert!(rewritten.iter().all(|&(_, at)| at >= 2), "{rewritten:?}");
    assert!(touched[late..].iter().all(|&count| count > 0));
    // More than the one call and result a step adds.
    assert!(
        requests[late..]
            .windows(2)
            .any(|pair| pair[1].len() > pair[0].len() + 4),
        "no dropped messages returned"
    );
    for request in &requests {
        assert_eq!(request[0], requests[0][0]);
    }
}

#[tokio::test]
async fn a_reloaded_session_repeats_its_history_byte_for_byte() {
    let ws = Workspace::new();
    ws.write("a/AGENTS.md", "A_RULES")
        .write("a/b/AGENTS.md", "B_RULES")
        .write("a/b/file.txt", "x")
        .write("c/AGENTS.md", "C_RULES")
        .write("c/file.txt", "y");
    let store = tempfile::tempdir().unwrap();
    let database = store.path().join("history.db");
    let open = async || {
        Harness::with_history(
            Arc::new(History::connect(&database).await.unwrap()),
            ws.context(),
            ws.snapshot(&InstructionsConfig::default()),
            None,
            CompactionMode::Trim,
        )
        .await
    };

    let mut first = open().await;
    first
        .call(vec![ws.read("a/b/file.txt"), ws.read("c/file.txt")])
        .await;
    first.call(vec![ws.read("a/b/file.txt")]).await;
    let before = first.requests().pop().unwrap();
    first.shutdown().await;

    let mut second = open().await;
    second.call(vec![ws.read("c/file.txt")]).await;
    let after = second.requests().remove(0);
    second.shutdown().await;

    let sent = String::from_utf8(msg_bytes(&before)).unwrap();
    assert!(sent.contains("A_RULES") && sent.contains("C_RULES"));
    assert_extends(&before, &after, "first request after reload");
    // The reply to that request, and the new prompt.
    assert_eq!(after.len(), before.len() + 2);
}
