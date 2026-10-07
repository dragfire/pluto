use std::collections::BTreeMap;

use eventsource_stream::Eventsource;
use futures::StreamExt;

use crate::providers::{
    ProviderError, SseStreamParser, StreamEvent, TokenStream, ToolCall, ToolCallArgs, ToolCallId,
};

/// Stop a byte stream once it has produced more than `limit` bytes.
///
/// Errors are `io::Error` because this must be able to *construct* one: a
/// `reqwest::Error` cannot be built outside reqwest, and the budget breach has
/// to enter the stream as an error rather than as a silent truncation, which
/// would look to the parser like a clean end.
fn bounded_bytes<S, B, E>(
    stream: S,
    limit: usize,
) -> impl futures::Stream<Item = std::io::Result<B>>
where
    S: futures::Stream<Item = std::result::Result<B, E>>,
    B: AsRef<[u8]>,
    E: Into<std::io::Error>,
{
    let mut remaining = limit;
    stream.map(move |chunk| {
        let chunk = chunk.map_err(Into::into)?;
        remaining = remaining.checked_sub(chunk.as_ref().len()).ok_or_else(|| {
            std::io::Error::other(format!("response exceeded the {limit} byte limit"))
        })?;
        Ok(chunk)
    })
}

pub fn stream_sse<P>(response: reqwest::Response, mut parser: P) -> TokenStream
where
    P: SseStreamParser,
{
    let stream = async_stream::stream! {
        // Bounded before `eventsource` sees the bytes: it buffers until a
        // frame terminator, so a provider that never sends one would grow one
        // frame without limit. Counting raw bytes caps the frame and the whole
        // response in the same place.
        let bounded = bounded_bytes(
            response
                .bytes_stream()
                .map(|chunk| chunk.map_err(std::io::Error::other)),
            crate::providers::limits::RESPONSE_BYTES,
        );
        let mut event_stream = bounded.eventsource();
        // Whether the stream ended by saying so. Falling off the end without
        // it is a closed connection, which is not the same thing.
        let mut terminated = false;
        while let Some(event_res) = event_stream.next().await {
            match event_res {
                Ok(event) => match parser.parse_event(event) {
                    Ok(events) => {
                        let mut stream_done = false;
                        for parsed_event in events {
                            let is_done = matches!(parsed_event, super::StreamEvent::Done { .. });
                            yield Ok(parsed_event);
                            if is_done {
                                stream_done = true;
                                break;
                            }
                        }
                        if stream_done {
                            terminated = true;
                            break;
                        }
                    }
                    Err(e) => {
                        yield Err(e);
                        terminated = true;
                        break;
                    }
                },
                Err(e) => {
                    yield Err(ProviderError::TransportMessage {
                        provider: "openai-compatible".to_string(),
                        message: e.to_string(),
                    });
                    terminated = true;
                    break;
                }
            }
        }
        if !terminated {
            // The connection closed with nothing said about why. The adapter
            // decides whether that is a completion it can vouch for.
            match parser.on_eof() {
                Ok(events) => for event in events { yield Ok(event); },
                Err(error) => yield Err(error),
            }
        }
    };
    Box::pin(stream)
}

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

/// Splits inline reasoning out of a content stream.
///
/// Endpoints report a model's reasoning two ways. The structured one puts it on
/// its own `delta.reasoning` field, which needs no help. The other inlines it
/// into `delta.content` wrapped in `<think>…</think>` — and passing that
/// through untouched prints the model's private reasoning into the transcript,
/// closing tag and all, which is exactly what a stray `</think` in the output
/// is.
///
/// The tags do not respect chunk boundaries: `<`, `/th`, and `ink>` can arrive
/// in three separate deltas. So a delta's trailing bytes are held back whenever
/// they could still turn out to be the front of a tag, and released as soon as
/// the next delta settles the question. Nothing is dropped — every byte leaves
/// as either text or reasoning, including a `<think>` that never closes.
#[derive(Debug, Default)]
pub struct ThinkSplitter {
    inside: bool,
    /// Bytes seen but not yet classifiable: a partial tag, or what follows one
    /// within the same delta.
    pending: String,
}

