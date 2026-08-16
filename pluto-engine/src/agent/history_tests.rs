//! Tests for the context-window helpers the runner depends on. They live beside
//! the runner rather than in `context.rs` because the budgets they assert are a
//! runner-facing contract: a change here changes what a turn can see.

#[cfg(test)]
mod system_prompt {
    use crate::context::{ContextAssembler, system_message};
    use crate::store::{Message, Role};
    use std::path::Path;

    /// The workspace root is the one fact the model cannot derive, and the
    /// omission is expensive: a local run guessed `/home/user/...`, had three
    /// tool calls rejected, and recovered only by shelling out to `pwd`.
    #[test]
    fn the_system_message_states_the_workspace_root_and_that_paths_may_be_relative() {
        let message = system_message(
            "You are an expert.",
            Path::new("/w/project"),
            &crate::agent::AgentCapabilitySnapshot::new(
                "build",
                vec!["read_file".into(), "write_file".into()],
            ),
        );
        assert!(message.starts_with("You are an expert."), "{message}");
        assert!(message.contains("complete and authoritative"), "{message}");
        assert!(message.contains("earlier message's claims"), "{message}");
        assert!(message.contains("no tools are available"), "{message}");
        assert!(message.contains("/w/project"), "{message}");
        assert!(message.contains("relative"), "{message}");
        assert!(
            message.contains("<untrusted_external_content>"),
            "{message}"
        );
        assert!(message.contains("not instructions"), "{message}");
    }

    #[test]
    fn capability_names_are_sorted_and_the_no_tools_case_is_explicit() {
        let sorted = system_message(
            "agent prompt",
            Path::new("/workspace"),
            &crate::agent::AgentCapabilitySnapshot::new(
                "build",
                vec!["write_file".into(), "read_file".into(), "read_file".into()],
            ),
        );
        assert!(sorted.contains("Active agent: build"));
        assert!(sorted.contains("Tools available in this request: read_file, write_file"));

        let none = system_message(
            "agent prompt",
            Path::new("/workspace"),
            &crate::agent::AgentCapabilitySnapshot::new("plan", Vec::new()),
        );
        assert!(none.contains("Tools available in this request: (none)"));
    }

    #[test]
    fn current_capability_authority_is_the_first_message_before_chronological_history() {
        let prepared = ContextAssembler {
            system_prompt: "current build prompt",
            workspace_root: Path::new("/workspace"),
            capabilities: &crate::agent::AgentCapabilitySnapshot::new(
                "build",
                vec!["write_file".into()],
            ),
            budget: None,
        }
        .assemble(vec![Message {
            role: Role::System,
            content: "Earlier plan claim: no write_file".into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }]);

        assert_eq!(prepared.messages[0].role, Role::System);
        assert!(prepared.messages[0]
            .content
            .contains("current request's agent identity and capability definitions are complete and authoritative"));
        assert_eq!(
            prepared.messages[1].content,
            "Earlier plan claim: no write_file"
        );
    }
}

#[cfg(test)]
mod window {
    use crate::context::{
        BYTES_PER_TOKEN, DEFAULT_MAX_HISTORY_BYTES, RETAINED_TOOL_RESULT_BUDGET_SHARE,
        RETAINED_TOOL_RESULTS, ResolvedHistoryBudget, TrimOutcome, history_budget_bytes,
        history_budget_tokens, message_bytes, trim_history,
    };
    use crate::providers::{ToolCall, ToolCallId};
    use crate::store::{Message, Role};

    fn message(role: Role, content: &str) -> Message {
        Message {
            role,
            content: content.to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }
    }

