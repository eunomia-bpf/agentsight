// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

//! Reassembles newline-delimited JSON-RPC messages captured from local MCP
//! stdio streams.
//!
//! `stdiocap` observes read/write syscalls, so one JSON-RPC message may be
//! split across several events and one event may contain several messages.
//! This analyzer emits one enriched event per JSON-RPC message. It holds the
//! start of an unfinished message per process/fd/direction until the rest
//! arrives, and passes every other byte on as raw stdio.

use super::{Analyzer, AnalyzerError};
use crate::event::Event;
use crate::runners::EventStream;
use async_stream::stream;
use async_trait::async_trait;
use futures::StreamExt;
use serde::de::IgnoredAny;
use serde_json::{Map, Value};
use std::collections::HashMap;

const DEFAULT_MAX_BUFFER_BYTES: usize = 1 << 20;
/// How long an unfinished line may wait for its next chunk before it is passed
/// on as raw stdio, so a closed or stalled stream does not keep its buffer.
const PARTIAL_LINE_TTL_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StdioStreamKey {
    pid: u32,
    fd: String,
    direction: String,
}

/// The start of a JSON-RPC line, with the event of its latest chunk.
struct PartialLine {
    text: String,
    event: Event,
}

type PartialLines = HashMap<StdioStreamKey, PartialLine>;

pub struct McpStdioAnalyzer {
    partial_lines: PartialLines,
    max_buffer_bytes: usize,
}

impl McpStdioAnalyzer {
    pub fn new() -> Self {
        Self {
            partial_lines: HashMap::new(),
            max_buffer_bytes: DEFAULT_MAX_BUFFER_BYTES,
        }
    }

    #[cfg(test)]
    fn with_max_buffer_bytes(mut self, max_buffer_bytes: usize) -> Self {
        self.max_buffer_bytes = max_buffer_bytes;
        self
    }

    fn decode_event(
        event: Event,
        partial_lines: &mut PartialLines,
        max_buffer_bytes: usize,
    ) -> Vec<Event> {
        if event.source != "stdio" && event.source != "stdiocap" {
            return vec![event];
        }
        let Some(chunk) = event.data.get("data").and_then(Value::as_str) else {
            return vec![event];
        };
        let Some(key) = stream_key(&event) else {
            return vec![event];
        };

        let held = partial_lines.remove(&key);
        let continues_line = held.is_some() && !chunk.contains('\n');
        let text = held.map_or_else(String::new, |line| line.text) + chunk;
        let truncated = event.data.get("truncated").and_then(Value::as_bool) == Some(true);
        if truncated || text.len() > max_buffer_bytes {
            // Part of this line is missing or it is too long to hold.
            return vec![raw_event(&event, text)];
        }

        let mut output = Vec::new();
        let mut raw = String::new();
        let mut holds_line = false;
        for line in text.split_inclusive('\n') {
            if let Some(payload) = parse_json_rpc(line) {
                if !raw.trim().is_empty() {
                    output.push(raw_event(&event, std::mem::take(&mut raw)));
                }
                raw.clear();
                output.push(enriched_event(&event, line.trim(), payload));
            } else if !line.ends_with('\n')
                && ((continues_line && !line.ends_with('}')) || is_unfinished_object(line))
            {
                // Not passed on yet: redaction must see the whole message, not
                // a secret cut in half at a chunk boundary.
                holds_line = true;
                partial_lines.insert(
                    key.clone(),
                    PartialLine {
                        text: line.to_string(),
                        event: event.clone(),
                    },
                );
            } else {
                raw.push_str(line);
            }
        }
        if !raw.trim().is_empty() || (output.is_empty() && !holds_line) {
            output.push(raw_event(&event, raw));
        }
        output
    }

    /// Give up on lines whose latest chunk is older than `cutoff_ms`.
    fn release_partial_lines(partial_lines: &mut PartialLines, cutoff_ms: u64) -> Vec<Event> {
        let mut released = Vec::new();
        partial_lines.retain(|_, line| {
            let keep = line.event.timestamp >= cutoff_ms;
            if !keep {
                released.push(raw_event(&line.event, std::mem::take(&mut line.text)));
            }
            keep
        });
        released.sort_by_key(|event| event.timestamp);
        released
    }
}

