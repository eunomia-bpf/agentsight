// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use super::capture_metadata::CaptureMetadataAccumulator;
use super::connection_registry::{ConnectionIdentity, ConnectionRegistry};
use super::protocol_events::HTTPEvent;
use super::{Analyzer, AnalyzerError};
use crate::event::Event;
use crate::runners::EventStream;
use async_trait::async_trait;
use flate2::{Decompress, FlushDecompress};
use futures::stream::StreamExt;
use loona_hpack::Decoder as HpackDecoder;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

#[cfg(test)]
#[path = "http_stream_tests.rs"]
mod stream_tests;

const MAX_HTTP2_STREAMS: usize = 1024;
const MAX_HTTP2_PENDING_HEADERS: usize = 1024;
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;
const MAX_HTTP2_HEADER_BLOCK_BYTES: usize = 64 * 1024;
const MAX_HTTP2_FRAME_BUFFER_BYTES: usize = (16 * 1024 * 1024) + 9;
const MAX_HTTP1_CONNECTIONS: usize = 1_024;
const MAX_HTTP2_CONNECTIONS: usize = 1_024;
/// Largest HTTP/1 message prefix kept per direction; beyond it the message is
/// emitted with `body_truncated`.
const MAX_HTTP1_BUFFER_BYTES: usize = MAX_HTTP_BODY_BYTES;
const MAX_BUFFERED_FRAGMENTS: usize = 4_096;
const MAX_HTTP1_PENDING_REQUESTS: usize = 1_024;

/// HTTP Parser Analyzer that parses SSL traffic into HTTP requests/responses
pub struct HTTPParser {
    /// Flag to include raw data in parsed events (default: true)
    include_raw_data: bool,
    registry: ConnectionRegistry,
    http1: HashMap<String, HTTP1ConnectionState>,
    http2: HashMap<String, HTTP2State>,
    websocket: WebSocketState,
    quarantined: HashSet<String>,
    last_loss_count: Option<u64>,
}

#[derive(Default)]
struct HTTP1ConnectionState {
    request_buffer: Vec<u8>,
    response_buffer: Vec<u8>,
    request_metadata: FragmentBuffer,
    response_metadata: FragmentBuffer,
    /// Bytes of a message already emitted truncated that must be discarded
    /// before parsing resumes, per direction.
    request_skip: usize,
    response_skip: usize,
    /// The chunked framing of a message already emitted truncated, followed
    /// without keeping its bytes, per direction.
    request_chunked_skip: Option<ChunkedSkip>,
    response_chunked_skip: Option<ChunkedSkip>,
    pending: VecDeque<(String, bool)>,
    next_request_seq: u64,
    // These slots follow TLS direction, not HTTP message type: a server
    // writes responses whereas a client reads them.
    request_sse: Option<HTTP1SseStream>,
    response_sse: Option<HTTP1SseStream>,
}

struct HTTP1SseStream {
    message: HTTPMessage,
    chunked: bool,
    remaining: Option<usize>,
    /// Data bytes of the current transfer chunk not yet drained, and whether
    /// that chunk's closing CRLF is still to come.
    chunk_left: usize,
    chunk_open: bool,
    metadata: MessageMetadata,
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
enum HTTP2Direction {
    Request,
    Response,
}

#[derive(Default)]
struct HTTP2StreamState {
    request_headers: HashMap<String, String>,
    response_headers: HashMap<String, String>,
    request_body: Vec<u8>,
    response_body: Vec<u8>,
    request_emitted: bool,
    response_emitted: bool,
    request_capture_metadata: MessageMetadata,
    response_capture_metadata: MessageMetadata,
}

struct PendingHTTP2Headers {
    direction: HTTP2Direction,
    block: Vec<u8>,
    end_stream: bool,
}

struct HTTP2Frame {
    frame_type: u8,
    flags: u8,
    stream_id: u32,
    payload: Vec<u8>,
}

// Keep provenance alongside buffered bytes. A TLS call may span frames/messages,
// and several frames may share one call. Count each contributing call once per
// derived message, including calls that supplied only a partial frame/header.
#[derive(Default)]
struct FragmentBuffer {
    next_id: u64,
    fragments: VecDeque<(usize, u64, Event)>,
}

#[derive(Default)]
struct MessageMetadata {
    last_id: Option<u64>,
    capture: CaptureMetadataAccumulator,
}

impl FragmentBuffer {
    fn push(&mut self, len: usize, event: &Event) {
        if len == 0 {
            return;
        }
        self.next_id += 1;
        let mut metadata_event = event.clone();
        if let Some(data) = metadata_event.data.as_object_mut() {
            data.remove("data");
            data.remove("data_hex");
        }
        self.fragments
            .push_back((len, self.next_id, metadata_event));
    }

