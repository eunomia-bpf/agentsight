// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use crate::event::Event;
use crate::view::llm::{
    body_json, extract_model, extract_model_from_path, extract_token_usage, is_llm_path,
    provider_from_host,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    HttpRequest,
    HttpResponse,
    LlmRequest,
    LlmResponse,
    LlmError,
    ProcessExec,
    ProcessExit,
    FsOpen,
    FsRead,
    FsWrite,
    FsMutation,
    StdioMessage,
    StdioRpc,
    ResourceSample,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Severity {
    Debug,
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalEvent {
    pub schema_version: u16,
    pub event_id: String,
    pub timestamp_ms: u64,
    pub source: String,
    pub kind: EventKind,
    pub severity: Severity,
    pub summary: Option<String>,
    pub pid: Option<u32>,
    pub tid: Option<u64>,
    pub ppid: Option<u32>,
    pub comm: Option<String>,
    pub host: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub status_code: Option<u16>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub request_id: Option<String>,
    pub response_id: Option<String>,
    pub protocol: Option<String>,
    pub connection_id: Option<String>,
    pub stream_id: Option<u32>,
    pub http_exchange_id: Option<String>,
    pub correlation_method: Option<String>,
    pub correlation_status: Option<String>,
    pub correlation_version: Option<u16>,
    pub completion_reason: Option<String>,
    pub confidence: Option<f32>,
    pub attributes: Value,
}

pub fn normalize_event(event: &Event, raw_event_id: String) -> CanonicalEvent {
    let data = &event.data;
    let source = event.source.clone();
    let tid = data.get("tid").and_then(|v| v.as_u64());
    let ppid = data.get("ppid").and_then(|v| v.as_u64()).map(|v| v as u32);

    let mut method = data
        .get("method")
        .or_else(|| data.get("rpc_method"))
        .and_then(|v| v.as_str())
        .map(String::from);
    let mut path = data.get("path").and_then(|v| v.as_str()).map(String::from);
    let status_code = data
        .get("status_code")
        .and_then(|v| v.as_u64())
        .map(|v| v as u16);
    let host = data
        .get("host")
        .and_then(|v| v.as_str())
        .or_else(|| {
            data.get("headers")
                .and_then(|h| h.get("host"))
                .and_then(|v| v.as_str())
                .or_else(|| {
                    data.get("headers")
                        .and_then(|h| h.get(":authority"))
                        .and_then(|v| v.as_str())
                })
        })
        .map(String::from);
    let request_id = extract_request_id(data);
    let response_id = data
        .get("response_id")
        .or_else(|| data.get("message_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let protocol = data
        .get("protocol")
        .and_then(Value::as_str)
        .map(str::to_string);
    let connection_id = data
        .get("connection_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let stream_id = data
        .get("stream_id")
        .and_then(Value::as_u64)
        .map(|value| value as u32);
    let http_exchange_id = data
        .get("http_exchange_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let correlation_method = data
        .get("correlation_method")
        .and_then(Value::as_str)
        .map(str::to_string);
    let correlation_status = data
        .get("correlation_status")
        .and_then(Value::as_str)
        .map(str::to_string);
    let correlation_version = data
        .get("correlation_version")
        .and_then(Value::as_u64)
        .map(|value| value as u16);
    let completion_reason = data
        .get("completion_reason")
        .and_then(Value::as_str)
        .map(str::to_string);

    let message_type = data.get("message_type").and_then(|v| v.as_str());
    let provider = host.as_deref().map(provider_from_host);

    let body = body_json(data);
    let mut model = body
        .as_ref()
        .and_then(extract_model)
        .or_else(|| path.as_deref().and_then(extract_model_from_path));

    let mut kind = EventKind::Unknown;
    let mut severity = Severity::Info;

    let path_is_llm = path.as_deref().map(is_llm_path).unwrap_or(false);
    let body_is_llm = body
        .as_ref()
        .is_some_and(|body| extract_model(body).is_some() || !extract_token_usage(body).is_empty());

    if source == "http_parser" {
        match message_type {
            Some("request") => {
                kind = if path_is_llm {
                    EventKind::LlmRequest
                } else {
                    EventKind::HttpRequest
                };
            }
            Some("response") => {
                let is_error = status_code.map(|c| c >= 400).unwrap_or(false);
                if is_error {
                    severity = Severity::Error;
                }
                kind = if path_is_llm || body_is_llm {
                    if is_error {
                        EventKind::LlmError
                    } else {
                        EventKind::LlmResponse
                    }
                } else {
                    EventKind::HttpResponse
                };
            }
            _ => kind = EventKind::Unknown,
        }
    } else if source == "sse_processor" {
        // A stream of nothing but comments and heartbeats parses to no
        // records and holds no content. It is an HTTP response, not an LLM
        // one: an LLM row from it has no model and no output, and lands as an
        // orphan call whenever its request was never seen.
        let has_records = data
            .get("sse_events")
            .and_then(Value::as_array)
            .is_some_and(|events| !events.is_empty());
        let has_content = ["text_content", "json_content"]
            .iter()
            .any(|field| data.get(field).and_then(Value::as_str).is_some_and(|text| !text.is_empty()));
        if has_records || has_content {
            kind = EventKind::LlmResponse;
            model = model.or_else(|| extract_sse_model(data));
        } else {
            kind = EventKind::HttpResponse;
        }
    } else if source == "process" {
        let event_name = data.get("event").and_then(|v| v.as_str()).unwrap_or("");
        kind = match event_name {
            "EXEC" => EventKind::ProcessExec,
            "EXIT" => EventKind::ProcessExit,
            e if e.contains("FILE_READ") => EventKind::FsRead,
            e if e.contains("FILE_OPEN") => EventKind::FsOpen,
            e if e.contains("FILE_WRITE") => EventKind::FsWrite,
            e if e.contains("FILE_") => EventKind::FsMutation,
            _ => EventKind::Unknown,
        };
    } else if source == "stdio" || source == "stdiocap" {
        kind = if data.get("rpc_method").is_some() || data.get("rpc_kind").is_some() {
            EventKind::StdioRpc
        } else {
            EventKind::StdioMessage
        };
    } else if source == "system" {
        kind = EventKind::ResourceSample;
        if data.get("alert").and_then(|v| v.as_bool()).unwrap_or(false) {
            severity = Severity::Warning;
        }
    }

    if method.is_none() && kind == EventKind::HttpRequest {
        method = data
            .get("first_line")
            .and_then(|v| v.as_str())
            .and_then(|line| line.split_whitespace().next())
            .map(String::from);
    }
    if path.is_none() && kind == EventKind::HttpRequest {
        path = data
            .get("first_line")
            .and_then(|v| v.as_str())
            .and_then(|line| line.split_whitespace().nth(1))
            .map(String::from);
    }

    let summary = build_summary(kind, &method, &host, &path, status_code, data);

    CanonicalEvent {
        schema_version: 1,
        event_id: format!("canon-{}", raw_event_id),
        timestamp_ms: event.timestamp,
        source,
        kind,
        severity,
        summary,
        pid: Some(event.pid),
        tid,
        ppid,
        comm: Some(event.comm.clone()),
        host,
        method,
        path,
        status_code,
        provider,
        model,
        request_id,
        response_id,
        protocol,
        connection_id,
        stream_id,
        http_exchange_id,
        correlation_method,
        correlation_status,
        correlation_version,
        completion_reason,
        confidence: data
            .get("confidence")
            .and_then(Value::as_f64)
            .map(|value| value as f32)
            .or(Some(0.75)),
        attributes: data.clone(),
    }
}

fn extract_request_id(data: &Value) -> Option<String> {
    let direct = data
        .get("request_id")
        .or_else(|| data.get("requestId"))
        .or_else(|| data.get("requestID"))
        .or_else(|| data.get("rpc_id"))
        .and_then(|v| v.as_str());
    if let Some(id) = direct {
        return Some(id.to_string());
    }

    let headers = data.get("headers")?.as_object()?;
    [
        "request-id",
        "x-request-id",
        "x-correlation-id",
        "x-amzn-requestid",
        "x-amzn-request-id",
        "x-goog-request-id",
        "x-openai-request-id",
        "anthropic-request-id",
    ]
    .iter()
    .find_map(|name| header_value(headers, name).map(String::from))
}

fn header_value<'a>(headers: &'a serde_json::Map<String, Value>, name: &str) -> Option<&'a str> {
    headers.iter().find_map(|(key, value)| {
        key.eq_ignore_ascii_case(name)
            .then(|| value.as_str())
            .flatten()
    })
}

fn build_summary(
    kind: EventKind,
    method: &Option<String>,
    host: &Option<String>,
    path: &Option<String>,
    status_code: Option<u16>,
    data: &Value,
) -> Option<String> {
    match kind {
        EventKind::LlmRequest | EventKind::HttpRequest => Some(format!(
            "{} {}{}",
            method.as_deref().unwrap_or("HTTP"),
            host.as_deref().unwrap_or(""),
            path.as_deref().unwrap_or("")
        )),
        EventKind::LlmResponse | EventKind::HttpResponse | EventKind::LlmError => Some(format!(
            "HTTP {}",
            status_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "response".to_string())
        )),
        EventKind::ProcessExec => data
            .get("filename")
            .and_then(|v| v.as_str())
            .map(|f| format!("exec {}", f)),
        EventKind::ProcessExit => {
            process_exit_summary(data).or_else(|| Some("process exit".to_string()))
        }
        EventKind::FsOpen | EventKind::FsRead | EventKind::FsWrite | EventKind::FsMutation => data
            .get("path")
            .or_else(|| data.get("filepath"))
            .and_then(|v| v.as_str())
            .map(|p| {
                let target_suffix = data
                    .get("target_path")
                    .and_then(Value::as_str)
                    .filter(|target| !target.is_empty() && *target != p)
                    .map(|target| format!(" -> {target}"))
                    .unwrap_or_default();
                if let Some(outcome) = data.get("outcome").and_then(Value::as_str) {
                    let action = data
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("access");
                    if outcome == "failure"
                        && let Some(nt_status) = data.get("nt_status").and_then(Value::as_str)
                    {
                        format!("file {action} {p}{target_suffix} (failure: {nt_status})")
                    } else {
                        format!("file {action} {p}{target_suffix} ({outcome})")
                    }
                } else {
                    format!("file {p}{target_suffix}")
                }
            }),
        EventKind::StdioMessage => data
            .get("stream")
            .and_then(|v| v.as_str())
            .map(|stream| format!("{} output", stream)),
        EventKind::StdioRpc => {
            let kind = data
                .get("rpc_kind")
                .and_then(|v| v.as_str())
                .unwrap_or("message");
            let method = data
                .get("rpc_method")
                .and_then(|v| v.as_str())
                .or_else(|| data.get("rpc_tool_name").and_then(|v| v.as_str()));
            Some(match method {
                Some(method) => format!("stdio {} {}", kind, method),
                None => format!("stdio {}", kind),
            })
        }
        _ => None,
    }
}

fn process_exit_summary(data: &Value) -> Option<String> {
    let exit_code = data.get("exit_code").and_then(|v| v.as_i64())?;
    let mut summary = match data.get("exit_signal").and_then(|v| v.as_i64()) {
        Some(signal) if signal > 0 => format!("killed by signal {}", signal),
        _ => format!("exit code {}", exit_code),
    };
    if let Some(duration_ms) = data.get("duration_ms").and_then(|v| v.as_u64()) {
        summary.push_str(&format!(" ({}ms)", duration_ms));
    }
    Some(summary)
}

fn extract_sse_model(data: &Value) -> Option<String> {
    let events = data.get("sse_events")?.as_array()?;
    for event in events {
        let parsed = event.get("parsed_data")?;
        if let Some(model) = parsed
            .get("message")
            .and_then(|m| m.get("model"))
            .and_then(|v| v.as_str())
            .or_else(|| parsed.get("modelVersion").and_then(|v| v.as_str()))
            .or_else(|| parsed.get("model").and_then(|v| v.as_str()))
        {
            return Some(model.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn process_exit_summary_names_a_terminating_signal() {
        assert_eq!(
            process_exit_summary(&json!({"exit_code": 0, "exit_signal": 9, "duration_ms": 5})),
            Some("killed by signal 9 (5ms)".to_string())
        );
        assert_eq!(
            process_exit_summary(&json!({"exit_code": 3})),
            Some("exit code 3".to_string())
        );
    }

    #[test]
    fn normalizes_anthropic_llm_request() {
        let event = Event::new_with_timestamp(
            1,
            "http_parser".to_string(),
            42,
            "claude".to_string(),
            json!({
                "tid": 7,
                "message_type": "request",
                "method": "POST",
                "path": "/v1/messages",
                "headers": { "host": "api.anthropic.com" },
                "body": "{\"model\":\"claude-sonnet-4-20250514\"}"
            }),
        );
        let canonical = normalize_event(&event, "raw-1".to_string());
        assert_eq!(canonical.kind, EventKind::LlmRequest);
        assert_eq!(canonical.provider.as_deref(), Some("anthropic"));
        assert_eq!(canonical.model.as_deref(), Some("claude-sonnet-4-20250514"));
    }

    #[test]
    fn normalizes_file_read_distinct_from_mutations_and_includes_outcome_summary() {
        let read_event = Event::new_with_timestamp(
            1,
            "process".to_string(),
            42,
            "app.exe".to_string(),
            json!({
                "event": "FILE_READ",
                "action": "read",
                "outcome": "success",
                "path": r"C:\repo\notes.md",
            }),
        );
        let read_canonical = normalize_event(&read_event, "raw-read".to_string());
        assert_eq!(read_canonical.kind, EventKind::FsRead);
        assert_eq!(
            read_canonical.summary.as_deref(),
            Some(r"file read C:\repo\notes.md (success)")
        );

        let fail_event = Event::new_with_timestamp(
            2,
            "process".to_string(),
            42,
            "app.exe".to_string(),
            json!({
                "event": "FILE_OPEN",
                "action": "open",
                "outcome": "failure",
                "nt_status": "0xC0000022",
                "path": r"C:\repo\secret.txt",
            }),
        );
        let fail_canonical = normalize_event(&fail_event, "raw-fail".to_string());
        assert_eq!(fail_canonical.kind, EventKind::FsOpen);
        assert_eq!(
            fail_canonical.summary.as_deref(),
            Some(r"file open C:\repo\secret.txt (failure: 0xC0000022)")
        );
    }

    #[test]
    fn normalizes_file_rename_summary_with_target_path() {
        let rename_ok = Event::new_with_timestamp(
            1,
            "process".to_string(),
            42,
            "app.exe".to_string(),
            json!({
                "event": "FILE_RENAME",
                "action": "rename",
                "outcome": "success",
                "path": r"C:\repo\a.txt",
                "target_path": r"C:\repo\b.txt",
            }),
        );
        let ok_canonical = normalize_event(&rename_ok, "raw-rename-ok".to_string());
        assert_eq!(
            ok_canonical.summary.as_deref(),
            Some(r"file rename C:\repo\a.txt -> C:\repo\b.txt (success)")
        );

        let rename_fail = Event::new_with_timestamp(
            2,
            "process".to_string(),
            42,
            "app.exe".to_string(),
            json!({
                "event": "FILE_RENAME",
                "action": "rename",
                "outcome": "failure",
                "nt_status": "0xC0000035",
                "path": r"C:\repo\a.txt",
                "target_path": r"C:\repo\b.txt",
            }),
        );
        let fail_canonical = normalize_event(&rename_fail, "raw-rename-fail".to_string());
        assert_eq!(
            fail_canonical.summary.as_deref(),
            Some(r"file rename C:\repo\a.txt -> C:\repo\b.txt (failure: 0xC0000035)")
        );

        let rename_same = Event::new_with_timestamp(
            3,
            "process".to_string(),
            42,
            "app.exe".to_string(),
            json!({
                "event": "FILE_RENAME",
                "action": "rename",
                "outcome": "success",
                "path": r"C:\repo\a.txt",
                "target_path": r"C:\repo\a.txt",
            }),
        );
        let same_canonical = normalize_event(&rename_same, "raw-rename-same".to_string());
        assert_eq!(
            same_canonical.summary.as_deref(),
            Some(r"file rename C:\repo\a.txt (success)")
        );
    }
}