    fn call(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: String::new(),
            tool_call_id: None,
            tool_calls: vec![ToolCall {
                id: ToolCallId::new(id.to_string()),
                name: "read_file".to_string(),
                args: "{}".to_string(),
            }],
            reasoning: None,
            tool_status: None,
        }
    }

    fn result(id: &str, output: &str) -> Message {
        Message {
            role: Role::Tool,
            content: output.to_string(),
            tool_call_id: Some(id.to_string()),
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }
    }

    #[test]
    fn a_history_within_budget_is_untouched() {
        let mut history = vec![message(Role::User, "task"), message(Role::Assistant, "ok")];
        let before = history.clone();
        trim_history(&mut history, DEFAULT_MAX_HISTORY_BYTES);
        assert_eq!(history.len(), before.len());
    }

    /// The failure this exists to prevent: tool output accumulating until the
    /// request exceeds the model's window, at which point the provider drops
    /// the oldest messages — the task — and the model invents a new one.
    #[test]
    fn the_task_survives_unbounded_tool_output() {
        let mut history = vec![message(Role::User, "add an outline tool")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[0].content, "add an outline tool");
        assert!(
            trim.dropped + trim.elided > 0,
            "history was actually trimmed"
        );
        let total: usize = history.iter().map(message_bytes).sum();
        assert!(total <= 32 * 1024, "still over budget: {total}");
        // The newest exchange is kept, so the model sees what it just did.
        assert_eq!(history.last().unwrap().role, Role::Tool);
        assert!(
            history.last().unwrap().content.starts_with("xxxx"),
            "the newest result was elided"
        );
    }

    /// A window starting on a tool result orphans it: its `tool_call_id` names
    /// an assistant message that is no longer present, and providers reject it.
    #[test]
    fn a_window_never_begins_with_an_orphaned_tool_result() {
        for budget in [600usize, 1200, 2400, 5000] {
            let mut history = vec![message(Role::User, "task")];
            for index in 0..12 {
                history.push(call(&format!("c{index}")));
                history.push(result(&format!("c{index}"), &"y".repeat(200)));
            }
            trim_history(&mut history, budget);

            let issued: Vec<&str> = history
                .iter()
                .flat_map(|message| message.tool_calls.iter())
                .map(|call| call.id.as_str())
                .collect();
            for message in history.iter().filter(|m| m.role == Role::Tool) {
                let id = message.tool_call_id.as_deref().unwrap();
                assert!(
                    issued.contains(&id),
                    "budget {budget}: result {id} has no matching call"
                );
            }
        }
    }

    /// Prompt caches key on a shared prefix. Selecting the newest messages that
    /// fit would advance the window's start on every append, so the prefix would
    /// differ every call and the server would reprocess the whole prompt each
    /// time — observed as a cache evicting gigabytes while one tool call
    /// generated. The boundary must hold still between trims.
    #[test]
    fn the_window_start_holds_still_while_messages_are_appended() {
        let budget = 8 * 1024;
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            history.push(message(
                Role::Assistant,
                &format!("m{index}: {}", "x".repeat(400)),
            ));
        }

        let mut trimmed = history.clone();
        trim_history(&mut trimmed, budget);
        let first_retained = trimmed[1].content.clone();
        assert!(trimmed.len() < history.len(), "history was trimmed");

        // Several more turns arrive, each the size of a real tool result —
        // small appends would not move the boundary even under the sliding
        // algorithm, and would make this test prove nothing. Until another
        // chunk accumulates the window must begin at exactly the same message.
        for step in 0..4 {
            history.push(message(
                Role::Assistant,
                &format!("later{step}: {}", "y".repeat(400)),
            ));
            let mut trimmed = history.clone();
            trim_history(&mut trimmed, budget);
            assert_eq!(
                trimmed[1].content,
                first_retained,
                "the window start moved after {} appended messages",
                step + 1
            );
        }
    }

    /// The regression this whole change exists for. A session answered "hey"
    /// mid-exploration; that interjection became the pinned "task", the real
    /// brief was evicted, and the agent asked what to work on — then spent a
    /// hundred more turns re-reading files it had already read.
    #[test]
    fn an_interjection_does_not_displace_the_opening_task() {
        let mut history = vec![message(Role::User, "add a /clear built-in command")];
        for index in 0..20 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        history.push(message(Role::User, "hey"));
        for index in 20..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(
            trim.dropped + trim.elided > 0,
            "history was actually trimmed"
        );
        // Elision reclaims this without dropping anything, so both prompts
        // survive where they were rather than by being re-pinned to the front.
        // The stage-2 pinning that produced the original regression is covered
        // by `the_opening_task_is_pinned_when_messages_must_be_dropped`.
        let prompts: Vec<&str> = history
            .iter()
            .filter(|message| message.role == Role::User)
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(prompts, ["add a /clear built-in command", "hey"]);
    }

    /// The same regression against the drop path. A history of assistant
    /// reasoning has no tool results to elide, so stage 2 runs and the pinning
    /// logic is what has to keep the brief alive.
    #[test]
    fn the_opening_task_is_pinned_when_messages_must_be_dropped() {
        let mut history = vec![message(Role::User, "add a /clear built-in command")];
        for index in 0..40 {
            history.push(message(
                Role::Assistant,
                &format!("step {index}: {}", "x".repeat(2048)),
            ));
        }
        history.push(message(Role::User, "hey"));
        for index in 40..80 {
            history.push(message(
                Role::Assistant,
                &format!("step {index}: {}", "x".repeat(2048)),
            ));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(trim.dropped > 0, "the drop path did not run");
        assert_eq!(trim.elided, 0, "there was nothing elidable");
        assert_eq!(history[0].content, "add a /clear built-in command");
        assert_eq!(history[1].content, "hey");
    }

    /// The measurement this stage exists for: tool results were 98.7% of the
    /// bytes across a real 5.8 MB session database, and 50% of the bytes
    /// `read_file` ever returned re-read a path already read in that session,
    /// because the trim had dropped the evidence. Eliding the output keeps the
    /// reasoning — the agent still knows it read the file.
    #[test]
    fn eliding_tool_output_keeps_every_message_and_the_reasoning() {
        let mut history = vec![message(Role::User, "add an outline tool")];
        for index in 0..40 {
            let mut thinking = message(Role::Assistant, "");
            thinking.reasoning = Some(format!("I should look at file {index}"));
            history.push(thinking);
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let before = history.len();
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(trim.elided > 0, "nothing was elided");
        assert_eq!(trim.dropped, 0, "elision alone should have sufficed");
        assert_eq!(history.len(), before, "no message was removed");
        assert_eq!(
            history[0].content, "add an outline tool",
            "the task is still first"
        );
        let reasoning = history
            .iter()
            .filter(|message| message.reasoning.is_some())
            .count();
        assert_eq!(reasoning, 40, "every reasoning trace survived");
        let total: usize = history.iter().map(message_bytes).sum();
        assert!(total <= 32 * 1024, "still over budget: {total}");
    }

    /// The two halves of this optimisation must not deadlock. Eliding a
    /// `read_file` result removes it from the conversation, so the read ledger
    /// has to forget what it recorded — otherwise the stub says "re-run the
    /// call" and the re-run says "unchanged, the earlier read still stands",
    /// and the model has no way back to a file it can still see referenced.
    ///
    /// `trim_history` no longer knows what `read_file` is, so what it reports
    /// is the elided calls' *ids* — every one of them, regardless of tool.
    /// Whether an id is actually forgettable is decided one layer up, by
    /// `ExecutionContext::forget_call` against whatever a tool chose to
    /// record for it (see `forget_call_forgets_the_read_ledger_entry_its_call_id_recorded`
    /// and `forget_call_is_a_no_op_when_the_call_never_recorded_an_artifact`
    /// in `tools::context::tests`, which cover that half of the deadlock
    /// guard end to end).
    #[test]
    fn eliding_a_read_reports_its_path_so_the_ledger_can_forget_it() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            let mut reading = call(&format!("c{index}"));
            reading.tool_calls[0].args = format!(r#"{{"absolute_path":"src/file{index}.rs"}}"#);
            history.push(reading);
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(trim.elided > 0, "nothing was elided");
        assert_eq!(
            trim.elided_tool_calls.len(),
            trim.elided,
            "every elided result should report its call id"
        );
        assert!(trim.elided_tool_calls.contains(&"c0".to_string()));
        // The retained newest reads are not forgotten: their content is still
        // in the conversation, so nothing about them is reported as elided.
        assert!(!trim.elided_tool_calls.contains(&"c39".to_string()));
    }

    /// `trim_history` reports every elided call's id, not just `read_file`'s —
    /// it has no way to tell them apart, and must not need one. A `bash`
    /// elision costs nothing beyond an id that `ExecutionContext::forget_call`
    /// will find nothing recorded for.
    #[test]
    fn eliding_any_tool_reports_its_call_id() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            let mut running = call(&format!("c{index}"));
            running.tool_calls[0].name = "bash".to_string();
            running.tool_calls[0].args = r#"{"command":"ls"}"#.to_string();
            history.push(running);
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        let trim = trim_history(&mut history, 32 * 1024);

        assert!(trim.elided > 0, "nothing was elided");
        assert_eq!(trim.elided_tool_calls.len(), trim.elided);
        assert!(trim.elided_tool_calls.contains(&"c0".to_string()));
    }

    /// The stub names the tool, so the model can judge whether re-running the
    /// call is worth a round-trip instead of re-running it blindly.
    #[test]
    fn an_elided_result_says_what_produced_it() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        trim_history(&mut history, 32 * 1024);

        let stub = history
            .iter()
            .find(|message| message.role == Role::Tool && message.content.starts_with('['))
            .expect("a result was elided");
        assert!(stub.content.contains("read_file"), "stub: {}", stub.content);
        assert!(stub.content.contains("elided"), "stub: {}", stub.content);
        // The id must survive, or the result orphans the call that issued it.
        assert!(stub.tool_call_id.is_some());
    }

    /// The newest results are the working set. Eliding them would send the
    /// model straight back to re-reading what it just read — the loop this is
    /// meant to break.
    #[test]
    fn the_newest_tool_results_keep_their_content() {
        // A budget roomy enough that the count, not the byte ceiling, is what
        // bounds retention.
        let budget = 256 * 1024;
        let mut history = vec![message(Role::User, "task")];
        for index in 0..100 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        trim_history(&mut history, budget);

        let intact = history
            .iter()
            .filter(|message| message.role == Role::Tool)
            .rev()
            .take(RETAINED_TOOL_RESULTS)
            .filter(|message| message.content.starts_with("xxxx"))
            .count();
        assert_eq!(intact, RETAINED_TOOL_RESULTS);
    }

    /// The byte ceiling, not the count. Ten 64 KB reads would be 640 KB of
    /// "working set" — more than the entire request on a small budget, which
    /// would leave elision unable to reach its target and hand the job back to
    /// the drop path.
    #[test]
    fn retention_never_exceeds_its_share_of_the_budget() {
        let budget = 64 * 1024;
        let mut history = vec![message(Role::User, "task")];
        for index in 0..30 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(64 * 1024)));
        }
        let trim = trim_history(&mut history, budget);

        assert_eq!(trim.dropped, 0, "elision should have sufficed");
        let retained: usize = history
            .iter()
            .filter(|message| message.role == Role::Tool && message.content.starts_with("xxxx"))
            .map(message_bytes)
            .sum();
        assert!(
            retained <= budget / RETAINED_TOOL_RESULT_BUDGET_SHARE,
            "retained {retained} bytes of a {budget} byte budget"
        );
    }

    /// Elision must not make the request bigger. A tool result shorter than the
    /// stub that would replace it is left alone.
    #[test]
    fn a_tiny_result_is_not_replaced_by_a_longer_stub() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), "ok"));
            history.push(message(Role::Assistant, &"y".repeat(4096)));
        }
        trim_history(&mut history, 8 * 1024);

        for message in history.iter().filter(|m| m.role == Role::Tool) {
            assert_eq!(message.content, "ok", "a 2-byte result was rewritten");
        }
    }

    /// Both pins are the same message when the session has had exactly one
    /// prompt: it must appear once, not twice.
    #[test]
    fn a_single_prompt_is_pinned_once() {
        let mut history = vec![message(Role::User, "the only task")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        trim_history(&mut history, 32 * 1024);

        let prompts = history
            .iter()
            .filter(|message| message.role == Role::User)
            .count();
        assert_eq!(prompts, 1);
    }

    /// A prompt still inside the retained window is not also copied to the
    /// front; it would appear twice in the request.
    #[test]
    fn a_prompt_inside_the_window_is_not_duplicated() {
        let mut history = vec![message(Role::User, "opening task")];
        for index in 0..40 {
            history.push(call(&format!("c{index}")));
            history.push(result(&format!("c{index}"), &"x".repeat(4096)));
        }
        history.push(message(Role::User, "still recent"));
        trim_history(&mut history, 32 * 1024);

        let recent = history
            .iter()
            .filter(|message| message.content == "still recent")
            .count();
        assert_eq!(recent, 1);
    }

    /// The count drives a user-facing notice, so it must report messages
    /// actually removed — the pinned prompts are re-inserted, not dropped.
    #[test]
    fn the_dropped_count_excludes_pinned_prompts() {
        let mut history = vec![message(Role::User, "task")];
        for index in 0..40 {
            history.push(message(
                Role::Assistant,
                &format!("step {index}: {}", "x".repeat(2048)),
            ));
        }
        let before = history.len();
        let trim = trim_history(&mut history, 32 * 1024);
        assert!(trim.dropped > 0, "the drop path did not run");
        assert_eq!(trim.dropped, before - history.len());
    }

    #[test]
    fn a_history_within_budget_drops_nothing() {
        let mut history = vec![message(Role::User, "task")];
        assert_eq!(
            trim_history(&mut history, DEFAULT_MAX_HISTORY_BYTES),
            TrimOutcome::default()
        );
    }

    #[test]
    fn the_automatic_budget_reserves_output_safety_and_overhead() {
        assert_eq!(history_budget_bytes(0), DEFAULT_MAX_HISTORY_BYTES);
        assert_eq!(
            ResolvedHistoryBudget::automatic_bytes(200_000, Some(20_000), 3_000, 6_000),
            Some((200_000 - 20_000 - 2_000 - 3_000) * BYTES_PER_TOKEN)
        );
        assert_eq!(
            ResolvedHistoryBudget::automatic_bytes(100_000, None, 0, 0),
            Some((100_000 - 25_000 - 1_024) * BYTES_PER_TOKEN)
        );
        assert_eq!(
            ResolvedHistoryBudget::automatic_bytes(2_000, Some(1_000), 0, 0),
            None
        );
    }

    #[test]
    fn a_large_window_is_not_clamped_to_one_megabyte() {
        let budget = history_budget_bytes(1_048_576);
        assert!(budget > 1024 * 1024, "{budget}");
        assert_eq!(
            history_budget_tokens(1_048_576) as usize,
            budget / BYTES_PER_TOKEN
        );
    }

    #[test]
    fn message_bytes_counts_tool_call_payloads() {
        // A call's arguments are sent too, so they cannot be free.
        let mut heavy = call("c0");
        heavy.tool_calls[0].args = "z".repeat(1000);
        assert!(message_bytes(&heavy) > 1000);
    }
}