impl ThinkSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Classify a content delta, emitting zero or more text and reasoning
    /// events. Emits nothing when the whole delta is a possible partial tag.
    pub fn push(&mut self, chunk: &str) -> Vec<StreamEvent> {
        self.pending.push_str(chunk);
        let mut events = Vec::new();
        loop {
            let tag = if self.inside { THINK_CLOSE } else { THINK_OPEN };
            let Some(at) = self.pending.find(tag) else {
                break;
            };
            let before: String = self.pending.drain(..at).collect();
            self.pending.drain(..tag.len());
            Self::emit(&mut events, self.inside, before);
            self.inside = !self.inside;
        }
        // What remains holds no complete tag. Everything before the longest
        // suffix that could still *become* one is settled and can go out now.
        let tag = if self.inside { THINK_CLOSE } else { THINK_OPEN };
        let held = partial_tag_suffix(&self.pending, tag);
        let settled: String = self.pending.drain(..self.pending.len() - held).collect();
        Self::emit(&mut events, self.inside, settled);
        events
    }

    /// Release whatever is still held, at end of stream. A truncated tag or an
    /// unclosed `<think>` surfaces rather than being swallowed — losing the
    /// model's last words is worse than showing a stray bracket.
    pub fn flush(&mut self) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let held = std::mem::take(&mut self.pending);
        Self::emit(&mut events, self.inside, held);
        events
    }

    fn emit(events: &mut Vec<StreamEvent>, inside: bool, text: String) {
        if text.is_empty() {
            return;
        }
        events.push(if inside {
            StreamEvent::ReasoningChunk(text)
        } else {
            StreamEvent::TextChunk(text)
        });
    }
}

/// Length of the longest suffix of `text` that is a proper prefix of `tag`.
///
/// This is what must be held back: `…and <` could be the start of `<think>`, or
/// could be a less-than sign the model actually meant.
fn partial_tag_suffix(text: &str, tag: &str) -> usize {
    (1..tag.len().min(text.len()) + 1)
        .rev()
        .find(|&len| {
            text.is_char_boundary(text.len() - len) && tag.starts_with(&text[text.len() - len..])
        })
        .unwrap_or(0)
}

/// One call while its fragments are still arriving. Arguments stay a plain
/// `String` until [`ToolCallAssembler::assemble`], the single point where they
/// are classified into a [`ToolCallArgs`].
#[derive(Debug, Default)]
struct PartialToolCall {
    id: ToolCallId,
    name: String,
    args: String,
}

#[derive(Debug)]
pub struct ToolCallAssembler {
    calls: BTreeMap<u32, PartialToolCall>,
}

impl Default for ToolCallAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolCallAssembler {
    pub fn new() -> Self {
        Self {
            calls: BTreeMap::new(),
        }
    }

    pub fn push_id(&mut self, index: u32, id: String) {
        let entry = self.calls.entry(index).or_default();
        entry.id = ToolCallId::from(id);
    }

    pub fn push_name(&mut self, index: u32, name: String) {
        let entry = self.calls.entry(index).or_default();
        entry.name.push_str(&name);
    }

    /// The name assembled so far for one provider-local call position.
    ///
    /// The caller uses this only to report that the provider is still sending
    /// a call. It is intentionally separate from `assemble`: a non-empty name
    /// does not make the call valid or executable.
    pub fn name(&self, index: u32) -> Option<&str> {
        self.calls
            .get(&index)
            .map(|call| call.name.as_str())
            .filter(|name| !name.is_empty())
    }

