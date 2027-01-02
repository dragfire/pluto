//! The stepped trim against its promises, and against a whole-history
//! recomputation as the reference.

use std::collections::{HashMap, HashSet};

use proptest::prelude::*;

use crate::context::{
    MIN_AUTOMATIC_HISTORY_BYTES, ResolvedHistoryBudget, TrimOutcome, add_checkpoint_recall_index,
    checkpoint_recall_index, message_bytes, trim_history, trim_history_with_protected_prefix,
    trim_identified_history,
};
use crate::providers::{ToolCall, ToolCallArgs, ToolCallId};
use crate::store::{
    HistoryEntry, IdentifiedHistoryEntry, IdentifiedMessage, Message, MessageId, Role,
};

/// The previous algorithm, kept as the yardstick for what has to fit. It shares
/// no helper with the current one.
mod recomputed {
    use std::collections::HashMap;

    use crate::context::{RETAINED_TOOL_RESULT_BUDGET_SHARE, RETAINED_TOOL_RESULTS, message_bytes};
    use crate::store::{Message, Role};

    pub(super) fn retention_cutoff(history: &[Message], results: &[usize], budget: usize) -> usize {
        let ceiling = budget / RETAINED_TOOL_RESULT_BUDGET_SHARE;
        let mut bytes = 0;
        let mut retained = 0;
        for &index in results.iter().rev() {
            let next = message_bytes(&history[index]);
            if retained == RETAINED_TOOL_RESULTS || bytes + next > ceiling {
                break;
            }
            bytes += next;
            retained += 1;
        }
        results.len() - retained
    }

    fn elide(history: &mut [Message], target: usize, budget: usize) -> usize {
        let calls: HashMap<String, String> = history
            .iter()
            .flat_map(|message| message.tool_calls.iter())
            .map(|call| (call.id.as_str().to_string(), call.name.clone()))
            .collect();
        let results: Vec<usize> = (0..history.len())
            .filter(|&index| history[index].role == Role::Tool)
            .collect();
        let cutoff = retention_cutoff(history, &results, budget);
        let mut reclaimed = 0;
        for &index in &results[..cutoff] {
            if reclaimed >= target {
                break;
            }
            let old_bytes = message_bytes(&history[index]);
            let before = history[index].content.len();
            let tool = history[index]
                .tool_call_id
                .as_deref()
                .and_then(|id| calls.get(id))
                .map_or("a tool", String::as_str);
            let stub =
                format!("[{before} bytes of {tool} output cleared to fit the request budget.]");
            if stub.len() >= history[index].content.len() {
                continue;
            }
            history[index].content = stub;
            reclaimed += old_bytes - message_bytes(&history[index]);
        }
        reclaimed
    }

    pub(super) fn trim(history: &mut Vec<Message>, budget: usize, protected: usize) {
        let total: usize = history.iter().map(message_bytes).sum();
        if total <= budget || protected >= history.len() {
            return;
        }
        let chunk = (budget / 2).max(1);
        let target = (total - budget).div_ceil(chunk) * chunk;
        let reclaimed = elide(&mut history[protected..], target, budget);
        if reclaimed >= target {
            return;
        }
        let mut newest = history.len() - 1;
        while newest > protected && history[newest].role == Role::Tool {
            newest -= 1;
        }
        if newest <= protected {
            return;
        }
        let first = history
            .iter()
            .position(|message| message.role == Role::User);
        let last = history
            .iter()
            .rposition(|message| message.role == Role::User);
        let mut start = protected;
        let mut removed = 0;
        let mut pins = Vec::new();
        while start < newest {
            let from = start;
            start += 1;
            while start < newest && history[start].role == Role::Tool {
                start += 1;
            }
            removed += history[from..start]
                .iter()
                .map(message_bytes)
                .sum::<usize>();
            let dropped = |index: &usize| *index >= protected && *index < start;
            let opening = first.filter(dropped);
            let latest = last.filter(dropped).filter(|index| Some(*index) != opening);
            pins = [opening, latest].into_iter().flatten().collect();
            let pinned: usize = pins.iter().map(|&i| message_bytes(&history[i])).sum();
            if reclaimed + removed.saturating_sub(pinned) >= target {
                break;
            }
        }
        let pins: Vec<Message> = pins.iter().map(|&index| history[index].clone()).collect();
        history.splice(protected..start, pins);
    }
}