impl Default for McpStdioAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Analyzer for McpStdioAnalyzer {
    async fn process(&mut self, mut stream: EventStream) -> Result<EventStream, AnalyzerError> {
        let mut partial_lines = std::mem::take(&mut self.partial_lines);
        let max_buffer_bytes = self.max_buffer_bytes.max(1);
        let processed = stream! {
            while let Some(event) = stream.next().await {
                let cutoff_ms = event.timestamp.saturating_sub(PARTIAL_LINE_TTL_MS);
                for event in Self::release_partial_lines(&mut partial_lines, cutoff_ms) {
                    yield event;
                }
                for event in Self::decode_event(event, &mut partial_lines, max_buffer_bytes) {
                    yield event;
                }
            }
            for event in Self::release_partial_lines(&mut partial_lines, u64::MAX) {
                yield event;
            }
        };
        Ok(Box::pin(processed))
    }
}

/// MCP messages are JSON-RPC 2.0 objects. Other JSON lines, such as structured
/// logs or an agent's `stream-json` output, are ordinary stdio.
fn parse_json_rpc(line: &str) -> Option<Value> {
    let line = line.trim();
    if !line.starts_with('{') || !line.ends_with('}') {
        return None;
    }
    serde_json::from_str::<Value>(line)
        .ok()
        .filter(|payload| payload.get("jsonrpc").and_then(Value::as_str) == Some("2.0"))
}

/// Whether `text` is valid JSON so far and only lacks its end.
fn is_unfinished_object(text: &str) -> bool {
    text.trim_start().starts_with('{')
        && serde_json::from_str::<IgnoredAny>(text).is_err_and(|error| error.is_eof())
}

/// `event` with `text` as its payload: its own chunk plus or minus the parts
/// that belong to other events of the same stream.
fn raw_event(event: &Event, text: String) -> Event {
    let mut event = event.clone();
    let chunk_len = event.data["data"].as_str().map_or(0, str::len);
    if text.len() != chunk_len {
        for field in ["len", "buf_size"] {
            if let Some(len) = event.data.get(field).and_then(Value::as_u64) {
                // `len` of a truncated chunk also counts its uncaptured bytes.
                let len = (len + text.len() as u64).saturating_sub(chunk_len as u64);
                event.data[field] = Value::from(len);
            }
        }
    }
    event.data["data"] = Value::String(text);
    event
}

fn stream_key(event: &Event) -> Option<StdioStreamKey> {
    let fd = event
        .data
        .get("fd")
        .map(Value::to_string)
        .or_else(|| event.data.get("fd_role").map(Value::to_string))?;
    Some(StdioStreamKey {
        pid: event.pid,
        fd,
        direction: event
            .data
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_ascii_uppercase(),
    })
}

fn enriched_event(event: &Event, raw: &str, payload: Value) -> Event {
    let mut data = match event.data.clone() {
        Value::Object(data) => data,
        _ => Map::new(),
    };
    let kind = rpc_kind(&payload);
    // Borrow the strings before `payload` is moved into the event data below.
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string);
    let id = payload
        .get("id")
        .filter(|id| !id.is_null())
        .map(stringify_rpc_id);
    // `prompts/get` also has a `params.name`; only `tools/call` names a tool.
    let tool_name = payload
        .pointer("/params/name")
        .filter(|_| method.as_deref() == Some("tools/call"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string);

    data.insert("data".to_string(), Value::String(raw.to_string()));
    data.insert("len".to_string(), Value::from(raw.len()));
    data.insert("buf_size".to_string(), Value::from(raw.len()));
    data.insert("rpc_kind".to_string(), Value::String(kind.to_string()));
    data.insert("rpc_payload".to_string(), payload);
    if let Some(method) = method {
        data.insert("rpc_method".to_string(), Value::String(method));
    }
    if let Some(id) = id {
        data.insert("rpc_id".to_string(), Value::String(id.clone()));
        data.insert("request_id".to_string(), Value::String(id));
    }
    if let Some(tool_name) = tool_name {
        data.insert("rpc_tool_name".to_string(), Value::String(tool_name));
    }
    if let Some(direction) = event.data.get("direction").cloned() {
        data.insert("rpc_direction".to_string(), direction);
    }

    Event {
        data: Value::Object(data),
        ..event.clone()
    }
}

fn rpc_kind(payload: &Value) -> &'static str {
    if payload.get("method").and_then(Value::as_str).is_some() {
        if payload.get("id").is_some_and(|id| !id.is_null()) {
            "request"
        } else {
            "notification"
        }
    } else if payload.get("result").is_some() {
        "response"
    } else if payload.get("error").is_some() {
        "error"
    } else {
        "unknown"
    }
}