    fn consume(&mut self, mut bytes: usize, target: &mut MessageMetadata) {
        while bytes > 0 {
            let Some((remaining, id, event)) = self.fragments.front_mut() else {
                break;
            };
            if target.last_id != Some(*id) {
                target.capture.observe_event(event);
                target.last_id = Some(*id);
            }
            let take = bytes.min(*remaining);
            bytes -= take;
            *remaining -= take;
            if *remaining == 0 {
                self.fragments.pop_front();
            }
        }
    }
}

struct HTTP2State {
    request_decoder: HpackDecoder<'static>,
    response_decoder: HpackDecoder<'static>,
    request_remainder: Vec<u8>,
    response_remainder: Vec<u8>,
    request_metadata: FragmentBuffer,
    response_metadata: FragmentBuffer,
    streams: HashMap<u32, HTTP2StreamState>,
    pending_headers: HashMap<(HTTP2Direction, u32), PendingHTTP2Headers>,
    goaway_last_stream_id: Option<u32>,
    /// Bytes of a DATA frame cut by capture loss that must be discarded
    /// before the next frame header, per direction.
    request_skip: usize,
    response_skip: usize,
    /// Directions of streams whose DATA was cut by capture loss. Their later
    /// frames are consumed (HEADERS still update HPACK) but not emitted.
    lost_streams: HashSet<(HTTP2Direction, u32)>,
    /// Set when a truncated record could not be realigned to a frame
    /// boundary; the caller then stops matching the connection.
    loss_unrecoverable: bool,
    confirmed: bool,
}

#[derive(Default)]
struct WebSocketState {
    connections: HashMap<String, WebSocketConnection>,
}

struct WebSocketConnection {
    path: String,
    headers: HashMap<String, String>,
    inflater: Decompress,
    handshake_capture_metadata: CaptureMetadataAccumulator,
}

impl Default for HTTP2State {
    fn default() -> Self {
        Self {
            request_decoder: HpackDecoder::new(),
            response_decoder: HpackDecoder::new(),
            request_remainder: Vec::new(),
            response_remainder: Vec::new(),
            request_metadata: FragmentBuffer::default(),
            response_metadata: FragmentBuffer::default(),
            streams: HashMap::new(),
            pending_headers: HashMap::new(),
            goaway_last_stream_id: None,
            request_skip: 0,
            response_skip: 0,
            lost_streams: HashSet::new(),
            loss_unrecoverable: false,
            confirmed: false,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum HTTPMessageType {
    Request,
    Response,
}

/// Parsed HTTP message
#[derive(Clone, Debug)]
pub struct HTTPMessage {
    pub message_type: HTTPMessageType,
    pub first_line: String,
    pub headers: HashMap<String, String>,
    pub body: Option<String>,
    pub raw_data: String,
    body_bytes: Option<Vec<u8>>,
    /// Set when the framing says this message carries no body at all: a HEAD
    /// request, or a 1xx/204/304 response. A `Content-Length` on such a
    /// message is what the peer would have sent, not bytes to wait for, so a
    /// reader must not read an absent body as a truncated one.
    pub bodyless: bool,
    // Request-specific fields
    pub method: Option<String>,
    pub path: Option<String>,
    pub protocol: Option<String>,
    // Response-specific fields
    pub status_code: Option<u16>,
    pub status_text: Option<String>,
}

impl Default for HTTPParser {
    fn default() -> Self {
        Self::new()
    }
}

impl HTTPParser {
    /// Create a new HTTPParser with default settings (raw data included)
    pub fn new() -> Self {
        HTTPParser {
            include_raw_data: true,
            registry: ConnectionRegistry::default(),
            http1: HashMap::new(),
            http2: HashMap::new(),
            websocket: WebSocketState::default(),
            quarantined: HashSet::new(),
            last_loss_count: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_correlation_v2(mut self, enabled: bool) -> Self {
        self.registry.set_connection_aware(enabled);
        self
    }

    /// Disable raw data inclusion
    pub fn disable_raw_data(mut self) -> Self {
        self.include_raw_data = false;
        self
    }

    /// Check if SSL data contains HTTP protocol data
    pub fn is_http_data(data: &str) -> bool {
        // Look for HTTP patterns
        let has_http_request = data.contains("HTTP/1.")
            && (data.contains("GET ")
                || data.contains("POST ")
                || data.contains("PUT ")
                || data.contains("DELETE ")
                || data.contains("HEAD ")
                || data.contains("OPTIONS ")
                || data.contains("PATCH "));

        let has_http_response = data.starts_with("HTTP/1.") || data.contains("\r\nHTTP/1.");

        // Look for common HTTP headers
        let has_http_headers = data.contains("Content-Type:")
            || data.contains("content-type:")
            || data.contains("Host:")
            || data.contains("host:")
            || data.contains("User-Agent:")
            || data.contains("user-agent:");

        has_http_request || has_http_response || has_http_headers
    }

    /// Parse HTTP message from accumulated data
    pub fn parse_http_message(data: &str) -> Option<HTTPMessage> {
        let lines: Vec<&str> = data.split("\r\n").collect();

        if lines.is_empty() {
            return None;
        }

        let first_line = lines[0];
        let mut headers = HashMap::new();
        let mut body_start = None;
        let mut message_type = HTTPMessageType::Request;
        let mut method = None;
        let mut path = None;
        let mut protocol = None;
        let mut status_code = None;
        let mut status_text = None;

        // Parse first line to determine message type
        if first_line.starts_with("HTTP/") {
            // Response
            message_type = HTTPMessageType::Response;
            let parts: Vec<&str> = first_line.splitn(3, ' ').collect();
            if parts.len() >= 2 {
                if let Ok(code) = parts[1].parse::<u16>() {
                    status_code = Some(code);
                }
                if parts.len() >= 3 {
                    status_text = Some(parts[2].to_string());
                }
                protocol = Some(parts[0].to_string());
            }
        } else {
            // Request
            let parts: Vec<&str> = first_line.splitn(3, ' ').collect();
            if parts.len() < 3
                || !matches!(
                    parts[0],
                    "GET" | "POST" | "PUT" | "DELETE" | "HEAD" | "OPTIONS" | "PATCH"
                )
                || !parts[2].starts_with("HTTP/")
            {
                return None;
            }
            method = Some(parts[0].to_string());
            path = Some(parts[1].to_string());
            protocol = Some(parts[2].to_string());
        }

        // Parse headers
        for (i, line) in lines.iter().enumerate().skip(1) {
            if line.is_empty() {
                body_start = Some(i + 1);
                break;
            }
            if let Some(colon_pos) = line.find(':') {
                let key = line[..colon_pos].trim().to_lowercase();
                let value = line[colon_pos + 1..].trim().to_string();
                headers.insert(key, value);
            }
        }

        // Extract body if present
        let body = if let Some(start) = body_start {
            if start < lines.len() {
                let body_lines: Vec<&str> = lines[start..].to_vec();
                let body_content = body_lines.join("\r\n");
                if !body_content.trim().is_empty() {
                    Some(body_content)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        Some(HTTPMessage {
            message_type,
            first_line: first_line.to_string(),
            headers,
            body,
            raw_data: data.to_string(),
            body_bytes: None,
            bodyless: false,
            method,
            path,
            protocol,
            status_code,
            status_text,
        })
    }

    /// Create HTTP event from parsed message
    fn create_http_event(
        tid: u64,
        parsed_message: HTTPMessage,
        original_event: &Event,
        include_raw_data: bool,
        connection: &ConnectionIdentity,
        http_exchange_id: Option<String>,
        correlation_method: Option<&str>,
        truncation: Option<Http1Truncation>,
    ) -> Event {
        let provisional = parsed_message.message_type == HTTPMessageType::Response
            && parsed_message
                .status_code
                .is_some_and(|code| code < 200 && code != 101);
        let message_type_str = match parsed_message.message_type {
            HTTPMessageType::Request => "request",
            HTTPMessageType::Response if provisional => "informational_response",
            HTTPMessageType::Response => "response",
        };

        // Determine content properties
        let content_length = parsed_message
            .headers
            .get("content-length")
            .and_then(|value| parse_http1_content_length_value(value).ok());
        let is_chunked = parsed_message
            .headers
            .get("transfer-encoding")
            .map(|v| v.to_lowercase().contains("chunked"))
            .unwrap_or(false);
        let has_body = parsed_message.body.is_some();
        let body_hex = parsed_message
            .body_bytes
            .as_ref()
            .map(hex::encode)
            .or_else(|| {
                parsed_message
                    .body
                    .as_deref()
                    .map(ssl_json_string_to_bytes)
                    .map(hex::encode)
            });

        // Calculate total size from parsed components
        let total_size = parsed_message.first_line.len() +
            parsed_message.headers.iter().map(|(k, v)| k.len() + v.len() + 4).sum::<usize>() + // +4 for ": \r\n"
            parsed_message.body.as_ref().map(|b| b.len()).unwrap_or(0) +
            4; // +4 for \r\n\r\n separator

        HTTPEvent {
            capture_metadata: {
                let mut metadata = CaptureMetadataAccumulator::default();
                metadata.observe_event(original_event);
                metadata.finish()
            },
            tid,
            connection_id: Some(connection.id.clone()),
            connection_generation: Some(connection.generation),
            stream_id: None,
            http_exchange_id,
            correlation_method: correlation_method.map(str::to_string),
            correlation_status: correlation_method.map(|_| {
                if connection.exact {
                    "exact"
                } else {
                    "inferred"
                }
                .to_string()
            }),
            confidence: correlation_method.map(|_| if connection.exact { 0.98 } else { 0.75 }),
            correlation_version: if connection.exact { 2 } else { 1 },
            completion_reason: (!provisional).then(|| {
                if truncation.is_some() {
                    "truncated".to_string()
                } else {
                    "done".to_string()
                }
            }),
            end_stream: !provisional,
            message_type: message_type_str.to_string(),
            first_line: parsed_message.first_line,
            method: parsed_message.method,
            path: parsed_message.path,
            protocol: parsed_message.protocol,
            status_code: parsed_message.status_code,
            status_text: parsed_message.status_text,
            headers: parsed_message.headers,
            body: parsed_message.body,
            body_hex,
            total_size,
            has_body,
            is_chunked,
            content_length,
            original_source: "ssl".to_string(),
            raw_data: include_raw_data.then_some(parsed_message.raw_data),
            body_truncated: truncation.is_some(),
            bodyless: parsed_message.bodyless,
            body_truncation_reason: truncation.map(|t| t.reason.to_string()),
            body_captured_bytes: truncation.map(|t| t.body_captured_bytes),
        }
        .to_event(original_event)
    }

    fn terminate_connection_state(
        &mut self,
        event: &Event,
        connection: &ConnectionIdentity,
        completion_reason: &str,
    ) -> Vec<Event> {
        self.quarantined.remove(&connection.id);
        let mut events = Vec::new();
        if let Some(mut state) = self.http1.remove(&connection.id) {
            if completion_reason == "closed"
                && state.response_sse.is_none()
                && !state.response_buffer.is_empty()
            {
                let head_request = state.pending.front().is_some_and(|(_, head)| *head);
                let completed = match scan_http1_message(
                    &state.response_buffer,
                    head_request,
                    true,
                ) {
                    Http1Scan::Complete {
                        message, consumed, ..
                    } => Some((message, consumed, None)),
                    Http1Scan::Incomplete if !head_request => {
                        parse_closed_chunked_response(&state.response_buffer)
                            .map(|message| {
                                (message, state.response_buffer.len(), Some(TRUNCATION_CLOSED_CHUNKED))
                            })
                            .or_else(|| {
                                closed_content_length_response(&state.response_buffer).map(
                                    |message| {
                                        (
                                            message,
                                            state.response_buffer.len(),
                                            Some(TRUNCATION_CLOSED_CONTENT_LENGTH),
                                        )
                                    },
                                )
                            })
                    }
                    _ => None,
                };
                if let Some((message, consumed, closed_truncation)) = completed {
                    let mut metadata = MessageMetadata::default();
                    state.response_metadata.consume(consumed, &mut metadata);
                    let mut original = event.clone();
                    original.data.as_object_mut().unwrap().extend(
                        serde_json::to_value(metadata.capture.finish())
                            .unwrap()
                            .as_object()
                            .unwrap()
                            .clone(),
                    );
                    let exchange = state.pending.pop_front().map(|(id, _)| id);
                    let method = exchange.as_ref().map(|_| "h1_connection_fifo");
                    let tid = event.data["tid"].as_u64().unwrap_or(0);
                    let body_captured_bytes = message.body_bytes.as_ref().map_or(0, Vec::len);
                    let mut response = Self::create_http_event(
                        tid,
                        *message,
                        &original,
                        self.include_raw_data,
                        connection,
                        exchange,
                        method,
                        None,
                    );
                    response.data["completion_reason"] = serde_json::json!("closed");
                    if let Some(reason) = closed_truncation {
                        response.data["end_stream"] = serde_json::json!(false);
                        response.data["body_truncated"] = serde_json::json!(true);
                        response.data["body_truncation_reason"] = serde_json::json!(reason);
                        response.data["body_captured_bytes"] =
                            serde_json::json!(body_captured_bytes);
                    }
                    events.push(response);
                    state.response_buffer.drain(..consumed);
                }
            }
            for (direction, buffer) in [
                ("request", &state.request_buffer),
                ("response", &state.response_buffer),
            ] {
                if !buffer.is_empty() {
                    events.push(http_partial_event(
                        event,
                        connection,
                        "HTTP/1.1",
                        direction,
                        completion_reason,
                        buffer,
                        self.include_raw_data,
                    ));
                }
            }
            let exchanges = state.pending.drain(..).collect::<Vec<_>>();
            for (exchange_id, _) in exchanges {
                events.push(http1_terminal_event(
                    event,
                    connection,
                    &exchange_id,
                    completion_reason,
                ));
            }
        }
        if let Some(state) = self.http2.remove(&connection.id) {
            for (direction, remainder) in [
                ("request", &state.request_remainder),
                ("response", &state.response_remainder),
            ] {
                if !remainder.is_empty() {
                    events.push(http_partial_event(
                        event,
                        connection,
                        "HTTP/2",
                        direction,
                        completion_reason,
                        remainder,
                        self.include_raw_data,
                    ));
                }
            }
            let stream_ids = state
                .streams
                .keys()
                .copied()
                .chain(
                    state
                        .pending_headers
                        .keys()
                        .map(|(_, stream_id)| *stream_id),
                )
                .collect::<BTreeSet<_>>();
            for stream_id in stream_ids {
                events.push(http2_terminal_event(
                    event,
                    connection,
                    stream_id,
                    completion_reason,
                ));
            }
        }
        self.websocket.connections.remove(&connection.id);
        events
    }

    /// Handle SSL events (HTTP request/response data)
    fn handle_ssl_event(&mut self, mut event: Event) -> Vec<Event> {
        let mut terminal_events = Vec::new();
        let loss_count = event
            .data
            .get("ringbuf_reserve_failures")
            .and_then(serde_json::Value::as_u64);
        let loss_changed = loss_count.is_some_and(|now| {
            self.last_loss_count
                .map_or(now > 0, |previous| now != previous)
        });
        if let Some(count) = loss_count {
            self.last_loss_count = Some(count);
        }
        if loss_changed {
            // This counter is tracer-wide: it cannot identify which connection
            // lost bytes. Stop matching all active connections until a new
            // connection lifetime is observed, rather than guessing FIFO/HPACK.
            for connection in self.registry.active_identities() {
                terminal_events.extend(self.terminate_connection_state(
                    &event,
                    &connection,
                    "capture_loss",
                ));
                self.quarantined.insert(connection.id);
            }
        }
        if event.data["function"] == "CAPTURE_LOSS" {
            terminal_events.push(event);
            return terminal_events;
        }
        if event
            .data
            .get("connection_closed")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            let closed = self.registry.close(&event);
            if let Some(connection) = closed {
                terminal_events.extend(self.terminate_connection_state(
                    &event,
                    &connection,
                    "closed",
                ));
                event.data["connection_id"] = serde_json::json!(connection.id);
                event.data["connection_generation"] = serde_json::json!(connection.generation);
                event.data["completion_reason"] = serde_json::json!("closed");
                terminal_events.push(event);
                return terminal_events;
            }
            terminal_events.push(event);
            return terminal_events;
        }

        let connection = self.registry.resolve(&event);
        terminal_events.extend(
            self.registry
                .take_retired()
                .into_iter()
                .flat_map(|(retired, reason)| {
                    self.terminate_connection_state(&event, &retired, reason)
                })
                .collect::<Vec<_>>(),
        );
        if self.quarantined.contains(&connection.id) {
            terminal_events.push(event);
            return terminal_events;
        }
        let ssl_data = &event.data;
        // A truncated TLS record lost its tail (or all of its payload when
        // userspace emits `data: null` with `truncated: true` / `bytes_lost`).
        // HTTP/1 and active HTTP/2 connections handle realignment themselves;
        // anything else (including WebSocket compression state) must stop
        // matching so lost bytes cannot desynchronize later frames.
        let capture_cut = ssl_data["truncated"] == true
            || ssl_data
                .get("bytes_lost")
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|n| n > 0);

        let data_bytes = match ssl_data.get("data").and_then(|v| v.as_str()) {
            Some(data_str) => ssl_data
                .get("data_hex")
                .and_then(|v| v.as_str())
                .and_then(|v| hex::decode(v).ok())
                .unwrap_or_else(|| ssl_json_string_to_bytes(data_str)),
            None if capture_cut => Vec::new(),
            None => {
                terminal_events.push(event);
                return terminal_events;
            }
        };

        let ws_active = self.websocket.connections.contains_key(&connection.id);
        // An HTTP/2 connection already being parsed handles a cut record
        // itself: a loss inside one DATA frame's payload can be skipped.
        if connection.exact
            && capture_cut
            && (ws_active
                || (!self.http1.contains_key(&connection.id)
                    && !self.http2.contains_key(&connection.id)
                    && !looks_like_http1_fragment(&data_bytes)))
        {
            terminal_events.extend(self.terminate_connection_state(
                &event,
                &connection,
                "capture_loss",
            ));
            self.quarantined.insert(connection.id.clone());
            terminal_events.push(event);
            return terminal_events;
        }
        if let Some(events) =
            self.websocket
                .handle_event(&connection.id, &event, &data_bytes, self.include_raw_data)
        {
            terminal_events.extend(events);
            return terminal_events;
        }

        let mut h2_active = self.http2.contains_key(&connection.id);
        if h2_active
            && self
                .http2
                .get(&connection.id)
                .is_some_and(|state| state.should_fallback_to_http1(&event, &data_bytes))
        {
            if let Some(tentative) = self.http2.remove(&connection.id) {
                let h1 = self.http1.entry(connection.id.clone()).or_default();
                h1.request_buffer
                    .extend_from_slice(&tentative.request_remainder);
                h1.request_metadata
                    .fragments
                    .extend(tentative.request_metadata.fragments);
                h2_active = false;
            }
        }

        let h1_blocks_h2 = self
            .http1
            .get(&connection.id)
            .is_some_and(|state| connection.exact || state.has_valid_http1_in_flight());
        if h2_active || (!h1_blocks_h2 && looks_like_http2_bytes(&data_bytes)) {
            if !h2_active && !connection.exact {
                self.http1.remove(&connection.id);
            }
            let state = self.http2.entry(connection.id.clone()).or_default();
            if let Some(events) =
                state.handle_event(&connection, &event, &data_bytes, self.include_raw_data)
            {
                let loss_unrecoverable = std::mem::take(&mut state.loss_unrecoverable);
                let unreliable = events
                    .iter()
                    .find_map(|output| {
                        output
                            .data
                            .get("completion_reason")
                            .and_then(serde_json::Value::as_str)
                            .filter(|reason| {
                                matches!(*reason, "protocol_error" | "truncated" | "evicted")
                            })
                    })
                    .map(str::to_string)
                    .or_else(|| loss_unrecoverable.then(|| "capture_loss".to_string()));
                terminal_events.extend(events);
                if loss_unrecoverable {
                    terminal_events.push(event.clone());
                }
                if let Some(reason) = unreliable {
                    terminal_events.extend(self.terminate_connection_state(
                        &event,
                        &connection,
                        &reason,
                    ));
                    if connection.exact {
                        self.quarantined.insert(connection.id.clone());
                    }
                }
                if !connection.exact && self.http2.len() > MAX_HTTP2_CONNECTIONS {
                    terminal_events.extend(self.terminate_connection_state(
                        &event,
                        &connection,
                        "evicted",
                    ));
                }
                return terminal_events;
            }
            if h2_active {
                terminal_events.extend(self.terminate_connection_state(
                    &event,
                    &connection,
                    "protocol_error",
                ));
                if connection.exact {
                    self.quarantined.insert(connection.id);
                }
                terminal_events.push(event);
                return terminal_events;
            }
        }

        let h1_active = self.http1.contains_key(&connection.id);
        if h1_active || looks_like_http1_fragment(&data_bytes) {
            let state = self.http1.entry(connection.id.clone()).or_default();
            if let Some(outcome) = state.handle_event(
                &connection,
                &event,
                &data_bytes,
                self.include_raw_data,
                &mut self.websocket,
            ) {
                let Http1Outcome {
                    mut events,
                    unreliable,
                } = outcome;
                let unreliable = unreliable.or_else(|| {
                    (state.pending.len() > MAX_HTTP1_PENDING_REQUESTS).then_some("truncated")
                });
                if let Some(reason) = unreliable {
                    events.extend(self.terminate_connection_state(&event, &connection, reason));
                    if connection.exact {
                        self.quarantined.insert(connection.id.clone());
                    }
                }
                if !connection.exact && self.http1.len() > MAX_HTTP1_CONNECTIONS {
                    events.extend(self.terminate_connection_state(&event, &connection, "evicted"));
                }
                terminal_events.extend(events);
                return terminal_events;
            }
        }

        // If not parseable as HTTP, pass through original event
        terminal_events.push(event);
        terminal_events
    }
}

/// Outcome of feeding one TLS record to an HTTP/1 connection.
#[derive(Default)]
struct Http1Outcome {
    events: Vec<Event>,
    /// Set when message framing can no longer be trusted. The caller retires
    /// this connection's parser state and, for an exact identity, stops
    /// matching until the connection lifetime ends.
    unreliable: Option<&'static str>,
}

/// Why an HTTP/1 message was emitted incomplete.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Http1Truncation {
    pub reason: &'static str,
    /// Body bytes retained after the header block.
    pub body_captured_bytes: usize,
}

const TRUNCATION_BODY_LIMIT: &str = "body_limit";
const TRUNCATION_CAPTURE: &str = "capture_truncated";
const TRUNCATION_CLOSED_CHUNKED: &str = "closed_before_last_chunk";
const TRUNCATION_CLOSED_CONTENT_LENGTH: &str = "closed_before_content_length";

impl HTTP1ConnectionState {
    fn has_valid_http1_in_flight(&self) -> bool {
        looks_like_http1_start(&self.request_buffer)
            || looks_like_http1_start(&self.response_buffer)
            || self.request_skip > 0
            || self.response_skip > 0
            || self.request_chunked_skip.is_some()
            || self.response_chunked_skip.is_some()
            || self.request_sse.is_some()
            || self.response_sse.is_some()
    }

    fn handle_event(
        &mut self,
        connection: &ConnectionIdentity,
        event: &Event,
        bytes: &[u8],
        include_raw_data: bool,
        websocket: &mut WebSocketState,
    ) -> Option<Http1Outcome> {
        let direction = direction_from_function(
            event
                .data
                .get("function")
                .and_then(|value| value.as_str())
                .unwrap_or(""),
        )?;
        let tid = event
            .data
            .get("tid")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        // A record flagged `truncated` lost its tail inside the capture;
        // `bytes_lost` says how many bytes.
        let bytes_lost = event
            .data
            .get("bytes_lost")
            .and_then(|value| value.as_u64())
            .map(|lost| lost as usize);
        let truncated = event
            .data
            .get("truncated")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
            || bytes_lost.is_some_and(|lost| lost > 0);
        let Self {
            request_buffer,
            response_buffer,
            request_metadata,
            response_metadata,
            request_skip,
            response_skip,
            request_chunked_skip,
            response_chunked_skip,
            pending,
            next_request_seq,
            request_sse,
            response_sse,
        } = self;
        let (buffer, metadata, skip, chunked_skip, sse) = match direction {
            HTTP2Direction::Request => (
                request_buffer,
                request_metadata,
                request_skip,
                request_chunked_skip,
                request_sse,
            ),
            HTTP2Direction::Response => (
                response_buffer,
                response_metadata,
                response_skip,
                response_chunked_skip,
                response_sse,
            ),
        };
        let mut outcome = Http1Outcome::default();

        // The rest of a body that was already emitted truncated is discarded
        // by exact length, which keeps the stream aligned for what follows.
        let mut bytes = bytes;
        if *skip > 0 {
            let discarded = (*skip).min(bytes.len());
            *skip -= discarded;
            bytes = &bytes[discarded..];
            if *skip > 0 {
                if truncated {
                    match bytes_lost {
                        Some(lost) if lost <= *skip => *skip -= lost,
                        _ => {
                            *skip = 0;
                            outcome.unreliable = Some("truncated");
                        }
                    }
                }
                return Some(outcome);
            }
        }
        // The rest of a chunked body that was already emitted truncated is
        // discarded by following its framing up to the end of the message.
        if let Some(state) = chunked_skip.as_mut() {
            match state.feed(bytes) {
                ChunkedSkipStep::Done(_) if truncated => {
                    // The message ended inside the kept bytes, so the lost
                    // bytes belong to whatever came after it.
                    *chunked_skip = None;
                    outcome.unreliable = Some("truncated");
                    return Some(outcome);
                }
                ChunkedSkipStep::Done(consumed) => {
                    *chunked_skip = None;
                    bytes = &bytes[consumed..];
                }
                ChunkedSkipStep::More => {
                    if truncated && !bytes_lost.is_some_and(|lost| state.lose(lost)) {
                        // The lost bytes may hold chunk framing.
                        *chunked_skip = None;
                        outcome.unreliable = Some("truncated");
                    }
                    return Some(outcome);
                }
                ChunkedSkipStep::Malformed => {
                    *chunked_skip = None;
                    outcome.unreliable = Some("protocol_error");
                    return Some(outcome);
                }
            }
        }

        // A recognizable new start resynchronizes an unframed/garbled buffer,
        // but never discard a valid incomplete Content-Length or chunked message
        // whose body fragment happens to begin with an HTTP-looking line.
        if sse.is_none()
            && looks_like_http1_start(bytes)
            && !buffer.is_empty()
            && !(looks_like_http1_start(buffer)
                && matches!(
                    http1_partial_framing(buffer),
                    PartialFraming::ContentLength { .. } | PartialFraming::Chunked { .. }
                ))
        {
            buffer.clear();
            metadata.fragments.clear();
        }
        buffer.extend_from_slice(bytes);
        metadata.push(bytes.len(), event);

        let flush_unframed = !connection.exact;
        loop {
            let head_request = pending.front().is_some_and(|(_, head)| *head);
            if connection.exact && !pending.is_empty() && !head_request {
                if sse.is_none()
                    && let Some((mut stream, consumed)) = start_http1_sse(buffer)
                {
                    metadata.consume(consumed, &mut stream.metadata);
                    buffer.drain(..consumed);
                    // Bind the response at its headers, even if the first body
                    // bytes arrive in a later TLS call (or never arrive).
                    outcome.events.push(stream.event(
                        event,
                        tid,
                        connection,
                        &pending.front().unwrap().0,
                        &[],
                        false,
                        include_raw_data,
                    ));
                    *sse = Some(stream);
                }
                if let Some(stream) = sse.as_mut() {
                    match drain_http1_sse(buffer, stream) {
                        Ok(Some((payload, consumed, ended))) => {
                            metadata.consume(consumed, &mut stream.metadata);
                            buffer.drain(..consumed);
                            // Framing alone (a size line or a CRLF) is not a
                            // body chunk.
                            if payload.is_empty() && !ended {
                                continue;
                            }
                            outcome.events.push(stream.event(
                                event,
                                tid,
                                connection,
                                &pending.front().unwrap().0,
                                &payload,
                                ended,
                                include_raw_data,
                            ));
                            if ended {
                                *sse = None;
                                pending.pop_front();
                            }
                            continue;
                        }
                        Ok(None) => break,
                        Err(()) => {
                            outcome.unreliable = Some("protocol_error");
                            return Some(outcome);
                        }
                    }
                }
            }
            match scan_http1_message(buffer, head_request, flush_unframed) {
                Http1Scan::Complete { framed: false, .. } if truncated => {
                    // A close-delimited body whose record was cut short is not
                    // a complete message; it is emitted as truncated below.
                    break;
                }
                Http1Scan::Complete { consumed, .. } if consumed > MAX_HTTP1_BUFFER_BYTES => {
                    // Complete, but over the size cap: keep the prefix and mark
                    // it, like a message that is still being received.
                    let retained = &buffer[..MAX_HTTP1_BUFFER_BYTES];
                    let truncated_message = truncated_http1_message(retained);
                    let message_event =
                        event_with_consumed_metadata(event, metadata, consumed, false);
                    if let Some((message, body_captured_bytes)) = truncated_message {
                        outcome.events.push(emit_http1_message(
                            tid,
                            message,
                            &message_event,
                            include_raw_data,
                            connection,
                            pending,
                            next_request_seq,
                            websocket,
                            Some(Http1Truncation {
                                reason: TRUNCATION_BODY_LIMIT,
                                body_captured_bytes,
                            }),
                        ));
                    }
                    buffer.drain(..consumed);
                }
                Http1Scan::Complete {
                    message, consumed, ..
                } => {
                    buffer.drain(..consumed);
                    let message_event =
                        event_with_consumed_metadata(event, metadata, consumed, false);
                    outcome.events.push(emit_http1_message(
                        tid,
                        *message,
                        &message_event,
                        include_raw_data,
                        connection,
                        pending,
                        next_request_seq,
                        websocket,
                        None,
                    ));
                }
                Http1Scan::Incomplete => break,
                Http1Scan::Malformed => {
                    buffer.clear();
                    metadata.fragments.clear();
                    outcome.unreliable = Some("protocol_error");
                    return Some(outcome);
                }
            }
        }

        let over_limit = buffer.len() > MAX_HTTP1_BUFFER_BYTES
            || metadata.fragments.len() >= MAX_BUFFERED_FRAGMENTS;
        let reason = if truncated {
            TRUNCATION_CAPTURE
        } else if over_limit {
            TRUNCATION_BODY_LIMIT
        } else {
            return Some(outcome);
        };

        if let Some(stream) = sse.as_mut() {
            // The response headers have already been consumed. Do not feed
            // its remaining body to the ordinary HTTP message scanner.
            metadata.consume(buffer.len(), &mut stream.metadata);
            if truncated && bytes.is_empty() {
                stream.metadata.capture.observe_event(event);
            }
            outcome.events.push(stream.event(
                event,
                tid,
                connection,
                &pending.front().unwrap().0,
                &[],
                false,
                include_raw_data,
            ));
            outcome.unreliable = Some("truncated");
            return Some(outcome);
        }

        // The rest of this message will never be seen. Emit what was
        // collected of it, with an explicit marker, instead of dropping it.
        if buffer.is_empty() {
            // The lost tail belongs to a message that was never visible, so
            // request/response pairing can no longer be trusted.
            if truncated && bytes_lost != Some(0) {
                outcome.unreliable = Some("truncated");
            }
            metadata.fragments.clear();
            return Some(outcome);
        }
        let framing = http1_partial_framing(buffer);
        let have = buffer.len();
        // A chunked body can still be followed to its end when nothing was
        // lost, or when the lost bytes fall inside one chunk's data: start
        // from the body bytes already buffered.
        let chunked_state = match framing {
            PartialFraming::Chunked { body_start } => {
                let mut state = ChunkedSkip::default();
                match state.feed(&buffer[body_start..]) {
                    ChunkedSkipStep::More
                        if !truncated || bytes_lost.is_some_and(|lost| state.lose(lost)) =>
                    {
                        Some(state)
                    }
                    ChunkedSkipStep::More => None,
                    // A complete message would have been scanned as one.
                    ChunkedSkipStep::Done(_) | ChunkedSkipStep::Malformed => None,
                }
            }
            _ => None,
        };
        let retained = &buffer[..have.min(MAX_HTTP1_BUFFER_BYTES)];
        if let Some((message, body_captured_bytes)) = truncated_http1_message(retained) {
            let message_event =
                event_with_consumed_metadata(event, metadata, have, truncated && bytes.is_empty());
            outcome.events.push(emit_http1_message(
                tid,
                message,
                &message_event,
                include_raw_data,
                connection,
                pending,
                next_request_seq,
                websocket,
                Some(Http1Truncation {
                    reason,
                    body_captured_bytes,
                }),
            ));
        }
        buffer.clear();
        metadata.fragments.clear();
        match framing {
            PartialFraming::ContentLength { total } => {
                let missing = total.saturating_sub(have);
                if !truncated {
                    // Nothing was lost: the remaining declared bytes are
                    // simply not kept.
                    *skip = missing;
                } else {
                    match bytes_lost {
                        Some(lost) if lost <= missing => *skip = missing - lost,
                        _ => outcome.unreliable = Some("truncated"),
                    }
                }
            }
            PartialFraming::Chunked { .. } if chunked_state.is_some() => {
                *chunked_skip = chunked_state;
            }
            PartialFraming::Chunked { .. } | PartialFraming::Unknown => {
                outcome.unreliable = Some("truncated")
            }
        }
        Some(outcome)
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_http1_message(
    tid: u64,
    message: HTTPMessage,
    message_event: &Event,
    include_raw_data: bool,
    connection: &ConnectionIdentity,
    pending: &mut VecDeque<(String, bool)>,
    next_request_seq: &mut u64,
    websocket: &mut WebSocketState,
    truncation: Option<Http1Truncation>,
) -> Event {
    let (exchange_id, method) = http1_route_message(
        &message,
        message_event,
        connection,
        pending,
        next_request_seq,
        websocket,
    );
    HTTPParser::create_http_event(
        tid,
        message,
        message_event,
        include_raw_data,
        connection,
        exchange_id,
        method,
        truncation,
    )
}

/// Merge the capture metadata of the fragments making up the first `consumed`
/// buffered bytes into a copy of `event`. When `observe_trigger_event` is true
/// (e.g. a zero-byte `data: null` truncated record), also observe `event` itself
/// so its capture loss fields are preserved.
fn event_with_consumed_metadata(
    event: &Event,
    metadata: &mut FragmentBuffer,
    consumed: usize,
    observe_trigger_event: bool,
) -> Event {
    let mut capture = MessageMetadata::default();
    metadata.consume(consumed, &mut capture);
    if observe_trigger_event {
        capture.capture.observe_event(event);
    }
    let mut message_event = event.clone();
    message_event.data.as_object_mut().unwrap().extend(
        serde_json::to_value(capture.capture.finish())
            .unwrap()
            .as_object()
            .unwrap()
            .clone(),
    );
    message_event
}

/// Assign the exchange for a message: a request opens a new exchange at the
/// back of the connection FIFO, a final response closes the front one, and an
/// informational response only refers to it.
fn http1_route_message(
    message: &HTTPMessage,
    message_event: &Event,
    connection: &ConnectionIdentity,
    pending: &mut VecDeque<(String, bool)>,
    next_request_seq: &mut u64,
    websocket: &mut WebSocketState,
) -> (Option<String>, Option<&'static str>) {
    let method = if connection.exact {
        "h1_connection_fifo"
    } else {
        "legacy_pid_tid_single"
    };
    match message.message_type {
        HTTPMessageType::Request => {
            *next_request_seq = next_request_seq.saturating_add(1);
            let exchange_id = format!("http-{}-h1-{}", connection.id, next_request_seq);
            pending.push_back((
                exchange_id.clone(),
                message.method.as_deref() == Some("HEAD"),
            ));
            websocket.observe_handshake(&connection.id, message_event, message);
            (Some(exchange_id), Some(method))
        }
        HTTPMessageType::Response => {
            let provisional = message
                .status_code
                .is_some_and(|code| code < 200 && code != 101);
            let exchange_id = if provisional {
                pending.front().map(|(id, _)| id.clone())
            } else {
                pending.pop_front().map(|(id, _)| id)
            };
            let method = exchange_id.as_ref().map(|_| method);
            (exchange_id, method)
        }
    }
}

impl HTTP1SseStream {
    #[allow(clippy::too_many_arguments)]
    fn event(
        &self,
        original: &Event,
        tid: u64,
        connection: &ConnectionIdentity,
        exchange: &str,
        payload: &[u8],
        ended: bool,
        include_raw_data: bool,
    ) -> Event {
        let mut source = original.clone();
        source.data = serde_json::to_value(self.metadata.capture.finish()).unwrap();
        let mut output = HTTPParser::create_http_event(
            tid,
            self.message.clone(),
            &source,
            include_raw_data,
            connection,
            Some(exchange.to_string()),
            Some("h1_connection_fifo"),
            None,
        );
        set_response_chunk(&mut output, payload, ended, include_raw_data);
        output
    }
}

/// An SSE response streamed as body chunks: uncompressed, or with one
/// content coding that `HTTPDecompressor` can decode incrementally.
fn is_streamed_sse(headers: &HashMap<String, String>) -> bool {
    headers.get("content-type").is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
    }) && headers.get("content-encoding").is_none_or(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "identity" | "gzip" | "x-gzip" | "deflate" | "br" | "zstd"
        )
    })
}

fn start_http1_sse(buffer: &[u8]) -> Option<(HTTP1SseStream, usize)> {
    let consumed = find_bytes(buffer, b"\r\n\r\n")? + 4;
    if consumed > MAX_HTTP1_BUFFER_BYTES {
        return None;
    }
    let mut message =
        HTTPParser::parse_http_message(&String::from_utf8_lossy(&buffer[..consumed]))?;
    if message.message_type != HTTPMessageType::Response
        || !message
            .status_code
            .is_some_and(|code| code >= 200 && code != 204 && code != 304)
        || !is_streamed_sse(&message.headers)
    {
        return None;
    }
    let remaining = match http1_content_length(&buffer[..consumed - 4]) {
        Http1ContentLength::Absent => None,
        Http1ContentLength::Valid(length) => Some(length),
        Http1ContentLength::Invalid => return None,
    };
    let chunked = http1_header_is_chunked(&buffer[..consumed - 4]);
    message.headers.remove("transfer-encoding");
    message.headers.remove("content-length");
    Some((
        HTTP1SseStream {
            message,
            chunked,
            remaining,
            chunk_left: 0,
            chunk_open: false,
            metadata: MessageMetadata::default(),
        },
        consumed,
    ))
}

// Return at most one transfer chunk, or the part of it that has arrived. The
// caller retains unconsumed framing and loops so a following keep-alive
// response in the same TLS record is not lost.
fn drain_http1_sse(
    buffer: &[u8],
    state: &mut HTTP1SseStream,
) -> Result<Option<(Vec<u8>, usize, bool)>, ()> {
    if state.chunked {
        // A chunk larger than what has arrived is drained as its data comes
        // in, so its size is not bounded by the HTTP/1 buffer.
        if state.chunk_left > 0 {
            let take = state.chunk_left.min(buffer.len());
            state.chunk_left -= take;
            return Ok((take > 0).then(|| (buffer[..take].to_vec(), take, false)));
        }
        let mut offset = 0;
        if state.chunk_open {
            match buffer.get(..2) {
                None => return Ok(None),
                Some(b"\r\n") => offset = 2,
                Some(_) => return Err(()),
            }
        }
        let Some(line_end) = find_crlf(buffer, offset) else {
            if offset > 0 {
                state.chunk_open = false;
                return Ok(Some((Vec::new(), offset, false)));
            }
            return Ok(None);
        };
        let size = parse_chunk_size(&buffer[offset..line_end]).ok_or(())?;
        if size == 0 {
            return match chunked_message_end(buffer, offset) {
                ChunkedEnd::Complete(end) => {
                    state.chunk_open = false;
                    Ok(Some((Vec::new(), end, true)))
                }
                ChunkedEnd::Incomplete if offset > 0 => {
                    state.chunk_open = false;
                    Ok(Some((Vec::new(), offset, false)))
                }
                ChunkedEnd::Incomplete => Ok(None),
                ChunkedEnd::Malformed => Err(()),
            };
        }
        let start = line_end + 2;
        let end = start.checked_add(size).ok_or(())?;
        let consumed = end.checked_add(2).ok_or(())?;
        if consumed > buffer.len() {
            // Drain the data that has arrived; the CRLF is checked later.
            let take = buffer.len().min(end) - start;
            state.chunk_left = size - take;
            state.chunk_open = true;
            return Ok(Some((
                buffer[start..start + take].to_vec(),
                start + take,
                false,
            )));
        }
        if &buffer[end..consumed] != b"\r\n" {
            return Err(());
        }
        state.chunk_open = false;
        Ok(Some((buffer[start..end].to_vec(), consumed, false)))
    } else {
        let take = state.remaining.unwrap_or(buffer.len()).min(buffer.len());
        let ended = if let Some(remaining) = state.remaining.as_mut() {
            *remaining -= take;
            *remaining == 0
        } else {
            false
        };
        Ok((take > 0 || ended).then(|| (buffer[..take].to_vec(), take, ended)))
    }
}

fn set_response_chunk(event: &mut Event, payload: &[u8], end_stream: bool, include_raw_data: bool) {
    use serde_json::json;
    event.data["message_type"] = json!("response_chunk");
    event.data["body"] = json!(String::from_utf8_lossy(payload));
    event.data["body_hex"] = json!(hex::encode(payload));
    event.data["has_body"] = json!(!payload.is_empty());
    event.data["content_length"] = json!(payload.len());
    event.data["total_size"] = json!(payload.len());
    event.data["end_stream"] = json!(end_stream);
    event.data["completion_reason"] = json!(end_stream.then_some("done"));
    event.data["raw_data"] = json!(include_raw_data.then(|| String::from_utf8_lossy(payload)));
    // The entire HTTP response's provenance so far, not an additive chunk sum.
    event.data["capture_metadata_scope"] = json!("http_message");
}

enum Http1Scan {
    Complete {
        message: Box<HTTPMessage>,
        consumed: usize,
        /// False for a close-delimited response, whose end is only known
        /// because no more bytes arrived, so it may be cut short.
        framed: bool,
    },
    Incomplete,
    Malformed,
}

/// Scan one HTTP/1 message at the front of `buf`.
///
/// `Complete` returns the exact byte boundary of the message so a pipelined
/// next message can be scanned right after it. `Incomplete` means more bytes
/// are required. `Malformed` means the framing is broken (conflicting or
/// invalid Content-Length, bad chunking, a start line of the wrong direction)
/// and the pending state must be dropped. A response without Content-Length or
/// chunked framing is close-delimited: it completes only when `flush_unframed`
/// says the buffered bytes are its body (connection closed, or no lifecycle
/// information exists for this connection).
fn scan_http1_message(buf: &[u8], head_request: bool, flush_unframed: bool) -> Http1Scan {
    // A record boundary may leave empty lines in front of the message start.
    let lead = buf
        .iter()
        .take_while(|byte| **byte == b'\r' || **byte == b'\n')
        .count();
    let buf = &buf[lead..];
    let Some(pos) = find_bytes(buf, b"\r\n\r\n") else {
        return Http1Scan::Incomplete;
    };
    let header_end = pos + 4;
    let headers = &buf[..pos];
    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let first_line = header_text.split("\r\n").next().unwrap_or("");
    // The start line, not the TLS direction, says what the message is: a
    // captured server sees requests on its read side.
    let is_response = first_line.starts_with("HTTP/");
    let status_code = first_line
        .strip_prefix("HTTP/")
        .and_then(|_| first_line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok());
    let no_body = is_response
        && (head_request
            || status_code.is_some_and(|code| code < 200 || code == 204 || code == 304));
    let content_length = match http1_content_length(headers) {
        Http1ContentLength::Absent => None,
        Http1ContentLength::Valid(value) => Some(value),
        Http1ContentLength::Invalid => return Http1Scan::Malformed,
    };
    let chunked = http1_header_is_chunked(headers);
    let mut framed = true;
    let body_end = if no_body {
        header_end
    } else if chunked {
        match chunked_message_end(buf, header_end) {
            ChunkedEnd::Complete(end) => end,
            ChunkedEnd::Incomplete => return Http1Scan::Incomplete,
            ChunkedEnd::Malformed => return Http1Scan::Malformed,
        }
    } else if let Some(content_length) = content_length {
        let Some(need) = header_end.checked_add(content_length) else {
            return Http1Scan::Malformed;
        };
        if buf.len() < need {
            return Http1Scan::Incomplete;
        }
        need
    } else if !is_response {
        // Requests carry no body without Content-Length or chunked framing.
        header_end
    } else if flush_unframed {
        framed = false;
        buf.len()
    } else {
        return Http1Scan::Incomplete;
    };

    let text = String::from_utf8_lossy(&buf[..body_end]).to_string();
    let Some(mut message) = HTTPParser::parse_http_message(&text) else {
        return Http1Scan::Malformed;
    };
    let body = if chunked && !no_body {
        decode_chunked_body(&buf[header_end..body_end]).unwrap_or_default()
    } else {
        buf[header_end..body_end].to_vec()
    };
    message.body = body_string(&body);
    message.body_bytes = (!body.is_empty()).then_some(body);
    // `no_body` is what the framing decided, before any body was looked for.
    // A HEAD request declares no body either, on the request side.
    message.bodyless = no_body || message.method.as_deref() == Some("HEAD");
    if chunked {
        // The HTTP parser has already removed transfer framing. Downstream
        // decompressors/SSE parsers must not dechunk the body a second time.
        message.headers.remove("transfer-encoding");
        message.headers.remove("content-length");
    }
    Http1Scan::Complete {
        message: Box::new(message),
        consumed: body_end + lead,
        framed,
    }
}

/// What is known about the length of an incomplete message.
enum PartialFraming {
    /// Content-Length framing: the whole message is `total` bytes from the
    /// start of the buffer.
    ContentLength { total: usize },
    /// Chunked framing: the body starts at `body_start` in the buffer.
    Chunked { body_start: usize },
    /// Close-delimited, or headers not yet complete.
    Unknown,
}

fn http1_partial_framing(buf: &[u8]) -> PartialFraming {
    let lead = buf
        .iter()
        .take_while(|byte| **byte == b'\r' || **byte == b'\n')
        .count();
    let rest = &buf[lead..];
    let Some(pos) = find_bytes(rest, b"\r\n\r\n") else {
        return PartialFraming::Unknown;
    };
    let headers = &rest[..pos];
    if http1_header_is_chunked(headers) {
        return PartialFraming::Chunked {
            body_start: lead + pos + 4,
        };
    }
    match http1_content_length(headers) {
        Http1ContentLength::Valid(length) => lead
            .checked_add(pos + 4)
            .and_then(|start| start.checked_add(length))
            .map_or(PartialFraming::Unknown, |total| {
                PartialFraming::ContentLength { total }
            }),
        _ => PartialFraming::Unknown,
    }
}

/// The message at the front of `buf` as far as it was seen: start line,
/// parsed headers and the exact body bytes that follow them. Returns the
/// number of body bytes retained.
fn truncated_http1_message(buf: &[u8]) -> Option<(HTTPMessage, usize)> {
    let lead = buf
        .iter()
        .take_while(|byte| **byte == b'\r' || **byte == b'\n')
        .count();
    let buf = &buf[lead..];
    let mut message = HTTPParser::parse_http_message(&String::from_utf8_lossy(buf))?;
    // A cut-off start line ("HTTP/1.", "HTTP/1.1 2") says nothing useful.
    if message.message_type == HTTPMessageType::Response && message.status_code.is_none() {
        return None;
    }
    let body = find_bytes(buf, b"\r\n\r\n")
        .map(|pos| buf[pos + 4..].to_vec())
        .unwrap_or_default();
    message.body = body_string(&body);
    let captured = body.len();
    message.body_bytes = (!body.is_empty()).then_some(body);
    Some((message, captured))
}

/// Recover a chunked response on close only if every observed nonzero chunk is
/// complete and the capture stops exactly at a chunk boundary. Do not claim a
/// complete HTTP response: the terminating zero chunk was never observed.
fn parse_closed_chunked_response(buf: &[u8]) -> Option<Box<HTTPMessage>> {
    let lead = buf
        .iter()
        .take_while(|byte| **byte == b'\r' || **byte == b'\n')
        .count();
    let bytes = &buf[lead..];
    let header_end = find_bytes(bytes, b"\r\n\r\n")?.checked_add(4)?;
    if !bytes.starts_with(b"HTTP/")
        || !http1_header_is_chunked(&bytes[..header_end - 4])
    {
        return None;
    }

    let mut cursor = header_end;
    let mut saw_chunk = false;
    while cursor < bytes.len() {
        let size_pos = find_crlf(bytes, cursor)?;
        let size = parse_chunk_size(&bytes[cursor..size_pos])?;
        // An unfinished zero chunk/trailer is not a clean nonterminal boundary.
        if size == 0 {
            return None;
        }
        let data_start = size_pos.checked_add(2)?;
        let data_end = data_start.checked_add(size)?;
        let next = data_end.checked_add(2)?;
        if bytes.get(data_end..next)? != b"\r\n" {
            return None;
        }
        cursor = next;
        saw_chunk = true;
    }
    if !saw_chunk || cursor != bytes.len() {
        return None;
    }

    // Use the existing strict scanner/dechunker, but do not represent the
    // synthetic framing as an observed zero chunk in the emitted event.
    let mut terminated = buf.to_vec();
    terminated.extend_from_slice(b"0\r\n\r\n");
    let Http1Scan::Complete {
        message, consumed, ..
    } = scan_http1_message(&terminated, false, false) else {
        return None;
    };
    (consumed == terminated.len()).then_some(message)
}

/// Recover a Content-Length response whose connection closed before its body
/// was complete. Only a response with a whole head qualifies: its status and
/// headers were observed, and the body is reported as the bytes seen so far.
fn closed_content_length_response(buf: &[u8]) -> Option<Box<HTTPMessage>> {
    let lead = buf
        .iter()
        .take_while(|byte| **byte == b'\r' || **byte == b'\n')
        .count();
    if !buf[lead..].starts_with(b"HTTP/") {
        return None;
    }
    let PartialFraming::ContentLength { total } = http1_partial_framing(buf) else {
        return None;
    };
    if buf.len() >= total {
        return None;
    }
    let (message, _) = truncated_http1_message(buf)?;
    Some(Box::new(message))
}

fn decode_chunked_body(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::new();
    let mut offset = 0usize;
    loop {
        let line_end = find_bytes(&bytes[offset..], b"\r\n")? + offset;
        let size_text = std::str::from_utf8(&bytes[offset..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        offset = line_end + 2;
        if size == 0 {
            return Some(decoded);
        }
        let data_end = offset.checked_add(size)?;
        decoded.extend_from_slice(bytes.get(offset..data_end)?);
        if bytes.get(data_end..data_end.checked_add(2)?)? != b"\r\n" {
            return None;
        }
        offset = data_end + 2;
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn looks_like_http1_start(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    // Resynchronization is only safe at byte offset zero. Leading CR/LF may
    // finish framing buffered from the prior record (for example, the final
    // empty line after a zero chunk) and must be appended before scanning.
    let first = text.split(['\r', '\n']).next().unwrap_or("");
    if first.starts_with("HTTP/1.") {
        return true;
    }
    let parts: Vec<&str> = first.splitn(3, ' ').collect();
    parts.len() >= 3
        && matches!(
            parts[0],
            "GET" | "POST" | "PUT" | "DELETE" | "HEAD" | "OPTIONS" | "PATCH"
        )
        && parts[2].starts_with("HTTP/1.")
}

/// Longest chunk-size or trailer line accepted while following the framing
/// of a body that is not kept.
const MAX_CHUNKED_SKIP_LINE_BYTES: usize = 64 * 1024;

/// Follows the chunked framing of a message across TLS records without
/// keeping its body, so the stream stays aligned for the next message.
#[derive(Default)]
struct ChunkedSkip {
    /// The chunk-size or trailer line read so far.
    line: Vec<u8>,
    /// Chunk data bytes still to discard.
    data: usize,
    /// The chunk data has been discarded; its CRLF comes next.
    after_data: bool,
    /// The zero chunk has been seen; trailer lines up to an empty one follow.
    in_trailers: bool,
}

enum ChunkedSkipStep {
    /// The message ends after this many bytes of the input.
    Done(usize),
    More,
    Malformed,
}

impl ChunkedSkip {
    fn feed(&mut self, bytes: &[u8]) -> ChunkedSkipStep {
        let mut cursor = 0;
        while cursor < bytes.len() {
            if self.data > 0 {
                let discarded = self.data.min(bytes.len() - cursor);
                self.data -= discarded;
                cursor += discarded;
                continue;
            }
            let byte = bytes[cursor];
            cursor += 1;
            if byte != b'\n' {
                if self.line.len() >= MAX_CHUNKED_SKIP_LINE_BYTES {
                    return ChunkedSkipStep::Malformed;
                }
                self.line.push(byte);
                continue;
            }
            let Some(line) = self.line.strip_suffix(b"\r") else {
                return ChunkedSkipStep::Malformed;
            };
            if self.after_data {
                if !line.is_empty() {
                    return ChunkedSkipStep::Malformed;
                }
                self.after_data = false;
            } else if self.in_trailers {
                if line.is_empty() {
                    return ChunkedSkipStep::Done(cursor);
                }
            } else {
                match parse_chunk_size(line) {
                    Some(0) => self.in_trailers = true,
                    Some(size) => {
                        self.data = size;
                        self.after_data = true;
                    }
                    None => return ChunkedSkipStep::Malformed,
                }
            }
            self.line.clear();
        }
        ChunkedSkipStep::More
    }

    /// Accounts for `lost` bytes that followed the bytes fed so far and were
    /// never seen. That only keeps the framing aligned when they all fall
    /// inside the current chunk's data; otherwise they may have held a
    /// chunk-size line, and this returns false.
    fn lose(&mut self, lost: usize) -> bool {
        if lost == 0 {
            return true;
        }
        if lost > self.data {
            return false;
        }
        self.data -= lost;
        true
    }
}

enum ChunkedEnd {
    Complete(usize),
    Incomplete,
    Malformed,
}

/// Walk the chunked framing from `start` through the zero chunk and its
/// trailer block. Returns the exact end of the message, or signals that more
/// bytes are needed, or that the framing is malformed.
fn chunked_message_end(buf: &[u8], start: usize) -> ChunkedEnd {
    let mut cursor = start;
    loop {
        let Some(size_pos) = find_crlf(buf, cursor) else {
            return ChunkedEnd::Incomplete;
        };
        let Some(size) = parse_chunk_size(&buf[cursor..size_pos]) else {
            return ChunkedEnd::Malformed;
        };
        let Some(data_start) = size_pos.checked_add(2) else {
            return ChunkedEnd::Malformed;
        };
        if size == 0 {
            // A zero chunk is followed by zero or more trailer field lines and
            // one final empty line. Do not stop after the first trailer.
            let mut trailer_start = data_start;
            loop {
                let Some(line_end) = find_crlf(buf, trailer_start) else {
                    return ChunkedEnd::Incomplete;
                };
                let Some(next) = line_end.checked_add(2) else {
                    return ChunkedEnd::Malformed;
                };
                if line_end == trailer_start {
                    return ChunkedEnd::Complete(next);
                }
                trailer_start = next;
            }
        }
        let Some(data_end) = data_start.checked_add(size) else {
            return ChunkedEnd::Malformed;
        };
        let Some(next) = data_end.checked_add(2) else {
            return ChunkedEnd::Malformed;
        };
        if buf.len() < next {
            return ChunkedEnd::Incomplete;
        }
        if &buf[data_end..next] != b"\r\n" {
            return ChunkedEnd::Malformed;
        }
        cursor = next;
    }
}

fn find_crlf(buf: &[u8], from: usize) -> Option<usize> {
    buf.get(from..)?
        .windows(2)
        .position(|window| window == b"\r\n")
        .map(|pos| from + pos)
}

fn parse_chunk_size(line: &[u8]) -> Option<usize> {
    let end = line
        .iter()
        .position(|&byte| byte == b';')
        .unwrap_or(line.len());
    let size = std::str::from_utf8(&line[..end]).ok()?;
    if size.is_empty() {
        return None;
    }
    usize::from_str_radix(size, 16).ok()
}

enum Http1ContentLength {
    Absent,
    Valid(usize),
    Invalid,
}

fn http1_content_length(headers: &[u8]) -> Http1ContentLength {
    let text = String::from_utf8_lossy(headers);
    let mut found = None;
    for line in text.split("\r\n") {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.eq_ignore_ascii_case("content-length") {
            // RFC 9110 permits recipients to combine identical duplicate
            // values into a comma-separated field. Any empty, non-decimal,
            // overflowing, or conflicting value is invalid framing.
            let Ok(value) = parse_http1_content_length_value(value) else {
                return Http1ContentLength::Invalid;
            };
            match found {
                Some(previous) if previous != value => {
                    return Http1ContentLength::Invalid;
                }
                Some(_) => {}
                None => found = Some(value),
            }
        }
    }
    match found {
        Some(value) => Http1ContentLength::Valid(value),
        None => Http1ContentLength::Absent,
    }
}

fn parse_http1_content_length_value(values: &str) -> Result<usize, ()> {
    let mut found = None;
    for value in values.split(',') {
        let value = value.trim();
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(());
        }
        let value = value.parse::<usize>().map_err(|_| ())?;
        match found {
            Some(previous) if previous != value => return Err(()),
            Some(_) => {}
            None => found = Some(value),
        }
    }
    found.ok_or(())
}

fn http1_header_is_chunked(headers: &[u8]) -> bool {
    let text = String::from_utf8_lossy(headers);
    text.split("\r\n").any(|line| {
        line.split_once(':')
            .map(|(key, value)| {
                key.eq_ignore_ascii_case("transfer-encoding")
                    && value.to_ascii_lowercase().contains("chunked")
            })
            .unwrap_or(false)
    })
}

fn looks_like_http1_fragment(bytes: &[u8]) -> bool {
    bytes.first().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.iter().take(32).all(|byte| {
            byte.is_ascii() && (!byte.is_ascii_control() || matches!(byte, b'\r' | b'\n' | b'\t'))
        })
}

const HTTP2_CLIENT_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

fn looks_like_http2_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(HTTP2_CLIENT_PREFACE)
        || (!bytes.is_empty()
            && bytes.len() < HTTP2_CLIENT_PREFACE.len()
            && HTTP2_CLIENT_PREFACE.starts_with(bytes))
        || (bytes.len() >= 9
            && bytes[3] <= 0x9
            && (((bytes[0] as usize) << 16) | ((bytes[1] as usize) << 8) | bytes[2] as usize)
                <= bytes.len().saturating_sub(9))
}

fn correlation_diagnostic_event(
    original_event: &Event,
    connection: &ConnectionIdentity,
    completion_reason: &str,
    reason: &str,
) -> Event {
    Event::new_with_timestamp(
        original_event.timestamp,
        "http_correlation".to_string(),
        connection.pid,
        connection.comm.clone(),
        serde_json::json!({
            "connection_id": connection.id,
            "connection_generation": connection.generation,
            "correlation_status": "unlinked",
            "correlation_version": if connection.exact { 2 } else { 1 },
            "completion_reason": completion_reason,
            "reason": reason,
        }),
    )
}

fn http_partial_event(
    original_event: &Event,
    connection: &ConnectionIdentity,
    protocol: &str,
    direction: &str,
    termination_reason: &str,
    buffered: &[u8],
    include_raw_data: bool,
) -> Event {
    Event::new_with_timestamp(
        original_event.timestamp,
        "http_correlation".to_string(),
        connection.pid,
        connection.comm.clone(),
        serde_json::json!({
            "connection_id": connection.id,
            "connection_generation": connection.generation,
            "protocol": protocol,
            "direction": direction,
            "correlation_status": "unlinked",
            "correlation_version": if connection.exact { 2 } else { 1 },
            "completion_reason": "partial",
            "termination_reason": termination_reason,
            "buffered_bytes": buffered.len(),
            "raw_data": include_raw_data.then(|| String::from_utf8_lossy(buffered).to_string()),
            "raw_data_hex": include_raw_data.then(|| hex::encode(buffered)),
        }),
    )
}

fn http1_terminal_event(
    original_event: &Event,
    connection: &ConnectionIdentity,
    exchange_id: &str,
    completion_reason: &str,
) -> Event {
    Event::new_with_timestamp(
        original_event.timestamp,
        "http_correlation".to_string(),
        connection.pid,
        connection.comm.clone(),
        serde_json::json!({
            "connection_id": connection.id,
            "connection_generation": connection.generation,
            "http_exchange_id": exchange_id,
            "correlation_method": if connection.exact { "h1_connection_fifo" } else { "legacy_pid_tid_single" },
            "correlation_status": "unlinked",
            "confidence": if connection.exact { 0.98 } else { 0.75 },
            "correlation_version": if connection.exact { 2 } else { 1 },
            "completion_reason": completion_reason,
        }),
    )
}

impl WebSocketState {
    fn observe_handshake(&mut self, connection_id: &str, event: &Event, message: &HTTPMessage) {
        if message.message_type != HTTPMessageType::Request
            || !message
                .headers
                .get("upgrade")
                .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        {
            return;
        }
        let Some(path) = message.path.as_ref() else {
            return;
        };
        if !path.contains("/v1/responses") && !path.contains("/codex/responses") {
            return;
        }
        self.connections.insert(
            connection_id.to_string(),
            WebSocketConnection {
                path: path.clone(),
                headers: message.headers.clone(),
                inflater: Decompress::new(false),
                handshake_capture_metadata: {
                    let mut metadata = CaptureMetadataAccumulator::default();
                    metadata.observe_event(event);
                    metadata
                },
            },
        );
    }

    fn handle_event(
        &mut self,
        connection_id: &str,
        event: &Event,
        bytes: &[u8],
        include_raw_data: bool,
    ) -> Option<Vec<Event>> {
        let connection = self.connections.get_mut(connection_id)?;
        let (compressed, mut payload) = parse_masked_websocket_frame(bytes)?;
        if compressed {
            payload.extend_from_slice(&[0, 0, 0xff, 0xff]);
            let mut decoded = Vec::with_capacity(MAX_HTTP_BODY_BYTES);
            let input_before = connection.inflater.total_in();
            connection
                .inflater
                .decompress_vec(&payload, &mut decoded, FlushDecompress::Sync)
                .ok()?;
            if connection.inflater.total_in() - input_before != payload.len() as u64 {
                return None;
            }
            payload = decoded;
        }
        let body = String::from_utf8(payload).ok()?;
        let json: serde_json::Value = serde_json::from_str(&body).ok()?;
        if json.get("type").and_then(|v| v.as_str()) != Some("response.create") {
            return None;
        }
        Some(vec![create_websocket_request_event(
            event,
            connection_id,
            &connection.path,
            &connection.headers,
            &connection.handshake_capture_metadata,
            body,
            include_raw_data,
        )])
    }
}

fn parse_masked_websocket_frame(bytes: &[u8]) -> Option<(bool, Vec<u8>)> {
    if bytes.len() < 2
        || bytes[0] & 0x80 == 0
        || bytes[0] & 0x30 != 0
        || !matches!(bytes[0] & 0x0f, 1 | 2)
        || bytes[1] & 0x80 == 0
    {
        return None;
    }
    let mut offset = 2;
    let mut payload_len = (bytes[1] & 0x7f) as usize;
    if payload_len == 126 {
        payload_len = usize::from(u16::from_be_bytes(
            bytes.get(offset..offset + 2)?.try_into().ok()?,
        ));
        offset += 2;
    } else if payload_len == 127 {
        payload_len = usize::try_from(u64::from_be_bytes(
            bytes.get(offset..offset + 8)?.try_into().ok()?,
        ))
        .ok()?;
        offset += 8;
    }
    let mask: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;
    offset += 4;
    let payload = bytes.get(offset..offset.checked_add(payload_len)?)?;
    if offset + payload_len != bytes.len() {
        return None;
    }
    Some((
        bytes[0] & 0x40 != 0,
        payload
            .iter()
            .enumerate()
            .map(|(i, byte)| byte ^ mask[i % 4])
            .collect(),
    ))
}

fn create_websocket_request_event(
    original_event: &Event,
    connection_id: &str,
    path: &str,
    headers: &HashMap<String, String>,
    handshake_capture_metadata: &CaptureMetadataAccumulator,
    body: String,
    include_raw_data: bool,
) -> Event {
    let tid = original_event
        .data
        .get("tid")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let mut capture_metadata = handshake_capture_metadata.clone();
    capture_metadata.observe_event(original_event);
    HTTPEvent {
        capture_metadata: capture_metadata.finish(),
        tid,
        connection_id: Some(connection_id.to_string()),
        connection_generation: None,
        stream_id: None,
        http_exchange_id: None,
        correlation_method: None,
        correlation_status: None,
        confidence: None,
        correlation_version: 1,
        completion_reason: Some("done".to_string()),
        end_stream: true,
        message_type: "request".to_string(),
        first_line: format!("POST {path} WebSocket"),
        method: Some("POST".to_string()),
        path: Some(path.to_string()),
        protocol: Some("WebSocket".to_string()),
        status_code: None,
        status_text: None,
        headers: headers.clone(),
        content_length: Some(body.len()),
        has_body: true,
        is_chunked: false,
        body_hex: Some(hex::encode(body.as_bytes())),
        total_size: headers_size(headers) + body.len(),
        original_source: "ssl.websocket".to_string(),
        raw_data: include_raw_data.then(|| body.clone()),
        body: Some(body),
        body_truncated: false,
        bodyless: false,
        body_truncation_reason: None,
        body_captured_bytes: None,
    }
    .to_event(original_event)
}

impl HTTP2State {
    fn should_fallback_to_http1(&self, event: &Event, bytes: &[u8]) -> bool {
        if self.confirmed
            || !self.streams.is_empty()
            || !self.pending_headers.is_empty()
            || !self.response_remainder.is_empty()
            || self.request_remainder.is_empty()
            || self.request_remainder.len() >= HTTP2_CLIENT_PREFACE.len()
            || !HTTP2_CLIENT_PREFACE.starts_with(&self.request_remainder)
        {
            return false;
        }
        let direction = direction_from_function(
            event
                .data
                .get("function")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        );
        if direction != Some(HTTP2Direction::Request) {
            return false;
        }
        let mut combined = Vec::with_capacity(self.request_remainder.len() + bytes.len());
        combined.extend_from_slice(&self.request_remainder);
        combined.extend_from_slice(bytes);
        !(combined.starts_with(HTTP2_CLIENT_PREFACE)
            || (combined.len() < HTTP2_CLIENT_PREFACE.len()
                && HTTP2_CLIENT_PREFACE.starts_with(&combined)))
    }

    fn handle_event(
        &mut self,
        connection: &ConnectionIdentity,
        original_event: &Event,
        bytes: &[u8],
        include_raw_data: bool,
    ) -> Option<Vec<Event>> {
        let tid = original_event
            .data
            .get("tid")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let direction = direction_from_function(
            original_event
                .data
                .get("function")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        )?;
        // A record cut inside the capture; only known lengths can realign.
        let lost = connection
            .exact
            .then(|| {
                let bytes_lost = original_event
                    .data
                    .get("bytes_lost")
                    .and_then(serde_json::Value::as_u64);
                let truncated = original_event.data["truncated"] == true
                    || bytes_lost.is_some_and(|lost| lost > 0);
                truncated.then_some(bytes_lost.map(|lost| lost as usize))
            })
            .flatten();
        let mut bytes = bytes;
        let skip = match direction {
            HTTP2Direction::Request => &mut self.request_skip,
            HTTP2Direction::Response => &mut self.response_skip,
        };
        if *skip > 0 {
            let discarded = (*skip).min(bytes.len());
            *skip -= discarded;
            bytes = &bytes[discarded..];
            if *skip > 0 {
                match lost {
                    None => {}
                    Some(Some(lost)) if lost <= *skip => *skip -= lost,
                    Some(_) => {
                        *skip = 0;
                        self.loss_unrecoverable = true;
                    }
                }
                return Some(Vec::new());
            }
        }
        let remainder_len = match direction {
            HTTP2Direction::Request => self.request_remainder.len(),
            HTTP2Direction::Response => self.response_remainder.len(),
        };
        let fragments = match direction {
            HTTP2Direction::Request => self.request_metadata.fragments.len(),
            HTTP2Direction::Response => self.response_metadata.fragments.len(),
        };
        if remainder_len.saturating_add(bytes.len()) > MAX_HTTP2_FRAME_BUFFER_BYTES
            || fragments >= MAX_BUFFERED_FRAGMENTS
        {
            match direction {
                HTTP2Direction::Request => self.request_remainder.clear(),
                HTTP2Direction::Response => self.response_remainder.clear(),
            }
            return Some(vec![correlation_diagnostic_event(
                original_event,
                connection,
                "truncated",
                "http2_frame_buffer_limit",
            )]);
        }
        let mut buffered = match direction {
            HTTP2Direction::Request => std::mem::take(&mut self.request_remainder),
            HTTP2Direction::Response => std::mem::take(&mut self.response_remainder),
        };
        buffered.extend_from_slice(bytes);
        let (frames, consumed) = parse_http2_frame_prefix(&buffered)?;
        let mut remainder = buffered[consumed..].to_vec();
        // The lost bytes followed the kept ones. They can be skipped only
        // when they all fall inside the payload of the DATA frame the kept
        // bytes end in: no frame header and no HPACK block is among them.
        let mut cut_stream = None;
        let mut cut_len = 0;
        if let Some(lost) = lost.filter(|lost| *lost != Some(0)) {
            match lost.and_then(|lost| data_frame_loss(&remainder, lost)) {
                Some((stream_id, ends_stream, rest)) => {
                    match direction {
                        HTTP2Direction::Request => self.request_skip = rest,
                        HTTP2Direction::Response => self.response_skip = rest,
                    }
                    cut_len = remainder.len();
                    remainder.clear();
                    cut_stream = Some((stream_id, ends_stream));
                }
                None => {
                    match direction {
                        HTTP2Direction::Request => self.request_remainder.clear(),
                        HTTP2Direction::Response => self.response_remainder.clear(),
                    }
                    self.loss_unrecoverable = true;
                    return Some(Vec::new());
                }
            }
        }
        match direction {
            HTTP2Direction::Request => self.request_remainder = remainder,
            HTTP2Direction::Response => self.response_remainder = remainder,
        }
        let mut events = Vec::new();

        let metadata = match direction {
            HTTP2Direction::Request => &mut self.request_metadata,
            HTTP2Direction::Response => &mut self.response_metadata,
        };
        metadata.push(bytes.len(), original_event);
        if consumed > 0 {
            self.confirmed = true;
        }
        let prefix_len = consumed
            - frames
                .iter()
                .map(|frame| 9 + frame.payload.len())
                .sum::<usize>();
        metadata.consume(prefix_len, &mut MessageMetadata::default());

        for frame in frames {
            let key = frame.stream_id;
            if self
                .pending_headers
                .keys()
                .any(|(pending_direction, stream_id)| {
                    *pending_direction == direction
                        && (frame.frame_type != 0x9 || frame.stream_id != *stream_id)
                })
            {
                events.push(correlation_diagnostic_event(
                    original_event,
                    connection,
                    "protocol_error",
                    "missing_continuation",
                ));
                break;
            }
            if frame.stream_id != 0 && self.lost_streams.contains(&(direction, key)) {
                let metadata = match direction {
                    HTTP2Direction::Request => &mut self.request_metadata,
                    HTTP2Direction::Response => &mut self.response_metadata,
                };
                metadata.consume(9 + frame.payload.len(), &mut MessageMetadata::default());
                if self.consume_lost_stream_frame(direction, &frame) {
                    continue;
                }
                self.loss_unrecoverable = true;
                break;
            }
            if frame.stream_id != 0
                && self
                    .goaway_last_stream_id
                    .is_some_and(|last_stream_id| frame.stream_id > last_stream_id)
            {
                events.push(http2_terminal_event(
                    original_event,
                    connection,
                    frame.stream_id,
                    "protocol_error",
                ));
                continue;
            }

            let metadata = match direction {
                HTTP2Direction::Request => &mut self.request_metadata,
                HTTP2Direction::Response => &mut self.response_metadata,
            };
            if frame.stream_id != 0 && matches!(frame.frame_type, 0x0 | 0x1 | 0x9) {
                let state = self.streams.entry(frame.stream_id).or_default();
                let target = match direction {
                    HTTP2Direction::Request => &mut state.request_capture_metadata,
                    HTTP2Direction::Response => &mut state.response_capture_metadata,
                };
                metadata.consume(9 + frame.payload.len(), target);
            } else {
                metadata.consume(9 + frame.payload.len(), &mut MessageMetadata::default());
            }
            match frame.frame_type {
                0x0 => {
                    if frame.stream_id == 0 {
                        continue;
                    }
                    let has_headers = self.streams.get(&key).is_some_and(|state| match direction {
                        HTTP2Direction::Request => !state.request_headers.is_empty(),
                        HTTP2Direction::Response => !state.response_headers.is_empty(),
                    });
                    if !has_headers {
                        self.streams.remove(&key);
                        self.pending_headers
                            .retain(|(_, stream_id), _| *stream_id != key);
                        events.push(http2_terminal_event(
                            original_event,
                            connection,
                            frame.stream_id,
                            "protocol_error",
                        ));
                        continue;
                    }
                    let payload = data_payload(frame.flags, &frame.payload);
                    let state = self.streams.entry(key).or_default();
                    match direction {
                        HTTP2Direction::Request => {
                            if state.request_body.len().saturating_add(payload.len())
                                > MAX_HTTP_BODY_BYTES
                            {
                                events.push(http2_terminal_event(
                                    original_event,
                                    connection,
                                    frame.stream_id,
                                    "truncated",
                                ));
                                self.streams.remove(&key);
                                self.pending_headers
                                    .retain(|(_, stream_id), _| *stream_id != key);
                                continue;
                            }
                            state.request_body.extend_from_slice(payload);
                            if frame.flags & 0x1 != 0 && !state.request_emitted {
                                events.push(create_http2_request_event(
                                    connection,
                                    tid,
                                    frame.stream_id,
                                    state,
                                    original_event,
                                    include_raw_data,
                                ));
                                state.request_emitted = true;
                            }
                        }
                        HTTP2Direction::Response => {
                            if connection.exact && is_streamed_sse(&state.response_headers) {
                                if !state.response_emitted {
                                    let ended = frame.flags & 0x1 != 0;
                                    let mut output = create_http2_response_event(
                                        connection,
                                        tid,
                                        frame.stream_id,
                                        state,
                                        original_event,
                                        include_raw_data,
                                    );
                                    set_response_chunk(
                                        &mut output,
                                        payload,
                                        ended,
                                        include_raw_data,
                                    );
                                    events.push(output);
                                    state.response_emitted = ended;
                                }
                                if state.request_emitted && state.response_emitted {
                                    self.streams.remove(&key);
                                }
                                continue;
                            }
                            if state.response_body.len().saturating_add(payload.len())
                                > MAX_HTTP_BODY_BYTES
                            {
                                events.push(http2_terminal_event(
                                    original_event,
                                    connection,
                                    frame.stream_id,
                                    "truncated",
                                ));
                                self.streams.remove(&key);
                                self.pending_headers
                                    .retain(|(_, stream_id), _| *stream_id != key);
                                continue;
                            }
                            state.response_body.extend_from_slice(payload);
                            if frame.flags & 0x1 != 0 && !state.response_emitted {
                                events.push(create_http2_response_event(
                                    connection,
                                    tid,
                                    frame.stream_id,
                                    state,
                                    original_event,
                                    include_raw_data,
                                ));
                                state.response_emitted = true;
                            }
                        }
                    }
                }
                0x1 => {
                    if frame.stream_id == 0 {
                        continue;
                    }
                    let fragment = headers_payload(frame.flags, &frame.payload);
                    if fragment.len() > MAX_HTTP2_HEADER_BLOCK_BYTES {
                        events.push(http2_terminal_event(
                            original_event,
                            connection,
                            frame.stream_id,
                            "truncated",
                        ));
                        break;
                    }
                    if frame.flags & 0x4 != 0 {
                        self.apply_complete_headers_block(
                            direction,
                            key,
                            frame.stream_id,
                            fragment,
                            frame.flags & 0x1 != 0,
                            connection,
                            tid,
                            original_event,
                            include_raw_data,
                            &mut events,
                        );
                    } else if fragment.len() <= MAX_HTTP2_HEADER_BLOCK_BYTES {
                        self.pending_headers.insert(
                            (direction, key),
                            PendingHTTP2Headers {
                                direction,
                                block: fragment.to_vec(),
                                end_stream: frame.flags & 0x1 != 0,
                            },
                        );
                        while self.pending_headers.len() > MAX_HTTP2_PENDING_HEADERS {
                            let Some((pending_direction, stream_id)) =
                                self.pending_headers.keys().next().copied()
                            else {
                                break;
                            };
                            self.pending_headers.remove(&(pending_direction, stream_id));
                            self.streams.remove(&stream_id);
                            events.push(http2_terminal_event(
                                original_event,
                                connection,
                                stream_id,
                                "evicted",
                            ));
                        }
                    } else {
                        events.push(http2_terminal_event(
                            original_event,
                            connection,
                            frame.stream_id,
                            "truncated",
                        ));
                    }
                }
                0x9 => {
                    if frame.stream_id == 0 {
                        continue;
                    }
                    let Some(mut pending) = self.pending_headers.remove(&(direction, key)) else {
                        events.push(http2_terminal_event(
                            original_event,
                            connection,
                            frame.stream_id,
                            "protocol_error",
                        ));
                        continue;
                    };
                    pending.block.extend_from_slice(&frame.payload);
                    if pending.block.len() > MAX_HTTP2_HEADER_BLOCK_BYTES {
                        self.streams.remove(&key);
                        events.push(http2_terminal_event(
                            original_event,
                            connection,
                            frame.stream_id,
                            "truncated",
                        ));
                        continue;
                    }
                    if frame.flags & 0x4 != 0 {
                        self.apply_complete_headers_block(
                            pending.direction,
                            key,
                            frame.stream_id,
                            &pending.block,
                            pending.end_stream,
                            connection,
                            tid,
                            original_event,
                            include_raw_data,
                            &mut events,
                        );
                    } else {
                        self.pending_headers.insert((direction, key), pending);
                    }
                }
                0x3 => {
                    self.streams.remove(&key);
                    self.pending_headers
                        .retain(|(_, stream_id), _| *stream_id != key);
                    events.push(http2_terminal_event(
                        original_event,
                        connection,
                        frame.stream_id,
                        "reset",
                    ));
                }
                0x7 => {
                    // Client GOAWAY refers to server-initiated streams, not the
                    // client requests tracked here.
                    if direction != HTTP2Direction::Response {
                        continue;
                    }
                    let last_stream_id = frame
                        .payload
                        .get(..4)
                        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
                        .map(u32::from_be_bytes)
                        .map(|stream_id| stream_id & 0x7fff_ffff)
                        .unwrap_or(0);
                    self.goaway_last_stream_id = Some(
                        self.goaway_last_stream_id
                            .map(|current| current.min(last_stream_id))
                            .unwrap_or(last_stream_id),
                    );
                    for stream_id in self
                        .streams
                        .keys()
                        .copied()
                        .filter(|stream_id| *stream_id > last_stream_id)
                        .collect::<Vec<_>>()
                    {
                        events.push(http2_terminal_event(
                            original_event,
                            connection,
                            stream_id,
                            "goaway",
                        ));
                        self.streams.remove(&stream_id);
                        self.pending_headers
                            .retain(|(_, pending_stream_id), _| *pending_stream_id != stream_id);
                    }
                }
                _ => {}
            }

            if self
                .streams
                .get(&key)
                .map(|s| s.request_emitted && s.response_emitted)
                .unwrap_or(false)
            {
                self.streams.remove(&key);
                self.pending_headers
                    .retain(|(_, stream_id), _| *stream_id != key);
            }
            while self.streams.len() > MAX_HTTP2_STREAMS {
                let Some(stream_id) = self.streams.keys().next().copied() else {
                    break;
                };
                self.streams.remove(&stream_id);
                self.pending_headers
                    .retain(|(_, pending_stream_id), _| *pending_stream_id != stream_id);
                events.push(http2_terminal_event(
                    original_event,
                    connection,
                    stream_id,
                    "evicted",
                ));
            }
        }

        if let Some((stream_id, ends_stream)) = cut_stream {
            let metadata = match direction {
                HTTP2Direction::Request => &mut self.request_metadata,
                HTTP2Direction::Response => &mut self.response_metadata,
            };
            metadata.consume(cut_len, &mut MessageMetadata::default());
            if self.lost_streams.contains(&(direction, stream_id)) {
                // A second cut on a stream already ended as lost: its
                // terminal record and lost entries already exist.
                if ends_stream {
                    self.lost_streams.remove(&(direction, stream_id));
                }
                return Some(events);
            }
            // The exchange on this stream ends here as lost; the rest of its
            // frames are consumed without being emitted.
            let stream = self.streams.remove(&stream_id);
            self.pending_headers
                .retain(|(_, pending_stream_id), _| *pending_stream_id != stream_id);
            if !ends_stream {
                self.lost_streams.insert((direction, stream_id));
            }
            let other_done = match direction {
                // A response follows the request, so it is still to come.
                HTTP2Direction::Request => false,
                HTTP2Direction::Response => stream.is_some_and(|state| state.request_emitted),
            };
            let other = match direction {
                HTTP2Direction::Request => HTTP2Direction::Response,
                HTTP2Direction::Response => HTTP2Direction::Request,
            };
            if !other_done {
                self.lost_streams.insert((other, stream_id));
            }
            events.push(http2_terminal_event(
                original_event,
                connection,
                stream_id,
                "capture_loss",
            ));
            if self.lost_streams.len() > MAX_HTTP2_STREAMS {
                self.loss_unrecoverable = true;
            }
        }

        Some(if events.is_empty() {
            Vec::new()
        } else {
            events
        })
    }

    /// Consumes a frame of a stream direction cut by capture loss. A header
    /// block is still decoded, since HPACK state is shared by the connection.
    /// Returns false when the frame cannot be consumed safely.
    #[allow(clippy::too_many_arguments)]
    fn apply_complete_headers_block(
        &mut self,
        direction: HTTP2Direction,
        key: u32,
        stream_id: u32,
        block: &[u8],
        end_stream: bool,
        connection: &ConnectionIdentity,
        tid: u64,
        original_event: &Event,
        include_raw_data: bool,
        events: &mut Vec<Event>,
    ) {
        let Some(headers) = self.decode_headers(direction, block) else {
            self.streams.remove(&key);
            events.push(http2_terminal_event(
                original_event,
                connection,
                stream_id,
                "protocol_error",
            ));
            return;
        };
        let state = self.streams.entry(key).or_default();
        apply_headers(state, direction, headers);
        if !end_stream
            && direction == HTTP2Direction::Response
            && connection.exact
            && is_streamed_sse(&state.response_headers)
            && !state.response_emitted
        {
            let mut output = create_http2_response_event(
                connection,
                tid,
                stream_id,
                state,
                original_event,
                include_raw_data,
            );
            set_response_chunk(&mut output, &[], false, include_raw_data);
            events.push(output);
        }
        if end_stream {
            match direction {
                HTTP2Direction::Request if !state.request_emitted => {
                    events.push(create_http2_request_event(
                        connection,
                        tid,
                        stream_id,
                        state,
                        original_event,
                        include_raw_data,
                    ));
                    state.request_emitted = true;
                }
                HTTP2Direction::Response if !state.response_emitted => {
                    events.push(create_http2_response_event(
                        connection,
                        tid,
                        stream_id,
                        state,
                        original_event,
                        include_raw_data,
                    ));
                    state.response_emitted = true;
                }
                _ => {}
            }
        }
    }

    fn consume_lost_stream_frame(&mut self, direction: HTTP2Direction, frame: &HTTP2Frame) -> bool {
        let key = (direction, frame.stream_id);
        match frame.frame_type {
            0x0 => {}
            0x1 if frame.flags & 0x4 != 0 => {
                // A failed decode resets the decoder, as for any stream.
                let _ =
                    self.decode_headers(direction, headers_payload(frame.flags, &frame.payload));
            }
            // A header block continued in CONTINUATION frames.
            0x1 | 0x9 => return false,
            0x3 => {
                self.lost_streams
                    .retain(|(_, stream_id)| *stream_id != frame.stream_id);
                return true;
            }
            _ => return true,
        }
        if frame.flags & 0x1 != 0 {
            self.lost_streams.remove(&key);
        }
        true
    }

    fn decode_headers(
        &mut self,
        direction: HTTP2Direction,
        block: &[u8],
    ) -> Option<HashMap<String, String>> {
        let decoder = match direction {
            HTTP2Direction::Request => &mut self.request_decoder,
            HTTP2Direction::Response => &mut self.response_decoder,
        };
        let decoded = match decoder.decode(block) {
            Ok(decoded) => decoded,
            Err(_) => {
                // The decoder may have indexed headers before reaching the
                // malformed representation. Its dynamic table cannot be
                // trusted for later blocks after an error, so start over and
                // let later independently decodable blocks through.
                *decoder = HpackDecoder::new();
                return None;
            }
        };
        let mut headers = HashMap::new();
        for (name, value) in decoded {
            let name = String::from_utf8_lossy(&name).to_ascii_lowercase();
            let value = String::from_utf8_lossy(&value).to_string();
            headers.insert(name, value);
        }
        if let Some(authority) = headers.get(":authority").cloned() {
            headers.entry("host".to_string()).or_insert(authority);
        }
        Some(headers)
    }
}

fn apply_headers(
    state: &mut HTTP2StreamState,
    direction: HTTP2Direction,
    headers: HashMap<String, String>,
) {
    match direction {
        HTTP2Direction::Request => state.request_headers.extend(headers),
        HTTP2Direction::Response => state.response_headers.extend(headers),
    }
}

fn direction_from_function(function: &str) -> Option<HTTP2Direction> {
    let upper = function.to_ascii_uppercase();
    if upper.contains("READ") || upper.contains("RECV") {
        Some(HTTP2Direction::Response)
    } else if upper.contains("WRITE") || upper.contains("SEND") {
        Some(HTTP2Direction::Request)
    } else {
        None
    }
}

fn parse_http2_frame_prefix(mut bytes: &[u8]) -> Option<(Vec<HTTP2Frame>, usize)> {
    let original_len = bytes.len();
    let mut prefix_len = 0usize;
    if bytes.starts_with(HTTP2_CLIENT_PREFACE) {
        bytes = &bytes[HTTP2_CLIENT_PREFACE.len()..];
        prefix_len = HTTP2_CLIENT_PREFACE.len();
    } else if !bytes.is_empty()
        && bytes.len() < HTTP2_CLIENT_PREFACE.len()
        && HTTP2_CLIENT_PREFACE.starts_with(bytes)
    {
        return Some((Vec::new(), 0));
    }
    if bytes.len() < 9 {
        return Some((Vec::new(), prefix_len));
    }

    let mut frames = Vec::new();
    let mut offset = 0usize;
    while offset + 9 <= bytes.len() {
        let length = ((bytes[offset] as usize) << 16)
            | ((bytes[offset + 1] as usize) << 8)
            | bytes[offset + 2] as usize;
        let frame_type = bytes[offset + 3];
        let flags = bytes[offset + 4];
        let stream_id = ((bytes[offset + 5] as u32 & 0x7f) << 24)
            | ((bytes[offset + 6] as u32) << 16)
            | ((bytes[offset + 7] as u32) << 8)
            | bytes[offset + 8] as u32;
        offset += 9;
        if length > bytes.len().saturating_sub(offset) {
            offset -= 9;
            break;
        }
        let payload = bytes[offset..offset + length].to_vec();
        offset += length;
        frames.push(HTTP2Frame {
            frame_type,
            flags,
            stream_id,
            payload,
        });
    }

    let consumed = prefix_len + offset;
    debug_assert!(consumed <= original_len);
    Some((frames, consumed))
}

/// For the partial frame left after the kept bytes of a cut record: when it
/// is a DATA frame whose payload has room for all `lost` bytes, returns its
/// stream, whether it ends the stream, and how many of its bytes are still
/// to come after the lost ones.
fn data_frame_loss(partial: &[u8], lost: usize) -> Option<(u32, bool, usize)> {
    let header = partial.get(..9)?;
    let length = ((header[0] as usize) << 16) | ((header[1] as usize) << 8) | header[2] as usize;
    let stream_id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) & 0x7fff_ffff;
    if header[3] != 0x0 || stream_id == 0 {
        return None;
    }
    let missing = length.checked_sub(partial.len() - 9)?;
    let rest = missing.checked_sub(lost)?;
    Some((stream_id, header[4] & 0x1 != 0, rest))
}

#[cfg(test)]
fn parse_http2_frames(bytes: &[u8]) -> Option<Vec<HTTP2Frame>> {
    let (frames, consumed) = parse_http2_frame_prefix(bytes)?;
    (consumed == bytes.len() && !frames.is_empty()).then_some(frames)
}

fn headers_payload(flags: u8, payload: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = payload.len();
    if flags & 0x8 != 0 {
        let Some(pad_len) = payload.first().copied() else {
            return &[];
        };
        start += 1;
        end = end.saturating_sub(pad_len as usize);
    }
    if flags & 0x20 != 0 {
        start = start.saturating_add(5);
    }
    if start > end || end > payload.len() {
        &[]
    } else {
        &payload[start..end]
    }
}

fn data_payload(flags: u8, payload: &[u8]) -> &[u8] {
    if flags & 0x8 == 0 {
        return payload;
    }
    let Some(pad_len) = payload.first().copied() else {
        return &[];
    };
    let start = 1usize;
    let end = payload.len().saturating_sub(pad_len as usize);
    if start > end || end > payload.len() {
        &[]
    } else {
        &payload[start..end]
    }
}

#[allow(clippy::too_many_arguments)]
fn build_http2_event(
    connection: &ConnectionIdentity,
    tid: u64,
    stream_id: u32,
    message_type: &str,
    first_line: String,
    method: Option<String>,
    path: Option<String>,
    status_code: Option<u16>,
    headers: &HashMap<String, String>,
    raw_body: &[u8],
    capture_metadata: super::capture_metadata::CaptureMetadata,
    original_event: &Event,
    include_raw_data: bool,
) -> Event {
    let body = body_string(raw_body);
    let body_hex = (!raw_body.is_empty()).then(|| hex::encode(raw_body));
    let total_size = headers_size(headers) + raw_body.len();
    HTTPEvent {
        capture_metadata,
        tid,
        connection_id: Some(connection.id.clone()),
        connection_generation: Some(connection.generation),
        stream_id: Some(stream_id),
        http_exchange_id: Some(format!("http-{}-h2-{stream_id}", connection.id)),
        correlation_method: Some(if connection.exact {
            "h2_stream".to_string()
        } else {
            "legacy_pid_tid_single".to_string()
        }),
        correlation_status: Some(if connection.exact {
            "exact".to_string()
        } else {
            "inferred".to_string()
        }),
        confidence: Some(if connection.exact { 1.0 } else { 0.75 }),
        correlation_version: if connection.exact { 2 } else { 1 },
        completion_reason: Some("done".to_string()),
        end_stream: true,
        message_type: message_type.to_string(),
        first_line,
        method,
        path,
        protocol: Some("HTTP/2".to_string()),
        status_code,
        status_text: None,
        headers: headers.clone(),
        content_length: body.as_ref().map(String::len),
        has_body: body.is_some(),
        is_chunked: false,
        body,
        body_hex,
        total_size,
        original_source: "ssl.http2".to_string(),
        raw_data: include_raw_data.then(|| String::from_utf8_lossy(raw_body).to_string()),
        body_truncated: false,
        bodyless: false,
        body_truncation_reason: None,
        body_captured_bytes: None,
    }
    .to_event(original_event)
}

fn create_http2_request_event(
    connection: &ConnectionIdentity,
    tid: u64,
    stream_id: u32,
    state: &HTTP2StreamState,
    original_event: &Event,
    include_raw_data: bool,
) -> Event {
    let method = state.request_headers.get(":method").cloned();
    let path = state.request_headers.get(":path").cloned();
    let first_line = format!(
        "{} {} HTTP/2",
        method.as_deref().unwrap_or("HTTP"),
        path.as_deref().unwrap_or("/")
    );
    build_http2_event(
        connection,
        tid,
        stream_id,
        "request",
        first_line,
        method,
        path,
        None,
        &state.request_headers,
        &state.request_body,
        state.request_capture_metadata.capture.finish(),
        original_event,
        include_raw_data,
    )
}

fn create_http2_response_event(
    connection: &ConnectionIdentity,
    tid: u64,
    stream_id: u32,
    state: &HTTP2StreamState,
    original_event: &Event,
    include_raw_data: bool,
) -> Event {
    let status_code = state
        .response_headers
        .get(":status")
        .and_then(|s| s.parse::<u16>().ok())
        .or(Some(200));
    let first_line = format!("HTTP/2 {}", status_code.unwrap_or(200));
    let mut output = build_http2_event(
        connection,
        tid,
        stream_id,
        "response",
        first_line,
        None,
        None,
        status_code,
        &state.response_headers,
        &state.response_body,
        state.response_capture_metadata.capture.finish(),
        original_event,
        include_raw_data,
    );
    if connection.exact && is_streamed_sse(&state.response_headers) {
        set_response_chunk(&mut output, &state.response_body, true, include_raw_data);
    }
    output
}

fn http2_terminal_event(
    original_event: &Event,
    connection: &ConnectionIdentity,
    stream_id: u32,
    completion_reason: &str,
) -> Event {
    Event::new_with_timestamp(
        original_event.timestamp,
        "http_correlation".to_string(),
        connection.pid,
        connection.comm.clone(),
        serde_json::json!({
            "connection_id": connection.id,
            "connection_generation": connection.generation,
            "stream_id": stream_id,
            "http_exchange_id": format!("http-{}-h2-{stream_id}", connection.id),
            "correlation_method": if connection.exact { "h2_stream" } else { "legacy_pid_tid_single" },
            "correlation_status": "unlinked",
            "confidence": if connection.exact { 1.0 } else { 0.75 },
            "correlation_version": if connection.exact { 2 } else { 1 },
            "completion_reason": completion_reason,
        }),
    )
}

fn body_string(body: &[u8]) -> Option<String> {
    if body.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(body).to_string())
    }
}

fn headers_size(headers: &HashMap<String, String>) -> usize {
    headers.iter().map(|(k, v)| k.len() + v.len()).sum()
}

fn ssl_json_string_to_bytes(data: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(data.len());
    for ch in data.chars() {
        let code = ch as u32;
        if code <= 0xff {
            bytes.push(code as u8);
        } else {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
    }
    bytes
}

#[async_trait]
impl Analyzer for HTTPParser {
    async fn process(&mut self, stream: EventStream) -> Result<EventStream, AnalyzerError> {
        let mut parser = HTTPParser {
            include_raw_data: self.include_raw_data,
            registry: std::mem::take(&mut self.registry),
            http1: std::mem::take(&mut self.http1),
            http2: std::mem::take(&mut self.http2),
            websocket: std::mem::take(&mut self.websocket),
            quarantined: std::mem::take(&mut self.quarantined),
            last_loss_count: self.last_loss_count,
        };

        let processed_stream = async_stream::stream! {
            let mut input = stream;
            let mut last_event = None;
            while let Some(event) = input.next().await {
                if event.source == "ssl" {
                    last_event = Some(event.clone());
                    for output in parser.handle_ssl_event(event) {
                        yield output;
                    }
                } else {
                    yield event;
                }
            }
            if let Some(event) = last_event {
                // End of capture is not a TLS close: do not present buffered
                // close-delimited bodies as complete responses.
                for connection in parser.registry.active_identities() {
                    for output in parser.terminate_connection_state(&event, &connection, "capture_end") {
                        yield output;
                    }
                }
            }
        };

        Ok(Box::pin(processed_stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyzers::{HTTPDecompressor, SSEProcessor};
    use crate::view::MaterializedView;
    use flate2::write::GzEncoder;
    use flate2::{Compress, Compression, FlushCompress};
    use futures::{StreamExt, stream};
    use loona_hpack::Encoder as HpackEncoder;
    use serde_json::json;
    use std::io::Write;

    fn ssl_event(timestamp: u64, function: &str, bytes: Vec<u8>) -> Event {
        let len = bytes.len();
        Event::new_with_timestamp(
            timestamp,
            "ssl".to_string(),
            4242,
            "node".to_string(),
            json!({
                "tid": 7,
                "function": function,
                "data": bytes_to_ssl_json_string(&bytes),
                "data_hex": hex::encode(&bytes),
                "transport_handle": "0xabc",
                "process_start_ns": 12345,
                "tls_library": "openssl",
                "capture_seq": timestamp,
                "len": len,
                "buf_size": len,
                "truncated": false,
                "ringbuf_reserve_failures": 0,
            }),
        )
    }

    fn ssl_event_on(
        timestamp: u64,
        tid: u64,
        handle: &str,
        function: &str,
        bytes: Vec<u8>,
    ) -> Event {
        Event::new_with_timestamp(
            timestamp,
            "ssl".to_string(),
            4242,
            "node".to_string(),
            json!({
                "tid": tid,
                "transport_handle": handle,
                "process_start_ns": 12345,
                "tls_library": "openssl",
                "function": function,
                "data": bytes_to_ssl_json_string(&bytes),
                "data_hex": hex::encode(&bytes),
            }),
        )
    }

    fn ssl_close_on(timestamp: u64, tid: u64, handle: &str) -> Event {
        Event::new_with_timestamp(
            timestamp,
            "ssl".to_string(),
            4242,
            "node".to_string(),
            json!({
                "tid": tid,
                "transport_handle": handle,
                "process_start_ns": 12345,
                "tls_library": "openssl",
                "function": "CLOSE",
                "connection_closed": true,
            }),
        )
    }

    fn bytes_to_ssl_json_string(bytes: &[u8]) -> String {
        bytes.iter().map(|b| char::from(*b)).collect()
    }

    fn frame(frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
        let len = payload.len();
        let mut out = vec![
            ((len >> 16) & 0xff) as u8,
            ((len >> 8) & 0xff) as u8,
            (len & 0xff) as u8,
            frame_type,
            flags,
            ((stream_id >> 24) & 0x7f) as u8,
            ((stream_id >> 16) & 0xff) as u8,
            ((stream_id >> 8) & 0xff) as u8,
            (stream_id & 0xff) as u8,
        ];
        out.extend_from_slice(payload);
        out
    }

    fn compressed_websocket_frame(compressor: &mut Compress, payload: &[u8]) -> Vec<u8> {
        let mut compressed = Vec::with_capacity(payload.len() * 2 + 64);
        compressor
            .compress_vec(payload, &mut compressed, FlushCompress::Sync)
            .unwrap();
        assert!(compressed.ends_with(&[0, 0, 0xff, 0xff]));
        compressed.truncate(compressed.len() - 4);

        let mut frame = vec![0xc1];
        if compressed.len() <= 125 {
            frame.push(0x80 | compressed.len() as u8);
        } else {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(compressed.len() as u16).to_be_bytes());
        }
        let mask = [0x12, 0x34, 0x56, 0x78];
        frame.extend_from_slice(&mask);
        frame.extend(
            compressed
                .iter()
                .enumerate()
                .map(|(i, byte)| byte ^ mask[i % 4]),
        );
        frame
    }

    #[tokio::test]
    async fn http1_events_expose_capture_metadata_and_accept_legacy_input() {
        let request =
            b"POST /v1/messages HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec();
        let legacy = Event::new_with_timestamp(
            2,
            "ssl".to_string(),
            4242,
            "node".to_string(),
            json!({
                "tid": 7,
                "function": "READ/RECV",
                "data": "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n"
            }),
        );
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event(1, "WRITE/SEND", request),
            legacy,
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;

        assert_eq!(output.len(), 3);
        assert_eq!(output[2].data["completion_reason"], "capture_end");
        assert_eq!(output[0].data["capture_fragment_count"], 1);
        assert_eq!(output[0].data["transport_handle"], "0xabc");
        assert_eq!(output[0].data["capture_metadata_complete"], true);
        assert_eq!(output[1].data["capture_fragment_count"], 1);
        assert!(output[1].data["transport_handle"].is_null());
        assert!(output[1].data["capture_original_len"].is_null());
        assert_eq!(output[1].data["capture_metadata_complete"], false);
    }

    #[tokio::test]
    async fn parses_compressed_websocket_responses_with_context_takeover() {
        let handshake = b"GET /backend-api/codex/responses HTTP/1.1\r\n\
Host: chatgpt.com\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
sec-websocket-extensions: permessage-deflate\r\n\r\n"
            .to_vec();
        let shared = "shared context ".repeat(400);
        let first = json!({
            "type": "response.create",
            "model": "gpt-test",
            "input": [{"role": "developer", "content": shared}],
        })
        .to_string();
        let prompt = "agentsight websocket exact prompt 7f31";
        let second = json!({
            "type": "response.create",
            "model": "gpt-test",
            "input": [{"role": "user", "content": format!("{shared}{prompt}")}],
        })
        .to_string();
        let mut compressor = Compress::new(Compression::fast(), false);
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event(1, "WRITE/SEND", handshake),
            ssl_event(
                2,
                "WRITE/SEND",
                compressed_websocket_frame(&mut compressor, first.as_bytes()),
            ),
            ssl_event(
                3,
                "WRITE/SEND",
                compressed_websocket_frame(&mut compressor, second.as_bytes()),
            ),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;

        assert_eq!(output.len(), 4);
        assert_eq!(output[3].data["completion_reason"], "capture_end");
        assert_eq!(output[2].data["path"], "/backend-api/codex/responses");
        assert!(output[2].data["body"].as_str().unwrap().contains(prompt));
        assert_eq!(output[2].data["capture_fragment_count"], 2);
        assert_eq!(output[2].data["capture_seq_start"], 1);
        assert_eq!(output[2].data["capture_seq_end"], 3);
        assert_eq!(output[2].data["transport_handle"], "0xabc");
        let mut view = MaterializedView::new();
        for event in output {
            view.ingest_event(&event).unwrap();
        }
        let calls = view.llm_call_rows(10);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].call_kind.as_deref(), Some("responses"));
        assert!(
            calls
                .iter()
                .any(|call| call.request.to_string().contains(prompt))
        );
    }

    #[tokio::test]
    async fn parses_http2_gemini_usage_into_http_events() {
        let mut request_encoder = HpackEncoder::new();
        let mut response_encoder = HpackEncoder::new();
        let request_headers = [
            (&b":method"[..], &b"POST"[..]),
            (&b":scheme"[..], &b"https"[..]),
            (&b":authority"[..], &b"cloudcode-pa.googleapis.com"[..]),
            (&b":path"[..], &b"/v1internal:generateContent"[..]),
        ];
        let response_headers = [
            (&b":status"[..], &b"200"[..]),
            (&b"content-type"[..], &b"application/json"[..]),
        ];
        let request_body = br#"{"model":"gemini-2.5-pro","request":{"contents":[]}}"#;
        let response_body = br#"{"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":4,"totalTokenCount":15}}"#;

        let mut request_bytes = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        request_bytes.extend(frame(0x1, 0x4, 1, &request_encoder.encode(request_headers)));
        request_bytes.extend(frame(0x0, 0x1, 1, request_body));

        let response_headers_bytes = frame(0x1, 0x4, 1, &response_encoder.encode(response_headers));
        let response_body_bytes = frame(0x0, 0x1, 1, response_body);
        let expected_response_capture_len =
            response_headers_bytes.len() + response_body_bytes.len();

        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event(1, "WRITE/SEND", request_bytes),
            ssl_event(2, "READ/RECV", response_headers_bytes),
            ssl_event(3, "READ/RECV", response_body_bytes),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;

        assert_eq!(output.len(), 2);
        assert_eq!(output[0].source, "http_parser");
        assert_eq!(output[0].data["message_type"], "request");
        assert_eq!(output[0].data["path"], "/v1internal:generateContent");
        assert_eq!(
            output[0].data["headers"]["host"],
            "cloudcode-pa.googleapis.com"
        );
        assert_eq!(output[1].source, "http_parser");
        assert_eq!(output[1].data["message_type"], "response");
        assert_eq!(output[1].data["status_code"], 200);
        assert!(
            output[1].data["body"]
                .as_str()
                .unwrap()
                .contains("usageMetadata")
        );
        assert_eq!(output[0].data["capture_fragment_count"], 1);
        assert_eq!(output[1].data["capture_fragment_count"], 2);
        assert_eq!(output[1].data["capture_seq_start"], 2);
        assert_eq!(output[1].data["capture_seq_end"], 3);
        assert_eq!(
            output[1].data["capture_original_len"],
            expected_response_capture_len
        );
        assert_eq!(output[1].data["capture_identity_consistent"], true);
        assert_eq!(output[1].data["capture_metadata_complete"], true);

        let mut view = MaterializedView::new();
        for event in output {
            view.ingest_event(&event).unwrap();
        }
        let total = view
            .export_snapshot(crate::model::SnapshotOptions { audit_limit: 0 })
            .token_summary
            .into_iter()
            .map(|row| row.total_tokens)
            .sum::<i64>();
        assert_eq!(total, 15);
    }

    #[tokio::test]
    async fn http1_fragments_follow_connection_across_threads_without_cross_talk() {
        let request_a = b"POST /v1/chat/completions HTTP/1.1\r\nHost: a.test\r\nContent-Length: 13\r\n\r\n{\"model\":\"a\"}";
        let request_b = b"POST /v1/messages HTTP/1.1\r\nHost: b.test\r\nContent-Length: 13\r\n\r\n{\"model\":\"b\"}";
        let response_a = b"HTTP/1.1 200 OK\r\nContent-Length: 19\r\n\r\n{\"id\":\"chatcmpl-a\"}";
        let response_b = b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n{\"id\":\"msg_b\"}";

        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_on(1, 7, "0xa", "WRITE/SEND", request_a[..17].to_vec()),
            ssl_event_on(2, 7, "0xb", "WRITE/SEND", request_b.to_vec()),
            ssl_event_on(3, 8, "0xa", "WRITE/SEND", request_a[17..].to_vec()),
            ssl_event_on(4, 91, "0xb", "READ/RECV", response_b.to_vec()),
            ssl_event_on(5, 92, "0xa", "READ/RECV", response_a[..11].to_vec()),
            ssl_event_on(6, 93, "0xa", "READ/RECV", response_a[11..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;

        assert_eq!(output.len(), 4);
        let request_a = output
            .iter()
            .find(|event| event.data["path"] == "/v1/chat/completions")
            .unwrap();
        let request_b = output
            .iter()
            .find(|event| event.data["path"] == "/v1/messages")
            .unwrap();
        let response_a = output
            .iter()
            .find(|event| {
                event.data["body"]
                    .as_str()
                    .is_some_and(|body| body.contains("chatcmpl-a"))
            })
            .unwrap();
        let response_b = output
            .iter()
            .find(|event| {
                event.data["body"]
                    .as_str()
                    .is_some_and(|body| body.contains("msg_b"))
            })
            .unwrap();
        assert_eq!(
            request_a.data["http_exchange_id"],
            response_a.data["http_exchange_id"]
        );
        assert_eq!(
            request_b.data["http_exchange_id"],
            response_b.data["http_exchange_id"]
        );
        assert_ne!(
            request_a.data["connection_id"],
            request_b.data["connection_id"]
        );
        assert_eq!(response_a.data["tid"], 93);
        assert_eq!(request_a.data["capture_fragment_count"], 2);
        assert_eq!(request_a.data["capture_tids"], json!([7, 8]));
        assert_eq!(response_a.data["capture_fragment_count"], 2);
        assert_eq!(response_a.data["capture_tids"], json!([92, 93]));
        assert_eq!(response_a.data["correlation_method"], "h1_connection_fifo");
    }

    #[tokio::test]
    async fn http1_pipelined_messages_use_connection_fifo() {
        let request = |model: &str| {
            let body = format!("{{\"model\":\"{model}\"}}");
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        let response = |id: &str| {
            let body = format!("{{\"id\":\"{id}\"}}");
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        let requests = format!("{}{}", request("one"), request("two")).into_bytes();
        let responses = format!("{}{}", response("first"), response("second")).into_bytes();
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_on(1, 7, "0xfifo", "WRITE/SEND", requests),
            ssl_event_on(2, 8, "0xfifo", "READ/RECV", responses),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;

        assert_eq!(output.len(), 4);
        assert_eq!(output[0].data["message_type"], "request");
        assert_eq!(output[1].data["message_type"], "request");
        assert_eq!(output[2].data["message_type"], "response");
        assert_eq!(output[3].data["message_type"], "response");
        assert_eq!(
            output[0].data["http_exchange_id"],
            output[2].data["http_exchange_id"]
        );
        assert_eq!(
            output[1].data["http_exchange_id"],
            output[3].data["http_exchange_id"]
        );
    }

    #[tokio::test]
    async fn http2_frame_remainders_and_streams_are_connection_scoped() {
        let mut request_encoder = HpackEncoder::new();
        let mut response_encoder = HpackEncoder::new();
        let mut request_bytes = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        for stream_id in [1, 3] {
            request_bytes.extend(frame(
                0x1,
                0x4,
                stream_id,
                &request_encoder.encode([
                    (&b":method"[..], &b"POST"[..]),
                    (&b":authority"[..], &b"api.openai.com"[..]),
                    (&b":path"[..], &b"/v1/chat/completions"[..]),
                ]),
            ));
        }
        request_bytes.extend(frame(0x0, 0x1, 1, br#"{"model":"one"}"#));
        request_bytes.extend(frame(0x0, 0x1, 3, br#"{"model":"three"}"#));

        let mut response_bytes = Vec::new();
        for stream_id in [3, 1] {
            response_bytes.extend(frame(
                0x1,
                0x4,
                stream_id,
                &response_encoder.encode([
                    (&b":status"[..], &b"200"[..]),
                    (&b"content-type"[..], &b"application/json"[..]),
                ]),
            ));
            response_bytes.extend(frame(
                0x0,
                0x1,
                stream_id,
                format!("{{\"model\":\"stream-{stream_id}\"}}").as_bytes(),
            ));
        }

        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_on(1, 7, "0xh2", "WRITE/SEND", request_bytes[..5].to_vec()),
            ssl_event_on(2, 8, "0xh2", "WRITE/SEND", request_bytes[5..37].to_vec()),
            ssl_event_on(3, 9, "0xh2", "WRITE/SEND", request_bytes[37..].to_vec()),
            ssl_event_on(4, 90, "0xh2", "READ/RECV", response_bytes[..7].to_vec()),
            ssl_event_on(5, 91, "0xh2", "READ/RECV", response_bytes[7..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;

        assert_eq!(output.len(), 4);
        for stream_id in [1, 3] {
            let events = output
                .iter()
                .filter(|event| event.data["stream_id"] == stream_id)
                .collect::<Vec<_>>();
            assert_eq!(events.len(), 2);
            assert_eq!(
                events[0].data["http_exchange_id"],
                events[1].data["http_exchange_id"]
            );
            assert_eq!(events[0].data["correlation_method"], "h2_stream");
            assert_eq!(events[0].data["confidence"], 1.0);
        }
    }

    /// Requests on streams 1, 3 and 5 and the response bytes for streams 1
    /// and 3, with stream 1's reply in a 50,000-byte DATA frame without
    /// END_STREAM, followed by a final empty DATA frame that ends it.
    fn http2_loss_exchange() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut request_encoder = HpackEncoder::new();
        let mut response_encoder = HpackEncoder::new();
        let mut request = |stream_id: u32| {
            let mut bytes = frame(
                0x1,
                0x4,
                stream_id,
                &request_encoder.encode([
                    (&b":method"[..], &b"POST"[..]),
                    (&b":authority"[..], &b"api.openai.com"[..]),
                    (&b":path"[..], &b"/v1/chat/completions"[..]),
                ]),
            );
            bytes.extend(frame(0x0, 0x1, stream_id, br#"{"model":"m"}"#));
            bytes
        };
        let mut requests = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        requests.extend(request(1));
        requests.extend(request(3));
        let late_request = request(5);
        let mut response_headers = |stream_id: u32| {
            frame(
                0x1,
                0x4,
                stream_id,
                &response_encoder.encode([
                    (&b":status"[..], &b"200"[..]),
                    (&b"content-type"[..], &b"application/json"[..]),
                ]),
            )
        };
        let mut responses = response_headers(1);
        responses.extend(response_headers(3));
        // Payload bytes that look like frame headers must not be read as any.
        let mut big = Vec::new();
        while big.len() < 50_000 {
            big.extend(frame(0x1, 0x5, 7, b"x"));
        }
        big.truncate(50_000);
        responses.extend(frame(0x0, 0x0, 1, &big));
        let mut tail = frame(0x0, 0x1, 1, b"");
        tail.extend(frame(0x0, 0x1, 3, br#"{"id":"three"}"#));
        tail.extend(response_headers(5));
        tail.extend(frame(0x0, 0x1, 5, br#"{"id":"five"}"#));
        (requests, late_request, responses, tail)
    }

    #[tokio::test]
    async fn http2_loss_inside_data_payload_ends_only_that_stream() {
        let (requests, late_request, responses, tail) = http2_loss_exchange();
        // The first response record keeps 1,000 bytes of stream 1's DATA
        // payload and loses 30,000; the next record carries the remaining
        // 19,000 payload bytes and then the later frames.
        let data_start = responses.len() - 50_000;
        let kept = data_start + 1_000;
        let mut next = responses[kept + 30_000..].to_vec();
        next.extend(&tail);
        let output = run_parser(vec![
            ssl_event_on(1, 7, "0xh2", "WRITE/SEND", requests),
            cut_record(
                ssl_event_on(2, 8, "0xh2", "READ/RECV", responses[..kept].to_vec()),
                30_000,
            ),
            ssl_event_on(3, 8, "0xh2", "READ/RECV", next[..10_000].to_vec()),
            ssl_event_on(4, 8, "0xh2", "READ/RECV", next[10_000..].to_vec()),
            ssl_event_on(5, 7, "0xh2", "WRITE/SEND", late_request),
        ])
        .await;
        let terminals: Vec<_> = output
            .iter()
            .filter(|event| event.source == "http_correlation")
            .collect();
        assert_eq!(terminals.len(), 1, "{output:#?}");
        assert_eq!(terminals[0].data["stream_id"], 1);
        assert_eq!(terminals[0].data["completion_reason"], "capture_loss");
        // Stream 3 and stream 5, whose headers are HPACK-indexed against the
        // earlier blocks, still pair.
        for stream_id in [3, 5] {
            let events: Vec<_> = parsed_http(&output)
                .into_iter()
                .filter(|event| event.data["stream_id"] == stream_id)
                .collect();
            assert_eq!(events.len(), 2, "stream {stream_id}: {output:#?}");
            assert_eq!(
                events[0].data["http_exchange_id"],
                events[1].data["http_exchange_id"]
            );
        }
        assert!(
            parsed_http(&output)
                .iter()
                .all(|event| !(event.data["stream_id"] == 1
                    && event.data["message_type"] == "response")),
            "{output:#?}"
        );
    }

    #[tokio::test]
    async fn http2_second_loss_on_a_lost_stream_adds_no_terminal() {
        let (requests, late_request, responses, tail) = http2_loss_exchange();
        let kept = responses.len() - 50_000 + 1_000;
        // The rest of stream 1's frame, then a second DATA frame on stream 1
        // that is cut too, then the tail (whose empty DATA ends stream 1).
        let mut next = responses[kept + 30_000..].to_vec();
        let second = frame(0x0, 0x0, 1, &[b'y'; 5_000]);
        next.extend(&second[..2_009]);
        let mut rest = second[2_009 + 1_000..].to_vec();
        rest.extend(&tail);
        let output = run_parser(vec![
            ssl_event_on(1, 7, "0xh2", "WRITE/SEND", requests),
            cut_record(
                ssl_event_on(2, 8, "0xh2", "READ/RECV", responses[..kept].to_vec()),
                30_000,
            ),
            cut_record(ssl_event_on(3, 8, "0xh2", "READ/RECV", next), 1_000),
            ssl_event_on(4, 8, "0xh2", "READ/RECV", rest),
            ssl_event_on(5, 7, "0xh2", "WRITE/SEND", late_request),
        ])
        .await;
        let terminals: Vec<_> = output
            .iter()
            .filter(|event| event.source == "http_correlation")
            .collect();
        assert_eq!(terminals.len(), 1, "{output:#?}");
        assert_eq!(terminals[0].data["stream_id"], 1);
        for stream_id in [3, 5] {
            let paired = parsed_http(&output)
                .into_iter()
                .filter(|event| event.data["stream_id"] == stream_id)
                .count();
            assert_eq!(paired, 2, "stream {stream_id}: {output:#?}");
        }
    }

    #[tokio::test]
    async fn http2_loss_past_the_data_frame_stops_matching() {
        let (requests, _, responses, tail) = http2_loss_exchange();
        let kept = responses.len() - 50_000 + 1_000;
        let output = run_parser(vec![
            ssl_event_on(1, 7, "0xh2", "WRITE/SEND", requests),
            // More was lost than the DATA frame had left: the next frame
            // header was among the lost bytes.
            cut_record(
                ssl_event_on(2, 8, "0xh2", "READ/RECV", responses[..kept].to_vec()),
                49_500,
            ),
            ssl_event_on(3, 8, "0xh2", "READ/RECV", tail),
        ])
        .await;
        assert!(
            parsed_http(&output)
                .iter()
                .all(|event| event.data["message_type"] != "response"),
            "{output:#?}"
        );
        assert!(output.iter().any(|event| {
            event.source == "http_correlation"
                && event.data["stream_id"] == 3
                && event.data["completion_reason"] == "capture_loss"
        }));
    }

    #[test]
    fn data_frame_loss_requires_the_loss_inside_one_data_payload() {
        let data = frame(0x0, 0x1, 1, &[b'a'; 100]);
        assert_eq!(data_frame_loss(&data[..20], 50), Some((1, true, 39)));
        assert_eq!(data_frame_loss(&data[..20], 89), Some((1, true, 0)));
        assert_eq!(data_frame_loss(&data[..20], 90), None);
        // A partial frame header, a HEADERS frame, or stream 0.
        assert_eq!(data_frame_loss(&data[..5], 1), None);
        assert_eq!(
            data_frame_loss(&frame(0x1, 0x4, 1, &[0; 10])[..12], 1),
            None
        );
        assert_eq!(
            data_frame_loss(&frame(0x0, 0x0, 0, &[0; 10])[..12], 1),
            None
        );
    }

    #[tokio::test]
    async fn same_http2_stream_id_is_isolated_between_connections() {
        fn exchange(handle: &str, model: &str, response_id: &str) -> Vec<Event> {
            let mut request_encoder = HpackEncoder::new();
            let mut response_encoder = HpackEncoder::new();
            let mut request = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
            request.extend(frame(
                0x1,
                0x4,
                1,
                &request_encoder.encode([
                    (&b":method"[..], &b"POST"[..]),
                    (&b":authority"[..], &b"api.example.test"[..]),
                    (&b":path"[..], &b"/v1/chat/completions"[..]),
                ]),
            ));
            request.extend(frame(
                0x0,
                0x1,
                1,
                format!("{{\"model\":\"{model}\"}}").as_bytes(),
            ));
            let mut response = frame(
                0x1,
                0x4,
                1,
                &response_encoder.encode([
                    (&b":status"[..], &b"200"[..]),
                    (&b"content-type"[..], &b"application/json"[..]),
                ]),
            );
            response.extend(frame(
                0x0,
                0x1,
                1,
                format!("{{\"id\":\"{response_id}\"}}").as_bytes(),
            ));
            vec![
                ssl_event_on(1, 7, handle, "WRITE/SEND", request),
                ssl_event_on(2, 8, handle, "READ/RECV", response),
            ]
        }

        let mut input_events = exchange("0xh2-a", "model-a", "response-a");
        input_events.extend(exchange("0xh2-b", "model-b", "response-b"));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser
            .process(Box::pin(stream::iter(input_events)))
            .await
            .unwrap()
            .collect()
            .await;

        assert_eq!(output.len(), 4);
        let a = output
            .iter()
            .find(|event| {
                event.data["body"]
                    .as_str()
                    .is_some_and(|body| body.contains("model-a"))
            })
            .unwrap();
        let b = output
            .iter()
            .find(|event| {
                event.data["body"]
                    .as_str()
                    .is_some_and(|body| body.contains("model-b"))
            })
            .unwrap();
        assert_eq!(a.data["stream_id"], 1);
        assert_eq!(b.data["stream_id"], 1);
        assert_ne!(a.data["connection_id"], b.data["connection_id"]);
        assert_ne!(a.data["http_exchange_id"], b.data["http_exchange_id"]);
    }

    #[tokio::test]
    async fn connection_close_flushes_bound_sse_with_explicit_terminal_reason() {
        let request = b"POST /v1/chat/completions HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 2\r\n\r\n{}".to_vec();
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"id\":\"chatcmpl-close\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n".to_vec();
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_on(1, 7, "0xclose", "WRITE/SEND", request),
            ssl_event_on(2, 8, "0xclose", "READ/RECV", response),
            ssl_close_on(3, 9, "0xclose"),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let parsed = parser.process(input).await.unwrap();
        let mut sse = SSEProcessor::new();
        let output: Vec<Event> = sse.process(parsed).await.unwrap().collect().await;

        let request = output
            .iter()
            .find(|event| event.data["message_type"] == "request")
            .unwrap();
        let response = output
            .iter()
            .find(|event| event.source == "sse_processor")
            .unwrap();
        assert_eq!(response.data["text_content"], "partial");
        assert_eq!(response.data["completion_reason"], "closed");
        assert_eq!(
            request.data["http_exchange_id"],
            response.data["http_exchange_id"]
        );
    }

    #[tokio::test]
    async fn idle_connection_reuse_terminates_old_generation_before_new_request() {
        let request = |model: &str| {
            let body = format!("{{\"model\":\"{model}\"}}");
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        };
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_on(1, 7, "0xidle", "WRITE/SEND", request("old")),
            ssl_event_on(600_002, 8, "0xidle", "WRITE/SEND", request("new")),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;

        assert_eq!(output.len(), 4);
        assert_eq!(output[3].data["completion_reason"], "capture_end");
        assert_eq!(output[1].source, "http_correlation");
        assert_eq!(output[1].data["completion_reason"], "timeout");
        assert_eq!(
            output[0].data["http_exchange_id"],
            output[1].data["http_exchange_id"]
        );
        assert_ne!(
            output[0].data["connection_id"],
            output[2].data["connection_id"]
        );
        assert_eq!(output[2].data["connection_generation"], 1);
    }

    #[tokio::test]
    async fn http2_gzip_sse_capture_pipeline_reaches_materialized_view() {
        let mut request_encoder = HpackEncoder::new();
        let mut response_encoder = HpackEncoder::new();
        let request_headers = [
            (&b":method"[..], &b"POST"[..]),
            (&b":scheme"[..], &b"https"[..]),
            (&b":authority"[..], &b"api.openai.com"[..]),
            (&b":path"[..], &b"/v1/chat/completions"[..]),
        ];
        let response_headers = [
            (&b":status"[..], &b"200"[..]),
            (&b"content-type"[..], &b"text/event-stream"[..]),
            (&b"content-encoding"[..], &b"gzip"[..]),
        ];
        let request_body = br#"{"model":"gpt-test","metadata":{"session_id":"sess-h2"}}"#;
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(
            b"data: {\"choices\":[{\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":5}}\n\ndata: [DONE]\n\n",
        )
        .unwrap();
        let response_body = gzip.finish().unwrap();

        let mut request_bytes = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        request_bytes.extend(frame(0x1, 0x4, 1, &request_encoder.encode(request_headers)));
        request_bytes.extend(frame(0x0, 0x1, 1, request_body));

        let mut response_bytes = Vec::new();
        response_bytes.extend(frame(
            0x1,
            0x4,
            1,
            &response_encoder.encode(response_headers),
        ));
        response_bytes.extend(frame(0x0, 0x1, 1, &response_body));

        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event(1, "WRITE/SEND", request_bytes),
            ssl_event(2, "READ/RECV", response_bytes),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let parsed = parser.process(input).await.unwrap();
        let mut decompressor = HTTPDecompressor::new();
        let decompressed = decompressor.process(parsed).await.unwrap();
        let mut sse = SSEProcessor::new();
        let output: Vec<Event> = sse.process(decompressed).await.unwrap().collect().await;

        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["message_type"], "request");
        assert_eq!(output[1].source, "sse_processor");
        assert_eq!(output[1].data["status_code"], 200);

        let mut view = MaterializedView::new();
        for event in output {
            view.ingest_event(&event).unwrap();
        }
        let snapshot = view.export_snapshot(crate::model::SnapshotOptions { audit_limit: 0 });
        assert_eq!(snapshot.summary.llm_calls, 1);
        assert_eq!(snapshot.summary.token_usage_rows, 1);
        assert_eq!(snapshot.summary.input_tokens, 2);
        assert_eq!(snapshot.summary.output_tokens, 5);
        assert_eq!(snapshot.summary.total_tokens, 7);
        let calls = view.llm_call_rows(10);
        assert_eq!(calls[0].status, "complete");
        assert_eq!(calls[0].session_id.as_deref(), Some("sess-h2"));
        assert_eq!(calls[0].call_kind.as_deref(), Some("chat"));
        assert_eq!(calls[0].finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn rejects_non_http2_frames() {
        assert!(parse_http2_frames(b"GET / HTTP/1.1\r\n\r\n").is_none());
    }

    #[test]
    fn http1_chunked_body_waits_for_trailers_and_decodes_payload() {
        let message = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nx-checksum: ok\r\n\r\n";
        assert!(matches!(
            scan_http1_message(&message[..message.len() - 2], false, false),
            Http1Scan::Incomplete
        ));

        let Http1Scan::Complete {
            message: parsed,
            consumed,
            ..
        } = scan_http1_message(message, false, false)
        else {
            panic!("complete chunked message must scan");
        };
        assert_eq!(consumed, message.len());
        assert_eq!(parsed.body.as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn http1_informational_and_head_responses_do_not_shift_fifo() {
        let requests = b"HEAD /one HTTP/1.1\r\n\r\nGET /two HTTP/1.1\r\n\r\n";
        let responses = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 123\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n";
        let mut parser = HTTPParser::new();
        let output: Vec<_> = parser
            .process(Box::pin(stream::iter(vec![
                ssl_event(1, "WRITE/SEND", requests.to_vec()),
                ssl_event(2, "READ/RECV", responses.to_vec()),
            ])))
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(output.len(), 5);
        assert_eq!(output[2].data["message_type"], "informational_response");
        assert_eq!(output[2].data["end_stream"], false);
        assert_eq!(
            output[0].data["http_exchange_id"],
            output[3].data["http_exchange_id"]
        );
        assert_eq!(
            output[1].data["http_exchange_id"],
            output[4].data["http_exchange_id"]
        );
        assert_eq!(output[3].data["has_body"], false);
        // `bodyless` says the framing declared no body, so a reader need not
        // infer it from a zero length or mistake it for a truncated capture.
        assert_eq!(
            output[0].data["bodyless"], true,
            "HEAD request declares no body"
        );
        assert!(
            output[1].data.get("bodyless").is_none(),
            "an ordinary GET carries no such flag"
        );
        assert_eq!(output[2].data["bodyless"], true, "1xx");
        assert_eq!(output[3].data["bodyless"], true, "response to a HEAD");
        assert_eq!(output[4].data["bodyless"], true, "204");
    }

    #[tokio::test]
    async fn http1_gzip_body_keeps_binary_bytes_across_tls_fragments() {
        let body = "{\"model\":\"模型\",\"usage\":{\"total_tokens\":5}}";
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(body.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut response = format!("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n", compressed.len()).into_bytes();
        response.extend(&compressed);
        response.extend(b"\r\n0\r\n\r\n");
        let split = response.len() - 8;
        let mut parser = HTTPParser::new();
        let input = parser
            .process(Box::pin(stream::iter(vec![
                ssl_event(1, "READ/RECV", response[..split].to_vec()),
                ssl_event(2, "READ/RECV", response[split..].to_vec()),
            ])))
            .await
            .unwrap();
        let output: Vec<_> = HTTPDecompressor::new()
            .process(input)
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["body"], body);
        assert_eq!(output[0].data["capture_fragment_count"], 2);
        assert_eq!(output[0].data["capture_captured_len"], response.len());
    }

    #[tokio::test]
    async fn capture_loss_stops_pairing_and_terminal_counter_reaches_view() {
        for final_counter_only in [false, true] {
            let request = ssl_event(
                1,
                "WRITE/SEND",
                b"POST /v1/messages HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}".to_vec(),
            );
            let mut loss = if final_counter_only {
                Event::new_with_timestamp(
                    2,
                    "ssl".into(),
                    9000,
                    "sslsniff".into(),
                    json!({"function":"CAPTURE_LOSS"}),
                )
            } else {
                ssl_event(
                    2,
                    "READ/RECV",
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec(),
                )
            };
            loss.data["ringbuf_reserve_failures"] = json!(1);
            let mut parser = HTTPParser::new();
            let output: Vec<_> = parser
                .process(Box::pin(stream::iter(vec![request, loss])))
                .await
                .unwrap()
                .collect()
                .await;
            assert!(
                !output
                    .iter()
                    .any(|event| event.data["message_type"] == "response")
            );
            let terminal = output
                .iter()
                .find(|event| event.source == "http_correlation")
                .unwrap();
            assert_eq!(terminal.pid, 4242);
            assert_eq!(terminal.data["completion_reason"], "capture_loss");
            let mut view = MaterializedView::new();
            for event in &output {
                view.ingest_event(event).unwrap();
            }
            let calls = view.llm_call_rows(10);
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].completion_reason.as_deref(), Some("capture_loss"));
            assert_eq!(calls[0].correlation_status.as_deref(), Some("unlinked"));
        }
    }

    #[tokio::test]
    async fn truncated_connection_stays_unlinked_until_close_and_handle_reuse() {
        let request = b"GET / HTTP/1.1\r\n\r\n".to_vec();
        let response = b"HTTP/1.1 204 No Content\r\n\r\n".to_vec();
        let mut partial = ssl_event(2, "READ/RECV", b"HTTP/1.1".to_vec());
        partial.data["truncated"] = json!(true);
        let input = vec![
            ssl_event(1, "WRITE/SEND", request.clone()),
            partial,
            ssl_event(3, "READ/RECV", response.clone()),
            ssl_close_on(4, 7, "0xabc"),
            ssl_event(5, "WRITE/SEND", request),
            ssl_event(6, "READ/RECV", response),
        ];
        let output: Vec<_> = HTTPParser::new()
            .process(Box::pin(stream::iter(input)))
            .await
            .unwrap()
            .collect()
            .await;
        let parsed: Vec<_> = output
            .iter()
            .filter(|event| event.source == "http_parser")
            .collect();
        assert_eq!(parsed.len(), 3);
        assert_ne!(
            parsed[0].data["connection_id"],
            parsed[1].data["connection_id"]
        );
        assert_eq!(
            parsed[1].data["http_exchange_id"],
            parsed[2].data["http_exchange_id"]
        );
    }

    #[tokio::test]
    async fn http2_continuation_tracks_fragment_provenance_and_rst_terminates() {
        let block = HpackEncoder::new().encode([
            (&b":method"[..], &b"POST"[..]),
            (&b":path"[..], &b"/v1/messages"[..]),
        ]);
        let split = block.len() / 2;
        let mut start = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        start.extend(frame(1, 1, 1, &block[..split]));
        let continuation = frame(9, 4, 1, &block[split..]);
        let output: Vec<_> = HTTPParser::new()
            .process(Box::pin(stream::iter(vec![
                ssl_event(1, "WRITE/SEND", start),
                ssl_event(2, "WRITE/SEND", continuation[..5].to_vec()),
                ssl_event(3, "WRITE/SEND", continuation[5..].to_vec()),
                ssl_event(4, "READ/RECV", frame(3, 0, 1, &0u32.to_be_bytes())),
            ])))
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["capture_fragment_count"], 3);
        assert_eq!(output[0].data["capture_seq_start"], 1);
        assert_eq!(output[0].data["capture_seq_end"], 3);
        assert_eq!(output[1].data["completion_reason"], "reset");
        assert_eq!(
            output[0].data["http_exchange_id"],
            output[1].data["http_exchange_id"]
        );
    }

    /// End-of-input finalization adds `http_correlation` terminal records;
    /// the framing tests below only look at parsed HTTP messages.
    fn http_parser_events(events: Vec<Event>) -> Vec<Event> {
        events
            .into_iter()
            .filter(|event| event.source == "http_parser")
            .collect()
    }

    /// An SSL record without TLS transport identity, as produced by rustls
    /// captures (Codex, Grok) and by traces recorded before #210. These use the
    /// per-thread legacy connection key.
    fn ssl_event_legacy(timestamp: u64, function: &str, bytes: Vec<u8>) -> Event {
        let mut event = ssl_event(timestamp, function, bytes);
        if let Some(data) = event.data.as_object_mut() {
            data.remove("transport_handle");
            data.remove("process_start_ns");
            data.remove("tls_library");
        }
        event
    }

    // ---- Behavior ported from master (#226): strict HTTP/1 framing, HPACK recovery ----

    #[test]
    fn loona_hpack_rejects_malformed_size_updates_without_panicking() {
        for block in [
            &[0x3f][..],
            &[0x3f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f][..],
        ] {
            assert!(
                HpackDecoder::new().decode(block).is_err(),
                "block: {block:02x?}"
            );
        }

        let headers = HpackDecoder::new().decode(&[0x82, 0x84]).unwrap();
        assert_eq!(
            headers,
            vec![
                (b":method".to_vec(), b"GET".to_vec()),
                (b":path".to_vec(), b"/".to_vec())
            ]
        );
    }

    #[test]
    fn loona_hpack_handles_short_arbitrary_blocks_without_panicking() {
        let mut seed = 0x1234_5678_u32;
        for len in 1..=8 {
            for _ in 0..32 {
                let block: Vec<u8> = (0..len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        (seed >> 24) as u8
                    })
                    .collect();
                let result = std::panic::catch_unwind(|| HpackDecoder::new().decode(&block));
                assert!(result.is_ok(), "block: {block:02x?}");
            }
        }
    }

    #[tokio::test]
    async fn http2_hpack_uses_exact_ssl_bytes_when_json_text_changes_utf8() {
        let mut encoder = HpackEncoder::new();
        let header_block = encoder.encode([
            (&b":method"[..], &b"GET"[..]),
            (&b":path"[..], &b"/status"[..]),
            (&b"x-note"[..], &b"caf\xc3\xa9"[..]),
        ]);
        assert!(header_block.windows(2).any(|bytes| bytes == b"\xc3\xa9"));
        let bytes = frame(0x1, 0x5, 1, &header_block);
        // The userspace JSON encoder keeps valid UTF-8 pairs as one character.
        // Its data string therefore cannot reconstruct the original HPACK bytes.
        let text = String::from_utf8_lossy(&bytes).to_string();
        let event = Event::new_with_timestamp(
            1,
            "ssl".to_string(),
            4242,
            "node".to_string(),
            json!({
                "tid": 7,
                "function": "WRITE/SEND",
                "data": text,
                "data_hex": hex::encode(&bytes),
            }),
        );
        let input: EventStream = Box::pin(stream::iter(vec![event]));
        let mut parser = HTTPParser::new();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);

        assert_eq!(output.len(), 1);
        assert_eq!(output[0].source, "http_parser");
        assert_eq!(output[0].data["path"], "/status");
        assert_eq!(output[0].data["headers"]["x-note"], "café");
    }

    #[tokio::test]
    async fn malformed_hpack_size_update_does_not_stop_later_http2_capture() {
        let malformed = frame(0x1, 0x5, 1, &[0x3f]);
        let valid = frame(0x1, 0x5, 3, &[0x82, 0x84]);
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", malformed),
            ssl_event_legacy(2, "WRITE/SEND", valid),
        ]));
        let mut parser = HTTPParser::new();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);

        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["message_type"], "request");
        assert_eq!(output[0].data["path"], "/");
        assert_eq!(output[0].data["headers"][":method"], "GET");
    }

    #[tokio::test]
    async fn malformed_hpack_after_indexing_does_not_poison_later_streams() {
        let mut encoder = HpackEncoder::new();
        let mut block = encoder.encode([(&b"x-temp"[..], &b"value"[..])]);
        assert_eq!(block[0], 0x40); // This entry is indexed before the error.
        block.push(0x3f); // Truncated dynamic-table-size update.
        let malformed = frame(0x1, 0x5, 1, &block);
        let stale_dynamic_index = frame(0x1, 0x5, 3, &[0xbe]);
        let valid = frame(0x1, 0x5, 5, &[0x82, 0x84]);
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", malformed),
            ssl_event_legacy(2, "WRITE/SEND", stale_dynamic_index),
            ssl_event_legacy(3, "WRITE/SEND", valid),
        ]));
        let mut parser = HTTPParser::new();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);

        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["message_type"], "request");
        assert_eq!(output[0].data["path"], "/");
        assert_eq!(output[0].data["headers"][":method"], "GET");
    }

    #[tokio::test]
    async fn reassembles_split_http1_codex_request_into_llm_call() {
        // Codex 0.153 posts ~40KB /v1/responses bodies. OpenSSL/rustls emit
        // 8-16KB records, so the first chunk is not valid JSON and used to
        // be dropped before llm_calls/audit_events were written.
        let prompt = "agentsight mock prompt collect this exact text";
        let body = json!({
            "model": "gpt-agentsight-mock",
            "input": [{"role": "user", "content": prompt}],
        })
        .to_string();
        let header = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n\
    Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut raw = header.into_bytes();
        raw.extend(body.as_bytes());
        let first = raw.len() / 3;
        let second = first * 2;
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "READ/RECV", raw[..first].to_vec()),
            ssl_event_legacy(2, "READ/RECV", raw[first..second].to_vec()),
            ssl_event_legacy(3, "READ/RECV", raw[second..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);

        assert_eq!(output.len(), 1);
        assert_eq!(output[0].source, "http_parser");
        assert_eq!(output[0].data["path"], "/v1/responses");
        assert!(output[0].data["body"].as_str().unwrap().contains(prompt));

        let mut view = MaterializedView::new();
        view.ingest_event(&output[0]).unwrap();
        let calls = view.llm_call_rows(10);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].path.as_deref(), Some("/v1/responses"));
        assert!(calls[0].request.to_string().contains(prompt));
        let snapshot = view.export_snapshot(crate::model::SnapshotOptions { audit_limit: 8 });
        assert!(
            snapshot
                .audit_events
                .iter()
                .any(|event| event.audit_type == "llm"
                    && event.action.as_deref() == Some("request")
                    && event.details.to_string().contains(prompt))
        );
    }

    #[tokio::test]
    async fn http1_segmented_body_emits_only_when_content_length_reached() {
        let body = r#"{"model":"gpt-4","messages":[{"role":"user","content":"boundary probe"}]}"#
            .to_string();
        let raw = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: api.openai.com\r\n\
    Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        let first = raw.len() / 3;
        let second = first * 2;
        let parts = [
            raw[..first].to_vec(),
            raw[first..second].to_vec(),
            raw[second..].to_vec(),
        ];

        for count in 1..parts.len() {
            let events: Vec<Event> = parts[..count]
                .iter()
                .enumerate()
                .map(|(i, chunk)| ssl_event_legacy(i as u64 + 1, "WRITE/SEND", chunk.clone()))
                .collect();
            let input: EventStream = Box::pin(stream::iter(events));
            let mut parser = HTTPParser::new().disable_raw_data();
            let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
            let output = http_parser_events(output);
            assert_eq!(
                output.len(),
                0,
                "no event may be emitted before Content-Length bytes arrive"
            );
        }

        let events: Vec<Event> = parts
            .iter()
            .enumerate()
            .map(|(i, chunk)| ssl_event_legacy(i as u64 + 1, "WRITE/SEND", chunk.clone()))
            .collect();
        let input: EventStream = Box::pin(stream::iter(events));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["path"], "/v1/chat/completions");
        assert_eq!(output[0].data["body"].as_str().unwrap(), body);
    }

    #[tokio::test]
    async fn http1_pipelined_buffer_emits_every_complete_message() {
        let first_body =
            r#"{"model":"gpt-4","messages":[{"role":"user","content":"first"}]}"#.to_string();
        let second_body =
            r#"{"model":"gpt-4","messages":[{"role":"user","content":"second"}]}"#.to_string();
        let raw = format!(
            "POST /first HTTP/1.1\r\nHost: api.openai.com\r\nContent-Length: {}\r\n\r\n{first_body}\
    POST /second HTTP/1.1\r\nHost: api.openai.com\r\nContent-Length: {}\r\n\r\n{second_body}",
            first_body.len(),
            second_body.len()
        )
        .into_bytes();

        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_legacy(
            1,
            "WRITE/SEND",
            raw.clone(),
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["path"], "/first");
        assert_eq!(
            output[0].data["body"].as_str().unwrap(),
            first_body,
            "first message body must be exactly the declared Content-Length"
        );
        assert_eq!(output[1].data["path"], "/second");
        assert_eq!(
            output[1].data["body"].as_str().unwrap(),
            second_body,
            "second message body must be exactly the declared Content-Length"
        );

        // Split the second message across a TLS chunk boundary: the tail of
        // the first chunk is retained under the same stream key and the
        // message only completes once the remaining bytes arrive.
        let split_at = raw.len() - second_body.len() / 2;
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", raw[..split_at].to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", raw[split_at..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["path"], "/first");
        assert_eq!(output[0].data["body"].as_str().unwrap(), first_body);
        assert_eq!(output[1].data["path"], "/second");
        assert_eq!(
            output[1].data["body"].as_str().unwrap(),
            second_body,
            "split tail must complete from retained bytes plus later chunk"
        );
    }

    #[tokio::test]
    async fn http1_strict_content_length_holds_complete_json_with_trailing_whitespace() {
        // Declared Content-Length includes trailing legal whitespace bytes,
        // so the JSON body is syntactically complete before the declared
        // length is reached. A complete JSON body must not override the
        // declared Content-Length: nothing may emit before the final byte,
        // and a stream that ends short must emit nothing at all.
        let json_body =
            r#"{"model":"gpt-4","messages":[{"role":"user","content":"strict tail"}]}"#.to_string();
        let body = format!("{json_body} \n");
        assert!(serde_json::from_str::<serde_json::Value>(&json_body).is_ok());
        assert!(
            body.strip_prefix(&json_body)
                .is_some_and(|trailing| trailing.bytes().all(|b| b.is_ascii_whitespace()))
        );

        let raw = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: api.openai.com\r\n\
    Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();

        // No event before the final declared byte arrives (also EOF
        // short-body: the stream ends under the declared Content-Length).
        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_legacy(
            1,
            "WRITE/SEND",
            raw[..raw.len() - 1].to_vec(),
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(
            output.len(),
            0,
            "complete JSON must not override the declared Content-Length"
        );

        // Exactly one event after the final declared byte arrives.
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", raw[..raw.len() - 1].to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", raw[raw.len() - 1..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["path"], "/v1/chat/completions");
        assert_eq!(output[0].data["body"].as_str().unwrap(), body);
    }

    #[tokio::test]
    async fn http1_no_content_length_requests_end_at_header_end() {
        // Two GETs without Content-Length pipelined in one record: each
        // message ends at its header terminator, so neither swallows the
        // other's bytes as a body.
        let raw = b"GET /one HTTP/1.1\r\nHost: api.openai.com\r\n\r\n\
    GET /two HTTP/1.1\r\nHost: api.openai.com\r\n\r\n";
        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_legacy(
            1,
            "WRITE/SEND",
            raw.to_vec(),
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);

        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["path"], "/one");
        assert_eq!(output[1].data["path"], "/two");
        assert_eq!(output[0].data["has_body"], false);
        assert_eq!(output[1].data["has_body"], false);
    }

    #[tokio::test]
    async fn http1_close_at_chunk_boundary_preserves_correlated_partial_response() {
        let request = b"GET /events HTTP/1.1\r\nHost: api.example.test\r\n\r\n".to_vec();
        // Not `text/event-stream`: an SSE response is bound and flushed by the
        // SSE stream itself, so this case must reach the plain chunked reader.
        let body = b"{\"type\":\"message_stop\"}";
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response.extend_from_slice(b"\r\n");

        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_on(1, 7, "0xchunkclose", "WRITE/SEND", request),
            ssl_event_on(2, 8, "0xchunkclose", "READ/RECV", response),
            ssl_close_on(3, 9, "0xchunkclose"),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let events: Vec<Event> = parser.process(input).await.unwrap().collect().await;

        let request = events
            .iter()
            .find(|event| event.data["message_type"] == "request")
            .unwrap();
        let responses: Vec<_> = events
            .iter()
            .filter(|event| event.data["message_type"] == "response")
            .collect();
        assert_eq!(responses.len(), 1);
        let response = responses[0];
        assert_eq!(response.data["http_exchange_id"], request.data["http_exchange_id"]);
        assert_eq!(response.data["body"].as_str(), Some(std::str::from_utf8(body).unwrap()));
        assert_eq!(response.data["completion_reason"], "closed");
        assert_eq!(response.data["end_stream"], false);
        assert_eq!(response.data["body_truncated"], true);
        assert_eq!(response.data["body_truncation_reason"], "closed_before_last_chunk");
        assert_eq!(response.data["body_captured_bytes"], body.len());
        assert!(response.data["raw_data"].is_null());
        assert!(!events.iter().any(|event| {
            event.source == "http_correlation"
                && event.data["http_exchange_id"] == request.data["http_exchange_id"]
                && event.data["message_type"] != "request"
        }));
    }

    #[tokio::test]
    async fn http1_close_inside_chunk_still_reports_unanswered_exchange() {
        let request = b"GET /events HTTP/1.1\r\nHost: api.example.test\r\n\r\n".to_vec();
        let response = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel".to_vec();
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_on(1, 7, "0xchunkcut", "WRITE/SEND", request),
            ssl_event_on(2, 8, "0xchunkcut", "READ/RECV", response),
            ssl_close_on(3, 9, "0xchunkcut"),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let events: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        assert!(!events.iter().any(|event| event.data["message_type"] == "response"));
        assert!(events.iter().any(|event| {
            event.source == "http_correlation"
                && event.data["completion_reason"] == "closed"
                && event.data["http_exchange_id"].is_string()
        }));
    }

    async fn closed_content_length_events(response: &[u8]) -> Vec<Event> {
        let request =
            b"GET /zen HTTP/1.1\r\nHost: api.github.com\r\nConnection: close\r\n\r\n".to_vec();
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_on(1, 7, "0xlenclose", "WRITE/SEND", request),
            ssl_event_on(2, 8, "0xlenclose", "READ/RECV", response.to_vec()),
            ssl_close_on(3, 9, "0xlenclose"),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        parser.process(input).await.unwrap().collect().await
    }

    fn assert_closed_content_length_response(events: &[Event], body: &str) {
        let request = events
            .iter()
            .find(|event| event.data["message_type"] == "request")
            .unwrap();
        let responses: Vec<_> = events
            .iter()
            .filter(|event| event.data["message_type"] == "response")
            .collect();
        assert_eq!(responses.len(), 1);
        let response = responses[0];
        assert_eq!(response.data["http_exchange_id"], request.data["http_exchange_id"]);
        assert_eq!(response.data["status_code"], 403);
        assert_eq!(response.data["body"].as_str().unwrap_or(""), body);
        assert_eq!(response.data["completion_reason"], "closed");
        assert_eq!(response.data["end_stream"], false);
        assert_eq!(response.data["body_truncated"], true);
        assert_eq!(response.data["body_truncation_reason"], "closed_before_content_length");
        assert_eq!(response.data["body_captured_bytes"], body.len());
        assert!(response.data["raw_data"].is_null());
        // The exchange is answered: no unanswered terminal record and no
        // uncorrelated partial evidence is left for it.
        assert!(!events.iter().any(|event| {
            event.source == "http_correlation"
                && event.data["http_exchange_id"] == request.data["http_exchange_id"]
                && event.data["message_type"] != "request"
        }));
        assert!(!events
            .iter()
            .any(|event| event.data["completion_reason"] == "partial"));
    }

    #[tokio::test]
    async fn http1_close_after_content_length_head_keeps_correlated_status() {
        let head = b"HTTP/1.1 403 rate limit exceeded\r\nContent-Type: application/json\r\n\
    Content-Length: 280\r\n\r\n";
        let events = closed_content_length_events(head).await;
        assert_closed_content_length_response(&events, "");
    }

    #[tokio::test]
    async fn http1_close_inside_content_length_body_keeps_captured_prefix() {
        let response = b"HTTP/1.1 403 rate limit exceeded\r\nContent-Type: application/json\r\n\
    Content-Length: 280\r\n\r\n{\"message\":\"API rate";
        let events = closed_content_length_events(response).await;
        assert_closed_content_length_response(&events, "{\"message\":\"API rate");
    }

    #[tokio::test]
    async fn http1_close_inside_content_length_head_stays_partial() {
        let events =
            closed_content_length_events(b"HTTP/1.1 403 rate limit exceeded\r\nContent-Len").await;
        assert!(!events.iter().any(|event| event.data["message_type"] == "response"));
        assert!(events
            .iter()
            .any(|event| event.data["completion_reason"] == "partial"));
        assert!(events.iter().any(|event| {
            event.source == "http_correlation"
                && event.data["completion_reason"] == "closed"
                && event.data["http_exchange_id"].is_string()
        }));
    }

    #[tokio::test]
    async fn http1_split_chunked_completes_incrementally_with_pipelined_next() {
        let chunked_body = "5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let raw = format!(
            "POST /upload HTTP/1.1\r\nHost: api.openai.com\r\n\
    Transfer-Encoding: chunked\r\n\r\n{chunked_body}\
    GET /next HTTP/1.1\r\nHost: api.openai.com\r\n\r\n"
        )
        .into_bytes();

        // Whole record at once: the chunked request completes at its zero
        // chunk + trailer terminator and the pipelined GET parses right after.
        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_legacy(
            1,
            "WRITE/SEND",
            raw.clone(),
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["path"], "/upload");
        // The parser removes transfer framing, so the body is already decoded.
        assert_eq!(output[0].data["is_chunked"], false);
        assert_eq!(
            output[0].data["body"].as_str().unwrap(),
            "hello world",
            "chunked body must be decoded through the zero chunk"
        );
        assert_eq!(output[1].data["path"], "/next");

        // Split across a TLS record inside the last chunk's data: the chunked
        // message must not emit until the zero chunk and trailer terminator
        // arrive, then the pipelined GET must still parse from the remainder.
        let split_at = raw
            .windows(3)
            .position(|window| window == b"0\r\n")
            .unwrap()
            - 4; // inside " world"
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", raw[..split_at].to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", raw[split_at..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["path"], "/upload");
        assert_eq!(output[0].data["body"].as_str().unwrap(), "hello world");
        assert_eq!(output[1].data["path"], "/next");

        // When the final empty line after the zero chunk straddles the record
        // boundary, its leading CRLF completes the pending message before the
        // pipelined request. It is not an offset-zero resynchronization point.
        let split_at = raw
            .windows(8)
            .position(|window| window == b"0\r\n\r\nGET")
            .unwrap()
            + 3; // after "0\r\n"
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", raw[..split_at].to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", raw[split_at..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["path"], "/upload");
        assert_eq!(output[0].data["body"].as_str().unwrap(), "hello world");
        assert_eq!(output[1].data["path"], "/next");
    }

    #[tokio::test]
    async fn http1_chunked_waits_for_complete_trailer_section() {
        let chunked_body = "1\r\na\r\n0\r\nX-Checksum: one\r\nX-Trace: two\r\n\r\n";
        let raw = format!(
            "POST /trailers HTTP/1.1\r\nHost: api.openai.com\r\n\
    Transfer-Encoding: chunked\r\n\r\n{chunked_body}\
    GET /next HTTP/1.1\r\nHost: api.openai.com\r\n\r\n"
        )
        .into_bytes();
        let split_at = raw
            .windows(b"X-Trace".len())
            .position(|window| window == b"X-Trace")
            .unwrap();
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", raw[..split_at].to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", raw[split_at..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);

        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["path"], "/trailers");
        assert_eq!(output[0].data["body"].as_str().unwrap(), "a");
        assert_eq!(output[1].data["path"], "/next");
    }