    /// Append argument JSON, refusing to grow one call past
    /// [`limits::TOOL_CALL_ARGS_BYTES`].
    ///
    /// The cap is on the accumulation, not the fragment: a provider sending
    /// many small fragments reaches the same memory as one large one, and only
    /// the running total sees both.
    pub fn push_args(&mut self, index: u32, args: String) -> crate::providers::Result<()> {
        let entry = self.calls.entry(index).or_default();
        if entry.args.len() + args.len() > crate::providers::limits::TOOL_CALL_ARGS_BYTES {
            return Err(ProviderError::Protocol {
                provider: "openai-compatible".to_string(),
                message: format!(
                    "tool call arguments exceeded the {} byte limit",
                    crate::providers::limits::TOOL_CALL_ARGS_BYTES
                ),
            });
        }
        entry.args.push_str(&args);
        Ok(())
    }

    /// How many bytes of argument JSON have accumulated for one call position.
    ///
    /// A size, never the content: this exists so a frontend can show progress
    /// on a call whose arguments are an entire generated file. The count is of
    /// the raw provider fragments, so it includes JSON escaping and is an upper
    /// bound on the file the call will eventually write — close enough for a
    /// progress meter, and never to be used as a length for anything else.
    pub fn args_len(&self, index: u32) -> usize {
        self.calls.get(&index).map_or(0, |call| call.args.len())
    }