fn stringify_rpc_id(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use serde_json::json;

    fn event(timestamp: u64, data: &str) -> Event {
        Event::new_with_timestamp(
            timestamp,
            "stdio".to_string(),
            42,
            "mcp-server".to_string(),
            json!({
                "direction": "READ",
                "fd": 0,
                "fd_role": "stdin",
                "data": data,
                "len": data.len(),
                "truncated": false,
            }),
        )
    }

    #[tokio::test]
    async fn reassembles_fragmented_and_coalesced_json_rpc() {
        let input = vec![
            event(1, r#"{"jsonrpc":"2.0","id":1,"method":"tools/c"#),
            event(
                2,
                concat!(
                    r#"all","params":{"name":"echo","arguments":{"text":"hi"}}}"#,
                    "\n",
                    r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                    "\n",
                ),
            ),
        ];
        let mut analyzer = McpStdioAnalyzer::new();
        let output = analyzer
            .process(Box::pin(stream::iter(input)))
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        let rpc = output
            .iter()
            .filter(|event| event.data.get("rpc_kind").is_some())
            .collect::<Vec<_>>();

        assert_eq!(rpc.len(), 2);
        assert_eq!(rpc[0].data["rpc_method"], "tools/call");
        assert_eq!(rpc[0].data["rpc_tool_name"], "echo");
        assert_eq!(rpc[1].data["rpc_kind"], "response");
        assert_eq!(rpc[1].data["rpc_id"], "1");
    }

    fn stream_event(timestamp: u64, fd: u32, direction: &str, data: &str) -> Event {
        let mut event = event(timestamp, data);
        event.data["fd"] = json!(fd);
        event.data["direction"] = json!(direction);
        event
    }

    #[tokio::test]
    async fn reassembles_interleaved_streams_independently() {
        // A request arriving on stdin and a response leaving on stdout are
        // split and interleaved; each stream keeps its own partial line.
        let input = vec![
            stream_event(1, 0, "READ", r#"{"jsonrpc":"2.0","id":3,"method":"#),
            stream_event(2, 1, "WRITE", r#"{"jsonrpc":"2.0","id":2,"#),
            stream_event(3, 0, "READ", "\"tools/list\"}\n"),
            stream_event(4, 1, "WRITE", "\"result\":{}}\n"),
        ];
        let mut analyzer = McpStdioAnalyzer::new();
        let output = analyzer
            .process(Box::pin(stream::iter(input)))
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        let rpc = output
            .iter()
            .filter(|event| event.data.get("rpc_kind").is_some())
            .collect::<Vec<_>>();

        assert_eq!(rpc.len(), 2);
        assert_eq!(rpc[0].data["rpc_method"], "tools/list");
        assert_eq!(rpc[0].data["rpc_id"], "3");
        assert_eq!(rpc[1].data["rpc_kind"], "response");
        assert_eq!(rpc[1].data["rpc_id"], "2");
    }

    #[test]
    fn drops_a_stream_buffer_once_its_lines_are_consumed() {
        let mut buffers = HashMap::new();
        McpStdioAnalyzer::decode_event(
            event(1, r#"{"jsonrpc":"2.0","id":1,"#),
            &mut buffers,
            DEFAULT_MAX_BUFFER_BYTES,
        );
        assert_eq!(buffers.len(), 1, "a partial line stays buffered");

        let output = McpStdioAnalyzer::decode_event(
            event(2, "\"result\":{}}\n"),
            &mut buffers,
            DEFAULT_MAX_BUFFER_BYTES,
        );
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["rpc_kind"], "response");
        assert!(buffers.is_empty(), "an emptied stream buffer is removed");
    }

    #[tokio::test]
    async fn redacts_a_secret_split_across_two_chunks_after_reassembly() {
        use crate::analyzers::{ContentRedactor, RedactionMode};

        let secret = ["sk-proj-", "abc1234567890XYZ9876543210"].concat();
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"fetch","arguments":{{"token":"{secret}"}}}}}}"#
        );
        let split = line.find("7890XYZ").unwrap();
        let input = vec![
            event(1, &line[..split]),
            event(2, &format!("{}\n", &line[split..])),
        ];

        // Same order as the trace pipeline: reassemble, then redact.
        let mut analyzer = McpStdioAnalyzer::new();
        let mut redactor = ContentRedactor::with_mode(RedactionMode::Preview);
        let reassembled = analyzer
            .process(Box::pin(stream::iter(input)))
            .await
            .unwrap();
        let output = redactor
            .process(reassembled)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;

        let rpc = output
            .iter()
            .find(|event| event.data.get("rpc_kind").is_some())
            .expect("the request is reassembled");
        assert_eq!(rpc.data["rpc_tool_name"], "fetch");
        let serialized =
            serde_json::to_string(&output.iter().map(|e| &e.data).collect::<Vec<_>>()).unwrap();
        assert!(!serialized.contains(&secret), "secret leaked: {serialized}");
        assert!(
            !serialized.contains("abc1234567"),
            "a chunk with half the secret leaked: {serialized}"
        );
        assert_eq!(output.len(), 1, "the first chunk is held, not emitted raw");
        assert!(serialized.contains("sk-proj-****3210"));
    }

    #[tokio::test]
    async fn keeps_capture_safe_when_a_message_is_truncated_or_oversized() {
        let mut truncated = event(1, "{\"jsonrpc\":\"2.0\"}");
        truncated.data["truncated"] = json!(true);
        let oversized = event(2, "0123456789");
        let mut analyzer = McpStdioAnalyzer::new().with_max_buffer_bytes(4);
        let output = analyzer
            .process(Box::pin(stream::iter(vec![truncated, oversized])))
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;

        assert_eq!(output.len(), 2);
        assert!(
            output
                .iter()
                .all(|event| event.data.get("rpc_kind").is_none())
        );
    }

    async fn run(input: Vec<Event>) -> Vec<Event> {
        McpStdioAnalyzer::new()
            .process(Box::pin(stream::iter(input)))
            .await
            .unwrap()
            .collect()
            .await
    }

    fn text(events: &[Event]) -> String {
        events
            .iter()
            .filter_map(|event| event.data["data"].as_str())
            .collect()
    }

    #[tokio::test]
    async fn json_that_is_not_json_rpc_stays_raw() {
        // `claude -p --output-format stream-json` prints JSON lines too.
        let line = "{\"type\":\"result\",\"id\":1,\"result\":\"ok\"}\n";
        let output = run(vec![event(1, line)]).await;

        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["data"], line);
        assert!(output[0].data.get("rpc_kind").is_none());
    }

    #[tokio::test]
    async fn text_around_a_message_is_kept_in_order() {
        let rpc = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let output = run(vec![event(1, &format!("starting\n{rpc}\nready\n"))]).await;

        let data = output
            .iter()
            .map(|event| event.data["data"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(data, ["starting\n", rpc, "ready\n"]);
        assert_eq!(output[1].data["rpc_kind"], "notification");
    }

    #[tokio::test]
    async fn a_held_chunk_is_not_lost_when_its_line_never_completes() {
        let head = r#"{"jsonrpc":"2.0","id":1,"result":{"text":""#;

        // The capture ends mid-line.
        let output = run(vec![event(1, head)]).await;
        assert_eq!(text(&output), head);

        // The rest of the line is larger than the capture size.
        let mut truncated = event(2, "tail");
        truncated.data["truncated"] = json!(true);
        let output = run(vec![event(1, head), truncated]).await;
        assert_eq!(text(&output), format!("{head}tail"));

        // The stream goes quiet while others stay active.
        let other = stream_event(1 + 60_000, 1, "WRITE", "log\n");
        let output = run(vec![event(1, head), other]).await;
        assert_eq!(text(&output), format!("{head}log\n"));
    }

    #[test]
    fn plain_output_without_a_newline_is_not_buffered() {
        let mut buffers = HashMap::new();
        let output = McpStdioAnalyzer::decode_event(
            event(1, "progress 10%\r"),
            &mut buffers,
            DEFAULT_MAX_BUFFER_BYTES,
        );
        assert_eq!(output.len(), 1);
        assert!(buffers.is_empty());
    }

    #[test]
    fn only_tool_calls_carry_a_tool_name() {
        let prompt = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/get\",\"params\":{\"name\":\"review\"}}\n";
        let output = McpStdioAnalyzer::decode_event(
            event(1, prompt),
            &mut HashMap::new(),
            DEFAULT_MAX_BUFFER_BYTES,
        );
        assert_eq!(output[0].data["rpc_method"], "prompts/get");
        assert!(output[0].data.get("rpc_tool_name").is_none());
    }
}
