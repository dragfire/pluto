use std::collections::BTreeMap;

use anyhow::anyhow;
use eventsource_stream::Eventsource;
use futures::StreamExt;

use crate::providers::{SseStreamParser, TokenStream, ToolCall, ToolCallId};

pub fn stream_sse<P>(response: reqwest::Response, mut parser: P) -> TokenStream
where
    P: SseStreamParser,
{
    let stream = async_stream::stream! {
        let mut event_stream = response.bytes_stream().eventsource();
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
                            break;
                        }
                    }
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                },
                Err(e) => {
                    yield Err(anyhow!("SSE Error: {}", e));
                    break;
                }
            }
        }
    };
    Box::pin(stream)
}

pub struct ToolCallAssembler {
    calls: BTreeMap<u32, ToolCall>,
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

    pub fn push_args(&mut self, index: u32, args: String) {
        let entry = self.calls.entry(index).or_default();
        entry.args.push_str(&args);
    }

    pub fn assemble(&mut self) -> Vec<ToolCall> {
        std::mem::take(&mut self.calls).into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::ToolCallAssembler;

    #[test]
    fn assembles_split_tool_name_and_arguments() {
        let mut assembler = ToolCallAssembler::new();
        assembler.push_id(0, "call-1".to_string());
        assembler.push_name(0, "read_".to_string());
        assembler.push_args(0, r#"{"path":"/app/"#.to_string());
        assembler.push_name(0, "file".to_string());
        assembler.push_args(0, r#"input.txt"}"#.to_string());

        let calls = assembler.assemble();

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].args, r#"{"path":"/app/input.txt"}"#);
    }
}