    #[tokio::test]
    async fn http1_malformed_or_overflowing_framing_drops_state() {
        // Non-hex chunk size: the message is malformed, nothing emits, and the
        // pending state is dropped so a later request on the same key can parse.
        let malformed = b"POST /bad HTTP/1.1\r\nHost: api.openai.com\r\n\
    Transfer-Encoding: chunked\r\n\r\nzz\r\n";
        let recovered = b"GET /after HTTP/1.1\r\nHost: api.openai.com\r\n\r\n";
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", malformed.to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", recovered.to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["path"], "/after");

        // Chunk size that overflows usize: also malformed, state dropped.
        let overflow = b"POST /big HTTP/1.1\r\nHost: api.openai.com\r\n\
    Transfer-Encoding: chunked\r\n\r\nFFFFFFFFFFFFFFFFFFFFF\r\n";
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", overflow.to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", recovered.to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["path"], "/after");

        // Content-Length that overflows the header/body offset math: malformed,
        // state dropped, recovery still works.
        let cl_overflow = b"POST /huge HTTP/1.1\r\nHost: api.openai.com\r\n\
    Content-Length: 184467440737095516150\r\n\r\n";
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", cl_overflow.to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", recovered.to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["path"], "/after");
    }

    #[tokio::test]
    async fn http1_content_length_rejects_malformed_and_conflicting_values() {
        let recovered = b"GET /after HTTP/1.1\r\nHost: api.openai.com\r\n\r\n";
        let invalid_messages: [&[u8]; 3] = [
            b"POST /signed HTTP/1.1\r\nHost: api.openai.com\r\n\
    Content-Length: +4\r\n\r\ntest",
            b"POST /overflow HTTP/1.1\r\nHost: api.openai.com\r\n\
    Content-Length: 184467440737095516150\r\n\r\n",
            b"POST /conflict HTTP/1.1\r\nHost: api.openai.com\r\n\
    Content-Length: 4\r\nContent-Length: 5\r\n\r\ntest!",
        ];

        for invalid in invalid_messages {
            let input: EventStream = Box::pin(stream::iter(vec![
                ssl_event_legacy(1, "WRITE/SEND", invalid.to_vec()),
                ssl_event_legacy(2, "WRITE/SEND", recovered.to_vec()),
            ]));
            let mut parser = HTTPParser::new().disable_raw_data();
            let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
            let output = http_parser_events(output);
            assert_eq!(output.len(), 1);
            assert_eq!(output[0].data["path"], "/after");
        }

        // Identical duplicate values, including a comma-combined field, are
        // unambiguous and retain the exact body boundary.
        let valid = b"POST /same HTTP/1.1\r\nHost: api.openai.com\r\n\
    Content-Length: 4\r\nContent-Length: 4, 4\r\n\r\ntest\
    GET /next HTTP/1.1\r\nHost: api.openai.com\r\n\r\n";
        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_legacy(
            1,
            "WRITE/SEND",
            valid.to_vec(),
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["path"], "/same");
        assert_eq!(output[0].data["body"], "test");
        assert_eq!(output[0].data["content_length"], 4);
        assert_eq!(output[1].data["path"], "/next");
    }

    #[tokio::test]
    async fn http1_close_delimited_response_keeps_http_looking_body_bytes() {
        let body = "prefix\r\nGET /not-a-pipeline HTTP/1.1\r\nHost: body.example\r\n\r\n";
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{body}"
        )
        .into_bytes();
        let input: EventStream =
            Box::pin(stream::iter(vec![ssl_event_legacy(1, "READ/RECV", raw)]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);

        assert_eq!(output.len(), 1);
        assert_eq!(output[0].data["message_type"], "response");
        assert_eq!(output[0].data["body"].as_str().unwrap(), body);
    }

    #[tokio::test]
    async fn http1_many_pipelined_requests_emit_in_order() {
        let mut raw = Vec::new();
        for i in 0..10 {
            raw.extend_from_slice(
                format!("GET /page{i} HTTP/1.1\r\nHost: api.openai.com\r\n\r\n").as_bytes(),
            );
        }

        // All ten in one record.
        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_legacy(
            1,
            "WRITE/SEND",
            raw.clone(),
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 10);
        for (i, event) in output.iter().enumerate() {
            assert_eq!(event.data["path"], format!("/page{i}"));
        }

        // Last request split across a record boundary, inside its headers.
        let split_at = raw.len() - 10;
        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", raw[..split_at].to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", raw[split_at..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);
        assert_eq!(output.len(), 10);
        for (i, event) in output.iter().enumerate() {
            assert_eq!(event.data["path"], format!("/page{i}"));
        }
    }

    #[tokio::test]
    async fn http1_direction_keys_isolate_request_and_response_streams() {
        // Same pid/tid, opposite directions: interleaved partial records must
        // accumulate under separate keys and complete independently.
        let request_body = "abcdefghijklmnopqrstuvwxyz012345";
        let response_body = "ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";
        assert_eq!(request_body.len(), 32);
        assert_eq!(response_body.len(), 32);
        let request = format!(
            "POST /chat HTTP/1.1\r\nHost: api.openai.com\r\n\
    Content-Length: 32\r\n\r\n{request_body}"
        )
        .into_bytes();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
    Content-Length: 32\r\n\r\n{response_body}"
        )
        .into_bytes();
        let cut_req = request.len() - 16; // split inside the body
        let cut_resp = response.len() - 16;

        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", request[..cut_req].to_vec()),
            ssl_event_legacy(2, "READ/RECV", response[..cut_resp].to_vec()),
            ssl_event_legacy(3, "WRITE/SEND", request[cut_req..].to_vec()),
            ssl_event_legacy(4, "READ/RECV", response[cut_resp..].to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let output = http_parser_events(output);

        assert_eq!(output.len(), 2);
        assert_eq!(output[0].data["message_type"], "request");
        assert_eq!(output[0].data["path"], "/chat");
        assert_eq!(output[0].data["body"].as_str().unwrap(), request_body);
        assert_eq!(output[1].data["message_type"], "response");
        assert_eq!(output[1].data["status_code"], 200);
        assert_eq!(output[1].data["body"].as_str().unwrap(), response_body);
    }

    fn ssl_event_truncated(timestamp: u64, function: &str, bytes: &[u8]) -> Event {
        Event::new_with_timestamp(
            timestamp,
            "ssl".to_string(),
            4242,
            "node".to_string(),
            json!({
                "tid": 7,
                "function": function,
                "data": bytes_to_ssl_json_string(bytes),
                "data_hex": hex::encode(bytes),
                "truncated": true,
            }),
        )
    }

    // ---- #239: oversized and truncated HTTP/1.1 messages are emitted with a marker ----

    #[tokio::test]
    async fn http1_truncated_event_emits_marked_message_and_recovers() {
        let body = "abcdefghijklmnopqrstuvwxyz012345";
        let raw = format!(
            "POST /chat HTTP/1.1\r\nHost: api.openai.com\r\n\
Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes();
        let recovered = b"GET /after HTTP/1.1\r\nHost: api.openai.com\r\n\r\n";

        // The headers and the first body bytes arrive in an ordinary record
        // and stay pending; the next record carries a few more body bytes but
        // lost its tail inside the capture, so the declared body can never
        // complete. The message is emitted with a truncation marker.
        let header_len = raw.len() - body.len();
        let pending_end = header_len + 8;
        let truncated_end = raw.len() - 10;
        let events = vec![
            ssl_event_legacy(1, "WRITE/SEND", raw[..pending_end].to_vec()),
            ssl_event_truncated(2, "WRITE/SEND", &raw[pending_end..truncated_end]),
            ssl_event_legacy(3, "WRITE/SEND", recovered.to_vec()),
        ];

        let input: EventStream = Box::pin(stream::iter(events));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        // The truncated record is consumed into the marked HTTP event, like any
        // other record that completes a message. The abandoned exchange also
        // gets a terminal `http_correlation` record, which is not an HTTP event.
        let output = http_parser_events(output);
        assert_eq!(output.len(), 2);
        let parsed: Vec<&Event> = output
            .iter()
            .filter(|event| event.source == "http_parser")
            .collect();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].data["path"], "/chat");
        assert_eq!(parsed[0].data["body_truncated"], true);
        assert_eq!(
            parsed[0].data["body_truncation_reason"],
            "capture_truncated"
        );
        assert_eq!(parsed[0].data["content_length"], body.len());
        // The marker reports what was actually retained.
        assert_eq!(parsed[0].data["body_captured_bytes"], body.len() - 10);
        assert_eq!(
            parsed[0].data["body"].as_str().unwrap(),
            &body[..body.len() - 10],
            "body must be exactly the retained prefix"
        );
        assert_eq!(parsed[1].data["path"], "/after");
        assert!(parsed[1].data.get("body_truncated").is_none());
    }

    #[tokio::test]
    async fn http1_cap_overflow_emits_marked_message_and_recovers() {
        // The accumulated buffer crosses the 1MiB cap: the message is emitted
        // with its headers and the body prefix kept (never front-truncated),
        // marked as cut by the size limit, and the next fresh request parses.
        let header =
            "POST /big HTTP/1.1\r\nHost: api.openai.com\r\nContent-Length: 1200000\r\n\r\n";
        let part1 = format!("{header}{}", "a".repeat(900_000)).into_bytes();
        let part2 = vec![b'b'; 300_000];
        let part3 = vec![b'c'; 1000];
        let recovered = b"GET /after HTTP/1.1\r\nHost: api.openai.com\r\n\r\n";
        let overflow_event = ssl_event_legacy(2, "WRITE/SEND", part2);

        let input: EventStream = Box::pin(stream::iter(vec![
            ssl_event_legacy(1, "WRITE/SEND", part1),
            overflow_event,
            // The rest of the oversized body arrives after the cap: ignored.
            ssl_event_legacy(3, "WRITE/SEND", part3),
            ssl_event_legacy(4, "WRITE/SEND", recovered.to_vec()),
        ]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let parsed: Vec<&Event> = output
            .iter()
            .filter(|event| event.source == "http_parser")
            .collect();
        assert_eq!(parsed.len(), 2);
        let big = &parsed[0].data;
        assert_eq!(big["method"], "POST");
        assert_eq!(big["path"], "/big");
        assert_eq!(big["body_truncated"], true);
        assert_eq!(big["body_truncation_reason"], "body_limit");
        assert_eq!(big["content_length"], 1_200_000);
        assert_eq!(
            big["body_captured_bytes"].as_u64().unwrap() as usize,
            MAX_HTTP_BODY_BYTES - header.len()
        );
        assert_eq!(big["has_body"], true);
        assert!(big["body"].as_str().unwrap().starts_with("aaaa"));
        assert!(big["body"].as_str().unwrap().contains("bbbb"));
        assert_eq!(parsed[1].data["path"], "/after");
        assert!(parsed[1].data.get("body_truncated").is_none());
    }

    #[tokio::test]
    async fn http1_single_record_over_the_cap_is_emitted_marked() {
        let header =
            "POST /upload HTTP/1.1\r\nHost: example.test\r\nContent-Length: 2000000\r\n\r\n";
        let raw = format!("{header}{}", "z".repeat(1_500_000)).into_bytes();
        let input: EventStream =
            Box::pin(stream::iter(vec![ssl_event_legacy(1, "WRITE/SEND", raw)]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        assert_eq!(output.len(), 1);
        let data = &output[0].data;
        assert_eq!(data["path"], "/upload");
        assert_eq!(data["body_truncated"], true);
        assert_eq!(data["body_truncation_reason"], "body_limit");
        assert_eq!(data["content_length"], 2_000_000);
        assert_eq!(
            data["body_captured_bytes"].as_u64().unwrap() as usize,
            MAX_HTTP_BODY_BYTES - header.len()
        );
    }

    #[tokio::test]
    async fn http1_truncated_start_record_emits_headers_and_body_prefix() {
        // A 1.5MB request is captured as one SSL record whose tail was lost.
        let header = "POST /v1/messages HTTP/1.1\r\nHost: api.example.test\r\nContent-Type: application/json\r\nContent-Length: 1500000\r\n\r\n";
        let prefix = format!("{header}{{\"big\":\"{}", "x".repeat(1000)).into_bytes();
        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_truncated(
            1,
            "WRITE/SEND",
            &prefix,
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let parsed: Vec<&Event> = output
            .iter()
            .filter(|e| e.source == "http_parser")
            .collect();
        assert_eq!(parsed.len(), 1, "an oversized request must not vanish");
        let data = &parsed[0].data;
        assert_eq!(data["message_type"], "request");
        assert_eq!(data["method"], "POST");
        assert_eq!(data["path"], "/v1/messages");
        assert_eq!(data["headers"]["host"], "api.example.test");
        assert_eq!(data["content_length"], 1_500_000);
        assert_eq!(data["body_truncated"], true);
        assert_eq!(data["body_truncation_reason"], "capture_truncated");
        assert_eq!(data["body_captured_bytes"], prefix.len() - header.len());
        assert_eq!(data["has_body"], true);
    }

    #[tokio::test]
    async fn http1_truncated_record_inside_headers_still_emits_the_message() {
        let prefix = b"POST /v1/upload HTTP/1.1\r\nHost: api.example.test\r\nContent-Len".to_vec();
        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_truncated(
            1,
            "WRITE/SEND",
            &prefix,
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let parsed: Vec<&Event> = output
            .iter()
            .filter(|e| e.source == "http_parser")
            .collect();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].data["path"], "/v1/upload");
        assert_eq!(parsed[0].data["body_truncated"], true);
        assert_eq!(parsed[0].data["body_captured_bytes"], 0);
        assert_eq!(parsed[0].data["has_body"], false);
    }

    #[tokio::test]
    async fn http1_truncated_close_delimited_response_is_marked() {
        let raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\npartial body"
                .to_vec();
        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_truncated(
            1,
            "READ/RECV",
            &raw,
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let parsed: Vec<&Event> = output
            .iter()
            .filter(|e| e.source == "http_parser")
            .collect();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].data["message_type"], "response");
        assert_eq!(parsed[0].data["status_code"], 200);
        assert_eq!(parsed[0].data["body_truncated"], true);
        assert_eq!(parsed[0].data["body"], "partial body");
    }

    #[tokio::test]
    async fn http1_truncated_record_keeps_complete_pipelined_messages_unmarked() {
        let mut raw = b"GET /first HTTP/1.1\r\nHost: a.test\r\n\r\n".to_vec();
        raw.extend_from_slice(
            b"POST /second HTTP/1.1\r\nHost: a.test\r\nContent-Length: 9000\r\n\r\nhead",
        );
        let input: EventStream = Box::pin(stream::iter(vec![ssl_event_truncated(
            1,
            "WRITE/SEND",
            &raw,
        )]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        let parsed: Vec<&Event> = output
            .iter()
            .filter(|e| e.source == "http_parser")
            .collect();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].data["path"], "/first");
        assert!(parsed[0].data.get("body_truncated").is_none());
        assert_eq!(parsed[1].data["path"], "/second");
        assert_eq!(parsed[1].data["body_truncated"], true);
        assert_eq!(parsed[1].data["body_captured_bytes"], 4);
    }

    #[tokio::test]
    async fn http1_complete_messages_carry_no_truncation_fields() {
        let raw = b"POST /ok HTTP/1.1\r\nHost: a.test\r\nContent-Length: 2\r\n\r\nhi".to_vec();
        let input: EventStream =
            Box::pin(stream::iter(vec![ssl_event_legacy(1, "WRITE/SEND", raw)]));
        let mut parser = HTTPParser::new().disable_raw_data();
        let output: Vec<Event> = parser.process(input).await.unwrap().collect().await;
        assert_eq!(output.len(), 1);
        for key in [
            "body_truncated",
            "body_truncation_reason",
            "body_captured_bytes",
        ] {
            assert!(output[0].data.get(key).is_none(), "{key} must be absent");
        }
    }

    // ---- Exact-identity connections: truncation keeps keep-alive connections usable ----

    fn cut_record(mut event: Event, bytes_lost: usize) -> Event {
        event.data["truncated"] = json!(true);
        event.data["bytes_lost"] = json!(bytes_lost);
        event
    }

    fn parsed_http(output: &[Event]) -> Vec<&Event> {
        output
            .iter()
            .filter(|event| event.source == "http_parser")
            .collect()
    }

    async fn run_parser(input: Vec<Event>) -> Vec<Event> {
        HTTPParser::new()
            .disable_raw_data()
            .process(Box::pin(stream::iter(input)))
            .await
            .unwrap()
            .collect()
            .await
    }

    #[tokio::test]
    async fn chunked_response_over_the_cap_is_skipped_by_its_framing() {
        // A non-streaming JSON reply over the 1 MiB cap uses chunked framing.
        // Nothing is lost, so the connection must stay aligned: the rest of
        // the body is followed chunk by chunk, including a record that starts
        // with bytes that look like a response, and the next exchange on the
        // same connection pairs normally.
        let request = |path: &str| {
            format!("POST {path} HTTP/1.1\r\nHost: api.test\r\nContent-Length: 2\r\n\r\n{{}}")
                .into_bytes()
        };
        let header = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
        let chunk = vec![b'a'; 700_000];
        let mut first = header.to_vec();
        first.extend(format!("{:x}\r\n", chunk.len()).into_bytes());
        first.extend(&chunk);
        first.extend(b"\r\n");
        first.extend(format!("{:x}\r\n", chunk.len()).into_bytes());
        first.extend(&chunk[..400_000]);
        // Passes the cap: the rest of the second chunk and the start of a
        // size line, the end of that size line, a record that starts with
        // chunk data looking like a response, then the zero chunk and a
        // trailer split across two records.
        let decoy = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nno";
        let size = format!("{:x}", decoy.len());
        let mut rest = chunk[400_000..].to_vec();
        rest.extend(b"\r\n");
        rest.extend(&size.as_bytes()[..1]);
        let mut size_tail = size.as_bytes()[1..].to_vec();
        size_tail.extend(b"\r\n");
        let mut data = decoy.to_vec();
        data.extend(b"\r\n0\r\nx-check");
        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
        let input = vec![
            ssl_event(1, "WRITE/SEND", request("/v1/big")),
            ssl_event(2, "READ/RECV", first),
            ssl_event(3, "READ/RECV", rest),
            ssl_event(4, "READ/RECV", size_tail),
            ssl_event(5, "READ/RECV", data),
            ssl_event(6, "READ/RECV", b"sum: ok\r\n\r\n".to_vec()),
            ssl_event(7, "WRITE/SEND", request("/v1/next")),
            ssl_event(8, "READ/RECV", ok),
        ];
        let output = run_parser(input).await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 4, "{output:#?}");
        assert_eq!(parsed[1].data["message_type"], "response");
        assert_eq!(parsed[1].data["body_truncated"], true);
        assert_eq!(parsed[1].data["body_truncation_reason"], "body_limit");
        assert_eq!(
            parsed[0].data["http_exchange_id"],
            parsed[1].data["http_exchange_id"]
        );
        assert_eq!(parsed[2].data["path"], "/v1/next");
        assert_eq!(parsed[3].data["body"], "ok");
        assert_eq!(
            parsed[2].data["http_exchange_id"],
            parsed[3].data["http_exchange_id"]
        );
        assert_eq!(
            parsed[2].data["connection_id"],
            parsed[0].data["connection_id"]
        );
        assert!(
            output
                .iter()
                .all(|event| event.source != "http_correlation"),
            "the connection must keep matching: {output:#?}"
        );
    }

    #[tokio::test]
    async fn chunked_response_realigns_after_loss_inside_chunk_data() {
        // The first record of a chunked reply was cut inside the capture, and
        // the lost bytes all fall inside the first chunk's data. The rest of
        // that chunk (which looks like a response) and the zero chunk are
        // followed by their framing, and the next exchange still pairs.
        let request = |path: &str| {
            format!("POST {path} HTTP/1.1\r\nHost: api.test\r\nContent-Length: 2\r\n\r\n{{}}")
                .into_bytes()
        };
        let chunk_len = 300_000;
        let mut first = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        first.extend(format!("{chunk_len:x}\r\n").into_bytes());
        first.extend(vec![b'a'; 2000]);
        let lost = 100_000;
        let mut rest = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nno".to_vec();
        rest.resize(chunk_len - 2000 - lost, b'b');
        rest.extend(b"\r\n0\r\n\r\n");
        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
        let output = run_parser(vec![
            ssl_event(1, "WRITE/SEND", request("/v1/big")),
            cut_record(ssl_event(2, "READ/RECV", first), lost),
            ssl_event(3, "READ/RECV", rest),
            ssl_event(4, "WRITE/SEND", request("/v1/next")),
            ssl_event(5, "READ/RECV", ok),
        ])
        .await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 4, "{output:#?}");
        assert_eq!(parsed[1].data["body_truncated"], true);
        assert_eq!(
            parsed[1].data["body_truncation_reason"],
            "capture_truncated"
        );
        assert_eq!(parsed[2].data["path"], "/v1/next");
        assert_eq!(parsed[3].data["body"], "ok");
        assert_eq!(
            parsed[2].data["http_exchange_id"],
            parsed[3].data["http_exchange_id"]
        );
        assert!(
            output
                .iter()
                .all(|event| event.source != "http_correlation"),
            "the connection must keep matching: {output:#?}"
        );
    }

    #[tokio::test]
    async fn chunked_skip_survives_a_later_loss_inside_chunk_data() {
        // A reply over the cap is being followed by its framing when a later
        // record is cut inside chunk data.
        let header = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let chunk_len = 1_500_000;
        let mut first = header.to_vec();
        first.extend(format!("{chunk_len:x}\r\n").into_bytes());
        first.extend(vec![b'a'; 1_100_000]);
        let lost = 300_000;
        let cut = cut_record(ssl_event(3, "READ/RECV", vec![b'b'; 50_000]), lost);
        let mut tail = vec![b'c'; chunk_len - 1_100_000 - 50_000 - lost];
        tail.extend(b"\r\n0\r\n\r\n");
        let output = run_parser(vec![
            ssl_event(
                1,
                "WRITE/SEND",
                b"GET /big HTTP/1.1\r\nHost: api.test\r\n\r\n".to_vec(),
            ),
            ssl_event(2, "READ/RECV", first),
            cut,
            ssl_event(4, "READ/RECV", tail),
            ssl_event(
                5,
                "WRITE/SEND",
                b"GET /next HTTP/1.1\r\nHost: api.test\r\n\r\n".to_vec(),
            ),
            ssl_event(
                6,
                "READ/RECV",
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            ),
        ])
        .await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 4, "{output:#?}");
        assert_eq!(parsed[1].data["body_truncation_reason"], "body_limit");
        assert_eq!(parsed[3].data["body"], "ok");
        assert_eq!(
            parsed[2].data["http_exchange_id"],
            parsed[3].data["http_exchange_id"]
        );
        assert!(
            output
                .iter()
                .all(|event| event.source != "http_correlation")
        );
    }

    #[tokio::test]
    async fn chunked_loss_that_may_cover_framing_stops_matching() {
        // More bytes were lost than the current chunk had left, so a
        // chunk-size line may be among them.
        let mut first = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        first.extend(b"10\r\n0123");
        let output = run_parser(vec![
            ssl_event(
                1,
                "WRITE/SEND",
                b"GET /a HTTP/1.1\r\nHost: api.test\r\n\r\n".to_vec(),
            ),
            cut_record(ssl_event(2, "READ/RECV", first), 20),
            ssl_event(
                3,
                "WRITE/SEND",
                b"GET /next HTTP/1.1\r\nHost: api.test\r\n\r\n".to_vec(),
            ),
        ])
        .await;
        // The connection stops matching, so `/next` is not parsed.
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 2, "{output:#?}");
        assert_eq!(parsed[1].data["body_truncated"], true);
    }

    #[test]
    fn chunked_skip_loses_only_inside_chunk_data() {
        let mut state = ChunkedSkip::default();
        assert!(matches!(state.feed(b"a\r\n01"), ChunkedSkipStep::More));
        assert!(state.lose(0));
        assert!(!state.lose(9));
        assert!(state.lose(8));
        assert!(matches!(
            state.feed(b"\r\n0\r\n\r\n"),
            ChunkedSkipStep::Done(7)
        ));
        // At a chunk-size line nothing can be lost safely.
        let mut state = ChunkedSkip::default();
        assert!(matches!(state.feed(b"2\r\nab\r\n"), ChunkedSkipStep::More));
        assert!(!state.lose(1));
    }

    #[test]
    fn chunked_skip_rejects_broken_framing() {
        let mut state = ChunkedSkip::default();
        assert!(matches!(
            state.feed(b"3\r\nabcXY\r\n"),
            ChunkedSkipStep::Malformed
        ));
        let mut state = ChunkedSkip::default();
        assert!(matches!(state.feed(b"zz\r\n"), ChunkedSkipStep::Malformed));
        let mut state = ChunkedSkip::default();
        assert!(matches!(
            state.feed(b"3;ext=1\r\nabc\r\n0\r\n\r\nGET"),
            ChunkedSkipStep::Done(19)
        ));
    }

    #[tokio::test]
    async fn exact_connection_survives_a_truncated_large_request_and_still_pairs_responses() {
        // A 1.5 MB request is captured as one record that kept 2000 body bytes.
        let header =
            "POST /v1/messages HTTP/1.1\r\nHost: api.test\r\nContent-Length: 1500000\r\n\r\n";
        let mut first = header.as_bytes().to_vec();
        first.extend(vec![b'x'; 2000]);
        let lost = 1_500_000 - 2000;
        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
        let input = vec![
            cut_record(ssl_event(1, "WRITE/SEND", first), lost),
            ssl_event(2, "READ/RECV", ok.clone()),
            ssl_event(
                3,
                "WRITE/SEND",
                b"GET /next HTTP/1.1\r\nHost: api.test\r\n\r\n".to_vec(),
            ),
            ssl_event(4, "READ/RECV", ok),
        ];
        let output = run_parser(input).await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 4, "{output:#?}");
        assert_eq!(parsed[0].data["path"], "/v1/messages");
        assert_eq!(parsed[0].data["body_truncated"], true);
        assert_eq!(
            parsed[0].data["body_truncation_reason"],
            "capture_truncated"
        );
        assert_eq!(parsed[0].data["body_captured_bytes"], 2000);
        assert_eq!(parsed[0].data["content_length"], 1_500_000);
        assert_eq!(parsed[0].data["completion_reason"], "truncated");
        assert_eq!(parsed[1].data["message_type"], "response");
        assert_eq!(
            parsed[0].data["http_exchange_id"],
            parsed[1].data["http_exchange_id"]
        );
        assert_eq!(parsed[2].data["path"], "/next");
        assert_eq!(parsed[2].data["correlation_status"], "exact");
        assert_eq!(
            parsed[2].data["http_exchange_id"],
            parsed[3].data["http_exchange_id"]
        );
        assert_eq!(
            parsed[0].data["connection_id"],
            parsed[3].data["connection_id"]
        );
        assert!(
            output
                .iter()
                .all(|event| event.source != "http_correlation"),
            "no exchange may be left unlinked: {output:#?}"
        );
    }

    #[tokio::test]
    async fn body_bytes_after_a_truncated_record_are_skipped_by_exact_length() {
        // The request is written in three SSL writes. The first was truncated
        // inside the capture; the other two carry the rest of the declared
        // body and contain text that looks like a request, which must not be
        // parsed as one.
        let header = "POST /upload HTTP/1.1\r\nHost: api.test\r\nContent-Length: 600000\r\n\r\n";
        let mut first = header.as_bytes().to_vec();
        first.extend(vec![b'x'; 2000]);
        let lost = 300_000 - 2000;
        let mut decoy = b"GET /decoy HTTP/1.1\r\nHost: x\r\n\r\n".to_vec();
        decoy.resize(150_000, b'y');
        let input = vec![
            cut_record(ssl_event(1, "WRITE/SEND", first), lost),
            ssl_event(2, "WRITE/SEND", decoy.clone()),
            ssl_event(3, "WRITE/SEND", decoy),
            ssl_event(
                4,
                "WRITE/SEND",
                b"GET /next HTTP/1.1\r\nHost: api.test\r\n\r\n".to_vec(),
            ),
        ];
        let output = run_parser(input).await;
        let parsed = parsed_http(&output);
        let paths: Vec<_> = parsed.iter().map(|e| e.data["path"].clone()).collect();
        assert_eq!(paths, vec![json!("/upload"), json!("/next")], "{output:#?}");
        assert_eq!(parsed[0].data["body_truncated"], true);
        assert_eq!(
            parsed[1].data["connection_id"],
            parsed[0].data["connection_id"]
        );
    }

    #[tokio::test]
    async fn unknown_or_unaligned_loss_stops_matching_the_exact_connection() {
        let header = "POST /a HTTP/1.1\r\nHost: api.test\r\nContent-Length: 5000\r\n\r\n";
        let mut first = header.as_bytes().to_vec();
        first.extend(vec![b'x'; 100]);
        let next = b"GET /next HTTP/1.1\r\nHost: api.test\r\n\r\n".to_vec();

        // The lost length is not reported: alignment cannot be trusted.
        let mut unknown = ssl_event(1, "WRITE/SEND", first.clone());
        unknown.data["truncated"] = json!(true);
        let output = run_parser(vec![unknown, ssl_event(2, "WRITE/SEND", next.clone())]).await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1, "{output:#?}");
        assert_eq!(parsed[0].data["body_truncated"], true);
        assert!(output.iter().any(|e| e.source == "http_correlation"));

        // More bytes were lost than the declared message had left: the lost
        // region also contained the start of something else.
        let output = run_parser(vec![
            cut_record(ssl_event(1, "WRITE/SEND", first), 1_000_000),
            ssl_event(2, "WRITE/SEND", next),
        ])
        .await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1, "{output:#?}");
        assert_eq!(parsed[0].data["path"], "/a");
    }

    #[tokio::test]
    async fn request_seen_on_the_read_side_pairs_with_a_response_written_back() {
        // Capturing a server (MCP server, local proxy): requests arrive via
        // READ and responses leave via WRITE. The start line decides what a
        // message is, not the TLS direction.
        let input = vec![
            ssl_event(
                1,
                "READ/RECV",
                b"POST /rpc HTTP/1.1\r\nHost: local\r\nContent-Length: 2\r\n\r\n{}".to_vec(),
            ),
            ssl_event(
                2,
                "WRITE/SEND",
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec(),
            ),
        ];
        let output = run_parser(input).await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 2, "{output:#?}");
        assert_eq!(parsed[0].data["message_type"], "request");
        assert_eq!(parsed[1].data["message_type"], "response");
        assert_eq!(
            parsed[0].data["http_exchange_id"],
            parsed[1].data["http_exchange_id"]
        );
    }

    #[tokio::test]
    async fn malformed_framing_stops_matching_an_exact_connection_but_not_a_legacy_one() {
        let bad =
            b"POST /bad HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello"
                .to_vec();
        let next = b"GET /next HTTP/1.1\r\nHost: a\r\n\r\n".to_vec();

        let output = run_parser(vec![
            ssl_event(1, "WRITE/SEND", bad.clone()),
            ssl_event(2, "WRITE/SEND", next.clone()),
        ])
        .await;
        assert!(parsed_http(&output).is_empty(), "{output:#?}");

        let output = run_parser(vec![
            ssl_event_legacy(1, "WRITE/SEND", bad),
            ssl_event_legacy(2, "WRITE/SEND", next),
        ])
        .await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].data["path"], "/next");
    }

    #[tokio::test]
    async fn completely_lost_null_ssl_record_stops_stale_http1_pairing() {
        let mut lost = ssl_event(2, "READ/RECV", Vec::new());
        lost.data["data"] = serde_json::Value::Null;
        lost.data["len"] = serde_json::json!(524_288);
        lost.data["truncated"] = serde_json::json!(true);
        lost.data["bytes_lost"] = serde_json::json!(524_288);

        let output = run_parser(vec![
            ssl_event(1, "WRITE/SEND", b"GET /first HTTP/1.1\r\nHost: a\r\n\r\n".to_vec()),
            lost,
            ssl_event(
                3,
                "READ/RECV",
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            ),
        ])
        .await;

        let parsed = parsed_http(&output);
        assert_eq!(
            parsed.len(),
            1,
            "response after unrecoverable null loss must not pair: {output:#?}"
        );
        assert_eq!(parsed[0].data["path"], "/first");
        assert!(output.iter().any(|e| {
            e.source == "http_correlation" && e.data["completion_reason"] == "truncated"
        }));
    }

    #[tokio::test]
    async fn completely_lost_null_ssl_record_invalidates_active_http2_connection() {
        let mut req_enc = HpackEncoder::new();
        let mut resp_enc = HpackEncoder::new();
        let mut h2_req = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        h2_req.extend(frame(
            0x1,
            0x5,
            1,
            &req_enc.encode([(&b":method"[..], &b"GET"[..]), (&b":path"[..], &b"/one"[..])]),
        ));

        let mut lost = ssl_event(2, "READ/RECV", Vec::new());
        lost.data["data"] = serde_json::Value::Null;
        lost.data["len"] = serde_json::json!(524_288);
        lost.data["truncated"] = serde_json::json!(true);
        lost.data["bytes_lost"] = serde_json::json!(524_288);

        let mut h2_resp = frame(
            0x1,
            0x4,
            1,
            &resp_enc.encode([(&b":status"[..], &b"200"[..])]),
        );
        h2_resp.extend(frame(0x0, 0x1, 1, b"ok"));

        let output = run_parser(vec![
            ssl_event(1, "WRITE/SEND", h2_req),
            lost,
            ssl_event(3, "READ/RECV", h2_resp),
        ])
        .await;

        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1, "HTTP/2 response after null loss must not pair: {output:#?}");
        assert_eq!(parsed[0].data["message_type"], "request");
        assert!(output.iter().any(|e| {
            e.source == "http_correlation" && e.data["completion_reason"] == "capture_loss"
        }));
    }

    #[tokio::test]
    async fn http1_body_fragment_starting_with_http_line_does_not_discard_message() {
        let body = b"prefix\nGET /quoted HTTP/1.1\r\nHost: example\r\n\r\n";
        let head = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: {}\r\n\r\nprefix\n",
            body.len()
        );
        let tail_chunk = b"GET /quoted HTTP/1.1\r\nHost: example\r\n\r\n";
        let output = run_parser(vec![
            ssl_event(1, "WRITE/SEND", head.into_bytes()),
            ssl_event(2, "WRITE/SEND", tail_chunk.to_vec()),
        ])
        .await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1, "{output:#?}");
        assert_eq!(parsed[0].data["path"], "/v1/messages");
        assert_eq!(
            parsed[0].data["body"].as_str(),
            Some(std::str::from_utf8(body).unwrap())
        );
    }

    #[tokio::test]
    async fn garbage_prefixed_content_length_still_resyncs_on_new_http1_start() {
        let output = run_parser(vec![
            ssl_event_legacy(1, "WRITE/SEND", b"garbage\r\nContent-Length: 999\r\n\r\n".to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", b"GET /resynced HTTP/1.1\r\nHost: a\r\n\r\n".to_vec()),
        ])
        .await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1, "{output:#?}");
        assert_eq!(parsed[0].data["path"], "/resynced");
    }

    #[tokio::test]
    async fn http1_body_starting_with_h2_preface_prefix_is_not_hijacked_to_http2() {
        let head = b"POST /v1/chat HTTP/1.1\r\nHost: a\r\nContent-Length: 4\r\n\r\n";
        let output = run_parser(vec![
            ssl_event(1, "WRITE/SEND", head.to_vec()),
            ssl_event(2, "WRITE/SEND", b"P".to_vec()),
            ssl_event(3, "WRITE/SEND", b"ING".to_vec()),
        ])
        .await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1, "{output:#?}");
        assert_eq!(parsed[0].data["protocol"], "HTTP/1.1");
        assert_eq!(parsed[0].data["body"], "PING");
    }

    #[tokio::test]
    async fn null_truncated_ssl_record_preserves_loss_metadata_on_partial_http1_message() {
        let head = b"POST /v1/big HTTP/1.1\r\nHost: a\r\nContent-Length: 100\r\n\r\npart";
        let mut lost = ssl_event(2, "WRITE/SEND", Vec::new());
        lost.data["data"] = serde_json::Value::Null;
        lost.data["len"] = serde_json::json!(96);
        lost.data["truncated"] = serde_json::json!(true);
        lost.data["bytes_lost"] = serde_json::json!(96);

        let output = run_parser(vec![ssl_event(1, "WRITE/SEND", head.to_vec()), lost]).await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1, "{output:#?}");
        assert_eq!(parsed[0].data["body_truncated"], true);
        assert_eq!(parsed[0].data["capture_truncated"], true);
        assert_eq!(parsed[0].data["capture_bytes_lost"], 96);
    }

    #[tokio::test]
    async fn initial_single_byte_p_followed_by_http1_post_falls_back_to_http1() {
        let output = run_parser(vec![
            ssl_event(1, "WRITE/SEND", b"P".to_vec()),
            ssl_event(
                2,
                "WRITE/SEND",
                b"OST /v1/messages HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\n\r\nhi".to_vec(),
            ),
        ])
        .await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1, "{output:#?}");
        assert_eq!(parsed[0].data["protocol"], "HTTP/1.1");
        assert_eq!(parsed[0].data["method"], "POST");
        assert_eq!(parsed[0].data["path"], "/v1/messages");
        assert_eq!(parsed[0].data["body"], "hi");
    }

    #[tokio::test]
    async fn legacy_unframed_garbage_does_not_suppress_subsequent_http2_preface() {
        let mut req_enc = HpackEncoder::new();
        let mut h2_req = HTTP2_CLIENT_PREFACE.to_vec();
        h2_req.extend(frame(
            0x1,
            0x5,
            1,
            &req_enc.encode([(&b":method"[..], &b"GET"[..]), (&b":path"[..], &b"/h2"[..])]),
        ));
        let output = run_parser(vec![
            ssl_event_legacy(1, "WRITE/SEND", b"garbage-not-http".to_vec()),
            ssl_event_legacy(2, "WRITE/SEND", h2_req),
        ])
        .await;
        let parsed = parsed_http(&output);
        assert_eq!(parsed.len(), 1, "{output:#?}");
        assert_eq!(parsed[0].data["protocol"], "HTTP/2");
        assert_eq!(parsed[0].data["path"], "/h2");
    }
}