fn message(role: Role, content: String) -> Message {
    Message {
        role,
        content,
        tool_call_id: None,
        tool_calls: Vec::new(),
        reasoning: None,
        tool_status: None,
    }
}

fn identified(id: i64, message: Message) -> IdentifiedMessage {
    IdentifiedMessage {
        id: Some(MessageId::from(id)),
        message,
    }
}

fn identified_entry(id: i64, entry: HistoryEntry) -> IdentifiedHistoryEntry {
    IdentifiedHistoryEntry {
        id: MessageId::from(id),
        entry,
    }
}

#[test]
fn trimmed_result_note_uses_its_row_reference_and_never_advises_a_repeat() {
    let mut call = message(Role::Assistant, String::new());
    call.tool_calls = vec![ToolCall {
        id: ToolCallId::from("read"),
        name: "read_file".to_string(),
        args: ToolCallArgs::Object(r#"{"absolute_path":"file.txt"}"#.to_string()),
    }];
    let mut output = message(Role::Tool, "x".repeat(4_000));
    output.tool_call_id = Some("read".to_string());
    let mut history = vec![
        identified(10, message(Role::User, "task".to_string())),
        identified(11, call),
        identified(12, output),
        identified(13, message(Role::Assistant, "continue".to_string())),
    ];

    let trim = trim_identified_history(&mut history, 1_024, 0, true);

    assert_eq!(trim.elided, 1);
    let note = &history[2].message.content;
    assert_eq!(
        note,
        "[4000 bytes of read_file output cleared to fit the request budget. Call recall_result with ref \"r12\" to see it again.]"
    );
    assert!(
        !note.contains("repeat") && !note.contains("Re-run"),
        "{note}"
    );
}

#[test]
fn a_recalled_result_note_names_the_requested_reference() {
    let mut call = message(Role::Assistant, String::new());
    call.tool_calls = vec![ToolCall {
        id: ToolCallId::from("recall"),
        name: "recall_result".to_string(),
        args: ToolCallArgs::Object(r#"{"ref":"r777"}"#.to_string()),
    }];
    let mut output = message(Role::Tool, "x".repeat(4_000));
    output.tool_call_id = Some("recall".to_string());
    let mut history = vec![
        identified(20, message(Role::User, "task".to_string())),
        identified(21, call),
        identified(22, output),
        identified(23, message(Role::Assistant, "continue".to_string())),
    ];

    let trim = trim_identified_history(&mut history, 1_024, 0, true);

    assert_eq!(trim.elided, 1);
    let note = &history[2].message.content;
    assert!(note.contains("ref \"r777\""), "{note}");
    assert!(!note.contains("ref \"r22\""), "{note}");
}

#[test]
fn an_orphan_result_note_does_not_offer_an_unusable_reference() {
    let mut output = message(Role::Tool, "x".repeat(4_000));
    output.tool_call_id = Some("orphan".to_string());
    let mut history = vec![
        identified(24, message(Role::User, "task".to_string())),
        identified(25, output),
        identified(26, message(Role::Assistant, "continue".to_string())),
    ];

    let trim = trim_identified_history(&mut history, 1_024, 0, true);

    assert_eq!(trim.elided, 1);
    assert_eq!(
        history[1].message.content,
        "[4000 bytes of a tool output cleared to fit the request budget.]"
    );
}

#[test]
fn an_agent_without_recall_gets_no_reference_or_advice() {
    let mut call = message(Role::Assistant, String::new());
    call.tool_calls = vec![ToolCall {
        id: ToolCallId::from("shell"),
        name: "bash".to_string(),
        args: "{}".into(),
    }];
    let mut output = message(Role::Tool, "x".repeat(4_000));
    output.tool_call_id = Some("shell".to_string());
    let mut history = vec![
        identified(30, message(Role::User, "task".to_string())),
        identified(31, call),
        identified(32, output),
        identified(33, message(Role::Assistant, "continue".to_string())),
    ];

    let trim = trim_identified_history(&mut history, 1_024, 0, false);

    assert_eq!(trim.elided, 1);
    let note = &history[2].message.content;
    assert_eq!(
        note,
        "[4000 bytes of bash output cleared to fit the request budget.]"
    );
    assert!(!note.contains("recall_result") && !note.contains("Re-run"));
}

#[test]
fn checkpoint_recall_index_keeps_newest_eligible_rows_with_a_stable_two_kib_limit() {
    let mut covered = Vec::new();
    for number in 1..=30 {
        let call_id = format!("c{number}");
        let mut call = message(Role::Assistant, String::new());
        call.tool_calls = vec![ToolCall {
            id: ToolCallId::from(call_id.clone()),
            name: "bash".to_string(),
            args: ToolCallArgs::Object(format!(r#"{{"command":"printf 'line {number}'"}}"#)),
        }];
        let mut output = message(Role::Tool, "x".repeat(600));
        output.tool_call_id = Some(call_id);
        covered.push(identified_entry(
            i64::from(number * 2 - 1),
            HistoryEntry::Message(call),
        ));
        covered.push(identified_entry(
            i64::from(number * 2),
            HistoryEntry::Message(output),
        ));
    }
    let mut short_call = message(Role::Assistant, String::new());
    short_call.tool_calls = vec![ToolCall {
        id: ToolCallId::from("short"),
        name: "read_file".to_string(),
        args: "{}".into(),
    }];
    let mut short_result = message(Role::Tool, "x".repeat(511));
    short_result.tool_call_id = Some("short".to_string());
    covered.push(identified_entry(61, HistoryEntry::Message(short_call)));
    covered.push(identified_entry(62, HistoryEntry::Message(short_result)));
    let mut recall_call = message(Role::Assistant, String::new());
    recall_call.tool_calls = vec![ToolCall {
        id: ToolCallId::from("recall"),
        name: "recall_result".to_string(),
        args: ToolCallArgs::Object(r#"{"ref":"r2"}"#.to_string()),
    }];
    let mut recall_result = message(Role::Tool, "x".repeat(600));
    recall_result.tool_call_id = Some("recall".to_string());
    covered.push(identified_entry(63, HistoryEntry::Message(recall_call)));
    covered.push(identified_entry(64, HistoryEntry::Message(recall_result)));

    let index = checkpoint_recall_index(&covered);
    assert!(
        index.len() + "\n\n".len() <= 2 * 1024,
        "{} bytes with separator",
        index.len() + "\n\n".len()
    );
    assert_eq!(index, checkpoint_recall_index(&covered));
    assert!(!index.contains("r62") && !index.contains("r64"), "{index}");
    assert!(
        index.contains("arguments") && index.contains("printf"),
        "{index}"
    );
    let references: Vec<i64> = index
        .lines()
        .filter_map(|line| {
            let reference = line.strip_prefix("- ref \"r")?.split('"').next()?;
            reference.parse().ok()
        })
        .collect();
    assert!(!references.is_empty(), "{index}");
    assert!(references.is_sorted(), "{references:?}");
    assert_eq!(references.last(), Some(&60));
    let left_out = index
        .lines()
        .find_map(|line| {
            line.strip_suffix(
                " eligible result(s) left out because the reference list is limited to 2 KiB.",
            )
            .and_then(|count| count.parse::<usize>().ok())
        })
        .expect("the cap reports omitted results");
    assert_eq!(left_out, 30 - references.len());
}

#[test]
fn checkpoint_recall_index_includes_a_result_at_exactly_512_bytes() {
    let mut call = message(Role::Assistant, String::new());
    call.tool_calls = vec![ToolCall {
        id: ToolCallId::from("exact"),
        name: "bash".to_string(),
        args: ToolCallArgs::Object(r#"{"command":"printf ok"}"#.to_string()),
    }];
    let mut output = message(Role::Tool, "x".repeat(512));
    output.tool_call_id = Some("exact".to_string());
    let covered = [
        identified_entry(1, HistoryEntry::Message(call)),
        identified_entry(2, HistoryEntry::Message(output)),
    ];

    let index = checkpoint_recall_index(&covered);

    assert!(index.contains("ref \"r2\""), "{index}");
}

#[test]
fn checkpoint_reference_list_is_added_only_when_recall_is_available() {
    let mut call = message(Role::Assistant, String::new());
    call.tool_calls = vec![ToolCall {
        id: ToolCallId::from("bash-call"),
        name: "bash".to_string(),
        args: ToolCallArgs::Object(r#"{"command":"echo ok"}"#.to_string()),
    }];
    let mut output = message(Role::Tool, "x".repeat(600));
    output.tool_call_id = Some("bash-call".to_string());
    let covered = [
        identified_entry(2, HistoryEntry::Message(call)),
        identified_entry(3, HistoryEntry::Message(output)),
    ];
    let checkpoint_id = Some(MessageId::from(20));
    let checkpoint = identified(20, message(Role::System, "summary".to_string()));

    let unavailable =
        add_checkpoint_recall_index(vec![checkpoint.clone()], &covered, checkpoint_id, false);
    let available = add_checkpoint_recall_index(vec![checkpoint], &covered, checkpoint_id, true);

    assert_eq!(unavailable[0].message.content, "summary");
    assert!(available[0].message.content.contains("r3"));
    assert!(available[0].message.content.contains("bash"));
}

/// One appended message group.
#[derive(Debug, Clone)]
enum Unit {
    Prompt(usize),
    Note(usize),
    Reply {
        content: usize,
        reasoning: usize,
    },
    Calls {
        reasoning: usize,
        outputs: Vec<usize>,
    },
}

impl Unit {
    /// `sequence` keeps every message and call id distinct.
    fn messages(&self, sequence: usize) -> Vec<Message> {
        let text = |role, size| message(role, format!("{sequence} {}", "x".repeat(size)));
        match self {
            Self::Prompt(size) => vec![text(Role::User, *size)],
            Self::Note(size) => vec![text(Role::System, *size)],
            Self::Reply { content, reasoning } => {
                let mut reply = text(Role::Assistant, *content);
                reply.reasoning = (*reasoning > 0).then(|| "r".repeat(*reasoning));
                vec![reply]
            }
            Self::Calls { reasoning, outputs } => {
                let id = |index| format!("c{sequence}-{index}");
                let mut call = message(Role::Assistant, String::new());
                call.reasoning = (*reasoning > 0).then(|| "r".repeat(*reasoning));
                call.tool_calls = (0..outputs.len())
                    .map(|index| ToolCall {
                        id: ToolCallId::new(id(index)),
                        name: "read_file".to_string(),
                        args: "{}".into(),
                    })
                    .collect();
                let results = outputs.iter().enumerate().map(|(index, &size)| {
                    let mut result = message(Role::Tool, "o".repeat(size));
                    result.tool_call_id = Some(id(index));
                    result
                });
                std::iter::once(call).chain(results).collect()
            }
        }
    }
}

fn unit() -> impl Strategy<Value = Unit> {
    let output = prop_oneof![
        2 => 0..8usize,
        4 => 60..600usize,
        2 => 600..6_000usize,
    ];
    let content = prop_oneof![4 => 0..600usize, 1 => 600..6_000usize];
    prop_oneof![
        2 => (0..400usize).prop_map(Unit::Prompt),
        1 => (0..200usize).prop_map(Unit::Note),
        4 => (content, 0..300usize)
            .prop_map(|(content, reasoning)| Unit::Reply { content, reasoning }),
        7 => (0..300usize, proptest::collection::vec(output, 1..5))
            .prop_map(|(reasoning, outputs)| Unit::Calls { reasoning, outputs }),
    ]
}

fn bytes(messages: &[Message]) -> usize {
    messages.iter().map(message_bytes).sum()
}

/// Names a message of the history wherever the trim moved it.
fn key(message: &Message) -> String {
    match (&message.tool_call_id, message.tool_calls.first()) {
        (Some(id), _) => format!("result {id}"),
        (None, Some(call)) => format!("call {}", call.id.as_str()),
        (None, None) => message.content.clone(),
    }
}

/// How much of each message a request lost: nothing, its content, or all of it.
fn losses(history: &[Message], request: &[Message]) -> Vec<u8> {
    let sent: HashMap<String, &Message> = request.iter().map(|m| (key(m), m)).collect();
    history
        .iter()
        .map(|original| match sent.get(&key(original)) {
            Some(now) if now.content == original.content => 0,
            Some(_) => 1,
            None => 2,
        })
        .collect()
}

fn check_reported(history: &[Message], request: &[Message], outcome: &TrimOutcome) {
    let lost = losses(history, request);
    assert_eq!(outcome.dropped, history.len() - request.len());
    assert_eq!(outcome.elided, lost.iter().filter(|&&l| l == 1).count());
    let mut unseen: Vec<&str> = history
        .iter()
        .zip(&lost)
        .filter(|&(_, &lost)| lost > 0)
        .filter_map(|(message, _)| message.tool_call_id.as_deref())
        .collect();
    let mut invalidated: Vec<&str> = outcome
        .elided_tool_calls
        .iter()
        .map(String::as_str)
        .collect();
    unseen.sort_unstable();
    invalidated.sort_unstable();
    assert_eq!(invalidated, unseen);
}

fn check_shape(
    history: &[Message],
    request: &[Message],
    previous_losses: &[u8],
    budget: usize,
    protected: usize,
) {
    assert_eq!(request[..protected], history[..protected]);
    let is_user = |message: &&Message| message.role == Role::User;
    for prompt in [
        history.iter().find(is_user),
        history.iter().rev().find(is_user),
    ]
    .into_iter()
    .flatten()
    {
        assert!(request.contains(prompt), "a pinned prompt is missing");
    }

    let mut open: HashSet<&str> = HashSet::new();
    for message in request {
        match &message.tool_call_id {
            Some(id) => assert!(open.remove(id.as_str()), "result {id} without its call"),
            None => {
                assert!(open.is_empty(), "calls without results: {open:?}");
                open.extend(message.tool_calls.iter().map(|call| call.id.as_str()));
            }
        }
    }
    assert!(open.is_empty(), "calls without results: {open:?}");

    let lost = losses(history, request);
    let results: Vec<usize> = (protected..history.len())
        .filter(|&index| history[index].role == Role::Tool)
        .collect();
    let cutoff = recomputed::retention_cutoff(history, &results, budget);
    for &index in &results[cutoff..] {
        assert_ne!(lost[index], 1, "a retained result was elided");
    }
    for (original, now) in history.iter().zip(&lost) {
        if *now == 1 {
            let stub = request.iter().find(|m| key(m) == key(original)).unwrap();
            assert!(stub.content.len() < original.content.len());
        }
    }
    // Messages went that were there before, so elision must have been spent.
    let dropped_more = (0..previous_losses.len()).any(|index| {
        history[index].role != Role::User && previous_losses[index] < 2 && lost[index] == 2
    });
    if dropped_more {
        for &index in &results[..cutoff] {
            assert!(
                lost[index] > 0 || history[index].content.len() < 200,
                "message {index} was dropped past while a result stayed whole"
            );
        }
    }
}

/// Prompts sent from before the retained window are the opening or newest one.
fn check_pins(history: &[Message], request: &[Message], protected: usize) {
    let window = history
        .iter()
        .rev()
        .zip(request[protected..].iter().rev())
        .take_while(|(original, sent)| key(original) == key(sent))
        .count();
    let prompts = || history.iter().filter(|m| m.role == Role::User);
    for pin in &request[protected..request.len() - window] {
        assert!(
            Some(pin) == prompts().next() || Some(pin) == prompts().next_back(),
            "a superseded prompt stayed pinned across a step"
        );
    }
}

/// Append `units` one at a time and check every request against the last.
fn check_growth(units: &[Unit], budget: usize, protected_units: usize) {
    let groups: Vec<Vec<Message>> = units
        .iter()
        .enumerate()
        .map(|(sequence, unit)| unit.messages(sequence))
        .collect();
    let protected_units = protected_units.min(groups.len());
    let mut history: Vec<Message> = groups[..protected_units].concat();
    let protected = history.len();
    let chunk = (budget / 2).max(1);
    let step = |history: &[Message]| bytes(history).saturating_sub(budget).div_ceil(chunk);
    let mut largest_group = 0;
    let mut largest_prompt = 0;
    let mut previous: Option<(Vec<Message>, Vec<u8>, usize)> = None;

    for group in &groups[protected_units..] {
        history.extend_from_slice(group);
        largest_group = largest_group.max(bytes(group));
        for message in history.iter().filter(|m| m.role == Role::User) {
            largest_prompt = largest_prompt.max(message_bytes(message));
        }

        let mut request = history.clone();
        let outcome = trim_history_with_protected_prefix(&mut request, budget, protected);

        let mut before = history.clone();
        recomputed::trim(&mut before, budget, protected);
        if bytes(&before) <= budget {
            assert!(bytes(&request) <= budget, "no longer fits: {budget}");
        } else {
            assert!(bytes(&request) <= bytes(&before), "a larger remainder");
        }
        check_reported(&history, &request, &outcome);

        let lost = losses(&history, &request);
        let mut previous_losses = &[][..];
        if let Some((sent, earlier, earlier_step)) = &previous {
            previous_losses = earlier;
            for (index, (was, now)) in earlier.iter().zip(&lost).enumerate() {
                assert!(now >= was, "message {index} came back");
            }
            if *earlier_step == step(&history) {
                let extended = [sent.as_slice(), group].concat();
                let fits = bytes(&extended) <= budget;
                if fits {
                    assert_eq!(request, extended, "rewritten between steps");
                }
                // An early rewrite needs too little left to reclaim a step.
                let irreducible = bytes(&history[..protected]) + 2 * largest_prompt + largest_group;
                if irreducible + chunk <= budget {
                    assert!(fits, "rewritten early with room to spare");
                }
            }
        }
        check_shape(&history, &request, previous_losses, budget, protected);
        if previous
            .as_ref()
            .is_some_and(|(_, _, earlier)| *earlier < step(&history))
        {
            check_pins(&history, &request, protected);
        }
        previous = Some((request, lost, step(&history)));
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(128),
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_growing_history_is_trimmed_forward_in_steps(
        units in proptest::collection::vec(unit(), 1..60),
        budget in 300..24_000usize,
        protected_units in prop_oneof![3 => Just(0usize), 1 => 1..6usize],
    ) {
        check_growth(&units, budget, protected_units);
    }
}

/// The random sweep rarely drops a prompt and then meets a step by eliding
/// alone, so that path is built here.
#[test]
fn a_step_releases_a_superseded_prompt_even_when_eliding_is_enough() {
    let reply = |content| Unit::Reply {
        content,
        reasoning: 0,
    };
    let read = || Unit::Calls {
        reasoning: 0,
        outputs: vec![3_000],
    };
    let units = [
        Unit::Prompt(10),
        Unit::Prompt(20),
        reply(14_000),
        reply(3_000),
        Unit::Prompt(30),
        read(),
        read(),
        read(),
    ];
    let messages: Vec<Vec<Message>> = units
        .iter()
        .enumerate()
        .map(|(sequence, unit)| unit.messages(sequence))
        .collect();
    let superseded = &messages[1][0];
    let request = |count: usize| {
        let mut history = messages[..count].concat();
        let outcome = trim_history(&mut history, 16 * 1024);
        (history, outcome)
    };

    assert!(request(5).0.contains(superseded), "it was never pinned");

    let (after, outcome) = request(units.len());
    assert!(outcome.elided > 0, "the step did not elide");
    assert!(after.contains(&messages[3][0]), "the step also advanced");
    assert!(!after.contains(superseded));
}

#[test]
fn a_step_stops_once_exactly_its_target_is_reclaimed() {
    const BUDGET: usize = 4_000;
    const CHUNK: usize = BUDGET / 2;
    let exchanges = |output| {
        [0, 1]
            .map(|sequence| {
                Unit::Calls {
                    reasoning: 0,
                    outputs: vec![output],
                }
                .messages(sequence)
            })
            .concat()
    };
    // The stub's length holds for any output with as many digits.
    let mut probe = exchanges(CHUNK + 100);
    trim_history(&mut probe, BUDGET);
    let stub = probe[1].content.len();

    let mut history = exchanges(CHUNK + stub);
    let outcome = trim_history(&mut history, BUDGET);
    assert_eq!(
        (outcome.elided, outcome.dropped),
        (1, 0),
        "elision overshot"
    );

    // `message_bytes` adds 32 to the content of a bare reply.
    let mut history: Vec<Message> = (0..3)
        .map(|n| message(Role::Assistant, n.to_string().repeat(CHUNK - 32)))
        .collect();
    let outcome = trim_history(&mut history, 2 * CHUNK);
    assert_eq!(outcome.dropped, 1, "dropping overshot");
}

/// Share of request bytes that repeat the previous request's leading messages:
/// over the whole session, and past five times the budget.
fn reuse(history: &[Vec<Message>], budget: usize, trim: impl Fn(&mut Vec<Message>)) -> (f64, f64) {
    let mut sent: Vec<Message> = Vec::new();
    let mut previous: Option<Vec<Message>> = None;
    let mut whole = (0, 0);
    let mut late = (0, 0);
    for group in history {
        sent.extend_from_slice(group);
        let mut request = sent.clone();
        trim(&mut request);
        if let Some(previous) = &previous {
            // `Message` equality, not `first_divergence`: serializing every
            // message of every request dominates a session this long.
            let shared = previous
                .iter()
                .zip(&request)
                .take_while(|(was, now)| was == now)
                .count();
            let counts = (bytes(&request[..shared]), bytes(&request));
            whole = (whole.0 + counts.0, whole.1 + counts.1);
            if bytes(&sent) > 5 * budget {
                late = (late.0 + counts.0, late.1 + counts.1);
            }
        }
        previous = Some(request);
    }
    let share = |(shared, total): (usize, usize)| shared as f64 / total as f64;
    (share(whole), share(late))
}

#[test]
fn long_sessions_reuse_most_of_each_request() {
    let tool_heavy = [
        Unit::Calls {
            reasoning: 200,
            outputs: vec![6_000],
        },
        Unit::Reply {
            content: 700,
            reasoning: 0,
        },
    ];
    let reply_heavy = [
        Unit::Reply {
            content: 7_000,
            reasoning: 500,
        },
        Unit::Calls {
            reasoning: 0,
            outputs: vec![700],
        },
    ];
    for budget in [256 * 1024, 640 * 1024] {
        for (name, pattern) in [("tool-heavy", &tool_heavy), ("reply-heavy", &reply_heavy)] {
            let mut session = Vec::new();
            let mut size = 0;
            for turn in 0.. {
                let unit = if turn % 25 == 0 {
                    Unit::Prompt(200)
                } else {
                    pattern[turn % 2].clone()
                };
                let group = unit.messages(turn);
                size += bytes(&group);
                session.push(group);
                if size >= 8 * budget {
                    break;
                }
            }
            let before = reuse(&session, budget, |h| recomputed::trim(h, budget, 0));
            let after = reuse(&session, budget, |h| {
                trim_history(h, budget);
            });
            eprintln!(
                "{name} at {} KiB: reused {:.1}% -> {:.1}%, past 5x {:.1}% -> {:.1}%",
                budget / 1024,
                before.0 * 100.0,
                after.0 * 100.0,
                before.1 * 100.0,
                after.1 * 100.0,
            );
            assert!(
                after.0 > 0.85 && after.1 > 0.85,
                "{name} at {budget}: {after:?}"
            );
        }
    }
}

fn sizing(window: u32, plan_bytes: usize) -> Option<(usize, usize)> {
    ResolvedHistoryBudget::automatic_sizing(window, None, 3_000, 20_000, plan_bytes)
        .map(|sizing| (sizing.history_budget_bytes, sizing.trim_budget_bytes))
}

#[test]
fn a_plan_edit_does_not_rewrite_a_trimmed_history() {
    let history: Vec<Message> = std::iter::once(Unit::Prompt(4))
        .chain((0..400).map(|_| Unit::Calls {
            reasoning: 0,
            outputs: vec![2_000],
        }))
        .enumerate()
        .flat_map(|(sequence, unit)| unit.messages(sequence))
        .collect();
    let request = |plan_bytes| {
        let (_, budget) = sizing(100_000, plan_bytes).unwrap();
        let mut request = history.clone();
        trim_history(&mut request, budget);
        request
    };

    let without = request(0);
    assert_ne!(without, history, "the session must be trimmed");
    for plan_bytes in (100..=4_096).step_by(100) {
        assert_eq!(request(plan_bytes), without, "plan of {plan_bytes} bytes");
    }
}

#[test]
fn the_plan_reserve_never_exceeds_the_room_beside_the_plan() {
    let mut exact_near_the_floor = false;
    for window in (8_000..200_000).step_by(97) {
        for plan_bytes in [0, 1, 500, 4_096, 4_097, 20_000] {
            let Some((room, trim)) = sizing(window, plan_bytes) else {
                continue;
            };
            assert!(trim <= room, "{window}: {trim} > {room}");
            assert!(trim >= MIN_AUTOMATIC_HISTORY_BYTES);
            // At most a sixteenth of the room, or one 4 KiB step past the plan.
            assert!(room - trim <= (room + plan_bytes) / 16 + 8, "{window}");
            assert!(room - trim <= 4_096 + 8, "{window}");
            exact_near_the_floor |= trim == room;
        }
    }
    assert!(exact_near_the_floor);
}

#[test]
#[ignore = "timing"]
fn cost() {
    for budget in [256 * 1024, 640 * 1024, 2_900 * 1024, 16 * 1024 * 1024] {
        let history: Vec<Message> = (0..)
            .flat_map(|turn| {
                match turn % 25 {
                    0 => Unit::Prompt(200),
                    n if n % 2 == 0 => Unit::Reply {
                        content: 700,
                        reasoning: 200,
                    },
                    _ => Unit::Calls {
                        reasoning: 100,
                        outputs: vec![3_000],
                    },
                }
                .messages(turn)
            })
            .take(5_000)
            .collect();
        for (name, trim) in [("recomputed", true), ("stepped", false)] {
            let mut spent = std::time::Duration::ZERO;
            for _ in 0..200 {
                let mut request = history.clone();
                let started = std::time::Instant::now();
                if trim {
                    recomputed::trim(&mut request, budget, 0);
                } else {
                    trim_history(&mut request, budget);
                }
                spent += started.elapsed();
                std::hint::black_box(&request);
            }
            eprintln!(
                "{name}: {} messages, {} bytes, budget {budget}: {:?}",
                history.len(),
                bytes(&history),
                spent / 200
            );
        }
    }
}