    pub fn assemble(&mut self) -> Vec<ToolCall> {
        std::mem::take(&mut self.calls)
            .into_values()
            .map(|call| ToolCall {
                id: call.id,
                name: call.name,
                args: ToolCallArgs::from(call.args),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{StreamEvent, ThinkSplitter, ToolCallAssembler};

    /// R12. `eventsource` buffers until a frame terminator, so a response
    /// that never sends one grows a single frame without limit.
    ///
    /// Driven with a small limit and a lazily generated stream, so the test
    /// never holds the payload either — allocating it to prove the client does
    /// not would be self-defeating. The production limit is
    /// `limits::RESPONSE_BYTES`, applied at the one call site in `stream_sse`.
    #[tokio::test]
    async fn a_stream_with_no_terminator_is_cut_off_at_its_byte_limit() {
        use futures::StreamExt;

        let limit = 4 * 1024;
        let chunk = vec![b'x'; 512];
        // Far more than the limit, produced one chunk at a time.
        let source = futures::stream::iter(
            std::iter::repeat_n(chunk.clone(), 10_000).map(Ok::<_, std::io::Error>),
        );

        let bounded = super::bounded_bytes(source, limit);
        futures::pin_mut!(bounded);
        let mut delivered = 0usize;
        let mut failure = None;
        while let Some(item) = bounded.next().await {
            match item {
                Ok(bytes) => delivered += bytes.len(),
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            }
        }

        let failure = failure.expect("an unbounded stream must fail rather than be absorbed");
        assert!(failure.contains("byte limit"), "{failure}");
        assert!(
            delivered <= limit,
            "delivered {delivered} bytes against a {limit} byte limit"
        );
    }

    /// R12. Backpressure bounds how many events are queued, not how large one
    /// is. Many small fragments reach the same memory as one huge one, so the
    /// cap has to be on the accumulation.
    #[test]
    fn tool_call_arguments_are_bounded_across_fragments() {
        let mut assembler = ToolCallAssembler::new();
        let fragment = "x".repeat(64 * 1024);
        let mut pushed = 0usize;

        let error = loop {
            match assembler.push_args(0, fragment.clone()) {
                Ok(()) => {
                    pushed += fragment.len();
                    assert!(
                        pushed <= crate::providers::limits::TOOL_CALL_ARGS_BYTES,
                        "accepted {pushed} bytes past the limit"
                    );
                }
                Err(error) => break error,
            }
        };

        assert!(error.to_string().contains("byte limit"), "{error}");
        assert!(
            pushed > crate::providers::limits::TOOL_CALL_ARGS_BYTES / 2,
            "the limit is too tight to be reached by legitimate traffic: {pushed}"
        );
    }

    /// Feeds `chunks` through a splitter and renders the result as a compact
    /// script: `T(…)` for visible text, `R(…)` for reasoning.
    fn split(chunks: &[&str]) -> String {
        let mut splitter = ThinkSplitter::new();
        let mut events: Vec<StreamEvent> = Vec::new();
        for chunk in chunks {
            events.extend(splitter.push(chunk));
        }
        events.extend(splitter.flush());
        events
            .iter()
            .map(|event| match event {
                StreamEvent::TextChunk(text) => format!("T({text})"),
                StreamEvent::ReasoningChunk(text) => format!("R({text})"),
                _ => "?".to_string(),
            })
            .collect()
    }

    #[test]
    fn inline_think_tags_are_routed_to_reasoning_not_text() {
        assert_eq!(
            split(&["<think>weighing it</think>the answer"]),
            "R(weighing it)T(the answer)"
        );
        // Content with no tags at all is untouched, which is the common case.
        assert_eq!(split(&["plain ", "prose"]), "T(plain )T(prose)");
        // Several thinking passes in one stream alternate cleanly.
        assert_eq!(
            split(&["a<think>one</think>b<think>two</think>c"]),
            "T(a)R(one)T(b)R(two)T(c)"
        );
    }

    /// A tag arriving split across deltas must still be recognized. Treating the
    /// fragments as prose puts a bare `</think` in the transcript.
    #[test]
    fn a_tag_split_across_deltas_is_still_recognized() {
        assert_eq!(
            split(&["<th", "ink>hmm<", "/th", "ink>", "done"]),
            "R(hmm)T(done)"
        );
        // Held bytes are released as soon as the next delta rules a tag out.
        assert_eq!(split(&["2 <", "3 is true"]), "T(2 )T(<3 is true)");
    }

    /// Nothing is dropped at end of stream: an unclosed `<think>` surfaces as
    /// reasoning, and a truncated tag as the text it turned out to be.
    #[test]
    fn unterminated_input_is_flushed_rather_than_swallowed() {
        assert_eq!(split(&["<think>cut off mid-th"]), "R(cut off mid-th)");
        assert_eq!(split(&["a < b"]), "T(a < b)");
        assert_eq!(split(&["trailing <"]), "T(trailing )T(<)");
    }

    /// A held suffix must never split a multi-byte character.
    #[test]
    fn multibyte_content_is_never_cut_mid_character() {
        assert_eq!(split(&["héllo → wörld"]), "T(héllo → wörld)");
        assert_eq!(split(&["<think>café</think>→"]), "R(café)T(→)");
    }

    #[test]
    fn assembles_split_tool_name_and_arguments() {
        let mut assembler = ToolCallAssembler::new();
        assembler.push_id(0, "call-1".to_string());
        assembler.push_name(0, "read_".to_string());
        assembler
            .push_args(0, r#"{"path":"/app/"#.to_string())
            .unwrap();
        assembler.push_name(0, "file".to_string());
        assembler
            .push_args(0, r#"input.txt"}"#.to_string())
            .unwrap();

        let calls = assembler.assemble();

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].args.raw(), r#"{"path":"/app/input.txt"}"#);
    }

    #[test]
    fn a_call_that_never_streams_arguments_is_the_empty_object() {
        let mut assembler = ToolCallAssembler::new();
        assembler.push_id(0, "call-1".to_string());
        assembler.push_name(0, "list_directory".to_string());

        let calls = assembler.assemble();

        assert!(!calls[0].args.is_malformed());
        assert_eq!(calls[0].args.wire(), "{}");
    }

    #[test]
    fn a_call_whose_arguments_stop_early_is_malformed() {
        let mut assembler = ToolCallAssembler::new();
        assembler.push_id(0, "call-1".to_string());
        assembler.push_name(0, "write_file".to_string());
        assembler
            .push_args(0, r#"{"content":"cut o"#.to_string())
            .unwrap();

        let calls = assembler.assemble();

        assert!(calls[0].args.is_malformed());
        assert_eq!(calls[0].args.raw(), r#"{"content":"cut o"#);
    }
}
