// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use crate::event::Event;
use crate::json::{i64_field as json_i64, parse_optional_value as parse_optional_json};
use crate::model::{
    AuditEventRow, LlmCallRow, NetworkTargetRow, ProcessNodeRow, ResourceSampleRow, SandboxRow,
    TokenUsageRow, ToolCallRow, ViewResult,
};
use crate::text::sanitize_ascii_identifier as sanitize_id;
use crate::view::llm::TokenUsage;
use crate::view::{
    CanonicalEvent, EventKind, body_json, extract_model, extract_token_usage,
    extract_token_usage_from_sse, normalize_event, provider_from_host,
};
use crate::view::{MaterializedView, PendingRequest, StdioRequestKey, StdioRpcId};
use std::collections::HashSet;
use serde_json::Value;

const PENDING_REQUEST_TTL_MS: u64 = 5 * 60 * 1_000;
const MAX_PENDING_REQUESTS_PER_STREAM: usize = 16;
const MAX_PENDING_EXCHANGES: usize = 16_384;

impl MaterializedView {
    pub fn ingest_event(&mut self, event: &Event) -> ViewResult<()> {
        self.next_seq += 1;
        let raw_id = format!(
            "event-{}-{}-{}-{}",
            event.timestamp,
            sanitize_id(&event.source),
            event.pid,
            self.next_seq
        );
        let mut canonical = normalize_event(event, raw_id);
        self.observe_sandbox(&mut canonical)?;
        self.prune_pending(canonical.timestamp_ms)?;
        if event.source == "http_correlation" {
            if let Some(exchange_id) = canonical.http_exchange_id.as_deref()
                && let Some(request) = self.pending_by_exchange.remove(exchange_id)
            {
                self.mark_pending_terminal(
                    &request,
                    canonical.completion_reason.as_deref().unwrap_or("partial"),
                )?;
            }
            return Ok(());
        }
        if let Some(sample) = resource_sample_from_event(&canonical) {
            self.emit_resource_sample(sample)?;
        }
        if let Some(target) = network_target_from_event(&canonical) {
            self.emit_network_target(target)?;
        }
        self.ingest_media_event(&canonical)?;
        let result = self.ingest(&canonical);
        if canonical.kind == EventKind::ProcessExit {
            if let Some(pid) = canonical.pid {
                self.sandbox_by_pid.remove(&pid);
            }
        }
        result
    }

    fn observe_sandbox(&mut self, event: &mut CanonicalEvent) -> ViewResult<()> {
        let identity = event.attributes.get("sandbox").cloned().and_then(|v| {
            serde_json::from_value::<agentsight_capture_core::sandbox::SandboxIdentity>(v).ok()
        });
        let id = if let Some(identity) = identity {
            let id = identity.id.clone();
            if let Some(pid) = event.pid {
                self.sandbox_by_pid
                    .insert(pid, (id.clone(), event.timestamp_ms));
            }
            let exited = event.kind == EventKind::ProcessExit
                && event.attributes.get("pidns_pid").and_then(Value::as_u64) == Some(1);
            let row = SandboxRow {
                identity,
                first_seen_ms: event.timestamp_ms.saturating_sub(
                    event
                        .attributes
                        .get("timestamp")
                        .and_then(Value::as_u64)
                        .zip(
                            event
                                .attributes
                                .get("first_timestamp")
                                .and_then(Value::as_u64),
                        )
                        .map_or(0, |(last, first)| last.saturating_sub(first) / 1_000_000),
                ),
                last_seen_ms: event.timestamp_ms,
                end_timestamp_ms: exited.then_some(event.timestamp_ms),
                exit_code: if exited {
                    event
                        .attributes
                        .get("exit_code")
                        .and_then(Value::as_i64)
                        .map(|n| n as i32)
                } else {
                    None
                },
            };
            self.upsert_sandbox(&row);
            let row = self.sandboxes[&id].clone();
            self.publish(|sink| sink.sandbox(&row))?;
            Some(id)
        } else {
            self.sandbox_at(event.pid, event.timestamp_ms)
        };
        if let Some(id) = id {
            // HTTP can be the last observation of a still-running process.
            if let Some(row) = self.sandboxes.get_mut(&id) {
                if event.timestamp_ms > row.last_seen_ms {
                    row.last_seen_ms = event.timestamp_ms;
                    let row = row.clone();
                    self.publish(|sink| sink.sandbox(&row))?;
                }
            }
            event.attributes["sandbox_id"] = Value::String(id);
        }
        Ok(())
    }

    fn ingest(&mut self, event: &CanonicalEvent) -> ViewResult<()> {
        self.ingest_agent_specific_event(event)?;
        match event.kind {
            EventKind::LlmRequest => self.ingest_llm_request(event),
            EventKind::LlmResponse | EventKind::LlmError => self.ingest_llm_response(event),
            EventKind::HttpResponse if self.has_pending_llm_request(event) => {
                self.ingest_llm_response(event)
            }
            EventKind::HttpRequest | EventKind::HttpResponse => self.ingest_network_audit(event),
            EventKind::ProcessExec => self.ingest_process_audit(event, "exec"),
            EventKind::ProcessExit => self.ingest_process_audit(event, "exit"),
            EventKind::FsOpen if is_writable_open(event) || is_explicit_file_failure(event) => {
                self.ingest_file_audit(event)
            }
            EventKind::FsRead | EventKind::FsWrite | EventKind::FsMutation => {
                self.ingest_file_audit(event)
            }
            EventKind::Unknown if is_process_summary_write_event(event) => {
                self.ingest_file_audit(event)
            }
            EventKind::Unknown if is_process_network_event(event) => {
                self.ingest_network_audit(event)
            }
            _ => Ok(()),
        }
    }

    fn ingest_llm_request(&mut self, event: &CanonicalEvent) -> ViewResult<()> {
        let (Some(pid), Some(tid)) = (event.pid, event.tid) else {
            return Ok(());
        };
        let req = PendingRequest {
            event_id: event.event_id.clone(),
            timestamp_ms: event.timestamp_ms,
            pid,
            comm: event.comm.clone().unwrap_or_default(),
            provider: event.provider.clone(),
            model: event.model.clone(),
            host: event.host.clone(),
            path: event.path.clone(),
            request_id: event.request_id.clone(),
            protocol: event.protocol.clone(),
            connection_id: event.connection_id.clone(),
            stream_id: event.stream_id,
            http_exchange_id: event.http_exchange_id.clone(),
            correlation_method: event.correlation_method.clone(),
            correlation_status: event.correlation_status.clone(),
            correlation_version: event.correlation_version,
            body_json: body_json(&event.attributes),
        };
        if req.body_json.is_none() && req.model.is_none() {
            return Ok(());
        }
        self.insert_orphan_llm_request(&req)?;
        if let Some(exchange_id) = req.http_exchange_id.clone() {
            if let Some(replaced) = self.pending_by_exchange.insert(exchange_id, req) {
                self.mark_pending_terminal(&replaced, "ambiguous")?;
            }
            while self.pending_by_exchange.len() > MAX_PENDING_EXCHANGES {
                let oldest = self
                    .pending_by_exchange
                    .iter()
                    .min_by_key(|(_, request)| request.timestamp_ms)
                    .map(|(exchange_id, _)| exchange_id.clone());
                let Some(oldest) = oldest else {
                    break;
                };
                if let Some(evicted) = self.pending_by_exchange.remove(&oldest) {
                    self.mark_pending_terminal(&evicted, "evicted")?;
                }
            }
            return Ok(());
        }
        let evicted = {
            let requests = self.pending.entry((pid, tid)).or_default();
            requests.push_back(req);
            let mut evicted = Vec::new();
            while requests.len() > MAX_PENDING_REQUESTS_PER_STREAM {
                if let Some(request) = requests.pop_front() {
                    evicted.push(request);
                }
            }
            evicted
        };
        for request in evicted {
            self.mark_pending_terminal(&request, "evicted")?;
        }
        Ok(())
    }

    fn ingest_llm_response(&mut self, event: &CanonicalEvent) -> ViewResult<()> {
        let Some(pid) = event.pid else {
            return Ok(());
        };
        if let Some(exchange_id) = event.http_exchange_id.as_deref()
            && let Some(req) = self.pending_by_exchange.remove(exchange_id)
        {
            let confidence = event.confidence.unwrap_or_else(|| {
                if event.correlation_method.as_deref() == Some("h2_stream") {
                    1.0
                } else {
                    0.98
                }
            });
            return self.upsert_llm_pair(req, event, confidence);
        }
        // Explicit HTTP identity must never silently fall back to a different
        // pending request on the same worker thread.
        if event.http_exchange_id.is_some() || event.correlation_version == Some(2) {
            return self.insert_orphan_llm_response(event);
        }
        if let Some(tid) = event.tid
            && let Some((req, confidence)) = self.take_matching_request(pid, tid, event)
        {
            return self.upsert_llm_pair(req, event, confidence);
        }
        self.insert_orphan_llm_response(event)
    }

    fn has_pending_llm_request(&self, event: &CanonicalEvent) -> bool {
        if event
            .http_exchange_id
            .as_ref()
            .is_some_and(|exchange_id| self.pending_by_exchange.contains_key(exchange_id))
        {
            return true;
        }
        if event.http_exchange_id.is_some() || event.correlation_version == Some(2) {
            return false;
        }
        let (Some(pid), Some(tid)) = (event.pid, event.tid) else {
            return false;
        };
        self.pending
            .get(&(pid, tid))
            .is_some_and(|requests| !requests.is_empty())
    }

    fn take_matching_request(
        &mut self,
        pid: u32,
        tid: u64,
        resp: &CanonicalEvent,
    ) -> Option<(PendingRequest, f32)> {
        let requests = self.pending.get_mut(&(pid, tid))?;
        let (req, confidence) = if let Some(resp_request_id) = resp.request_id.as_deref() {
            let pos = requests
                .iter()
                .position(|req| req.request_id.as_deref() == Some(resp_request_id))?;
            (requests.remove(pos)?, 0.95)
        } else if requests.len() == 1 {
            (requests.pop_front()?, 0.75)
        } else {
            let pos = {
                let mut candidates = requests
                    .iter()
                    .enumerate()
                    .filter(|(_, req)| req.body_json.is_some() || req.model.is_some())
                    .map(|(idx, _)| idx);
                let pos = candidates.next()?;
                if candidates.next().is_some() {
                    return None;
                }
                pos
            };
            (requests.remove(pos)?, 0.7)
        };
        if requests.is_empty() {
            self.pending.remove(&(pid, tid));
        }
        Some((req, confidence))
    }

    fn prune_pending(&mut self, now_ms: u64) -> ViewResult<()> {
        let cutoff = now_ms.saturating_sub(PENDING_REQUEST_TTL_MS);
        let expired_exchange_ids = self
            .pending_by_exchange
            .iter()
            .filter(|(_, request)| request.timestamp_ms < cutoff)
            .map(|(exchange_id, _)| exchange_id.clone())
            .collect::<Vec<_>>();
        let mut expired = expired_exchange_ids
            .into_iter()
            .filter_map(|exchange_id| self.pending_by_exchange.remove(&exchange_id))
            .collect::<Vec<_>>();
        self.pending_stdio_tools
            .retain(|_, row| row.timestamp_ms >= cutoff);
        self.pending.retain(|_, requests| {
            while requests
                .front()
                .is_some_and(|req| req.timestamp_ms < cutoff)
            {
                if let Some(request) = requests.pop_front() {
                    expired.push(request);
                }
            }
            !requests.is_empty()
        });
        for request in expired {
            self.mark_pending_terminal(&request, "timeout")?;
        }
        Ok(())
    }

    fn mark_pending_terminal(
        &mut self,
        request: &PendingRequest,
        completion_reason: &str,
    ) -> ViewResult<()> {
        let id = format!("llm-{}", request.event_id);
        let Some(mut row) = self.llm_calls.get(&id).cloned() else {
            return Ok(());
        };
        row.correlation_status = Some("unlinked".to_string());
        row.completion_reason = Some(completion_reason.to_string());
        self.emit_llm_call(row)
    }

    fn upsert_llm_pair(
        &mut self,
        req: PendingRequest,
        resp: &CanonicalEvent,
        confidence: f32,
    ) -> ViewResult<()> {
        let response_body = response_body_json(resp);
        let model = req
            .model
            .clone()
            .or_else(|| response_body.as_ref().and_then(extract_model))
            .or_else(|| resp.model.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let provider = req
            .provider
            .clone()
            .or_else(|| req.host.as_deref().map(provider_from_host));
        let llm_call_id = format!("llm-{}", req.event_id);
        let status_code = resp.status_code;
        let mut call_row = llm_call_row(
            &llm_call_id,
            req.timestamp_ms,
            Some(resp.timestamp_ms),
            req.pid,
            &req.comm,
            provider.as_deref(),
            Some(&model),
            req.host.as_deref(),
            req.path.as_deref(),
            status_code,
            req.body_json.as_ref(),
            response_body.as_ref(),
            confidence,
        );
        call_row.protocol = req.protocol.clone().or_else(|| resp.protocol.clone());
        call_row.connection_id = req
            .connection_id
            .clone()
            .or_else(|| resp.connection_id.clone());
        call_row.stream_id = req.stream_id.or(resp.stream_id);
        call_row.http_exchange_id = req
            .http_exchange_id
            .clone()
            .or_else(|| resp.http_exchange_id.clone());
        call_row.request_id = req.request_id.clone();
        call_row.response_id = resp.response_id.clone();
        call_row.correlation_method = resp
            .correlation_method
            .clone()
            .or_else(|| req.correlation_method.clone());
        call_row.correlation_status = resp
            .correlation_status
            .clone()
            .or_else(|| req.correlation_status.clone());
        call_row.correlation_version = resp.correlation_version.or(req.correlation_version);
        apply_response_outcome(&mut call_row, resp);
        if let Some(usage) = self.ingest_response_usage_and_tools(
            resp,
            &llm_call_id,
            req.pid,
            &req.comm,
            provider.as_deref(),
            &model,
            response_body.as_ref(),
            confidence,
        )? {
            call_row.input_tokens = usage.input_tokens;
            call_row.output_tokens = usage.output_tokens;
            call_row.total_tokens = usage.total_tokens;
        }
        emit_llm_audit(
            self,
            &llm_call_id,
            resp.timestamp_ms,
            req.pid,
            &req.comm,
            Some(&model),
            "call",
            req.host.as_deref(),
            match call_row.status.as_str() {
                "error" => "failure",
                "partial" => "partial",
                _ => "success",
            },
            "LLM call",
            response_body.as_ref(),
            confidence,
        )?;
        self.emit_llm_call(call_row)
    }

    fn insert_orphan_llm_request(&mut self, req: &PendingRequest) -> ViewResult<()> {
        let llm_call_id = format!("llm-{}", req.event_id);
        let provider = req
            .provider
            .clone()
            .or_else(|| req.host.as_deref().map(provider_from_host));
        let mut call_row = llm_call_row(
            &llm_call_id,
            req.timestamp_ms,
            None,
            req.pid,
            &req.comm,
            provider.as_deref(),
            req.model.as_deref(),
            req.host.as_deref(),
            req.path.as_deref(),
            None,
            req.body_json.as_ref(),
            None,
            0.75,
        );
        call_row.protocol = req.protocol.clone();
        call_row.connection_id = req.connection_id.clone();
        call_row.stream_id = req.stream_id;
        call_row.http_exchange_id = req.http_exchange_id.clone();
        call_row.request_id = req.request_id.clone();
        call_row.correlation_method = req.correlation_method.clone();
        call_row.correlation_status = Some("unlinked".to_string());
        call_row.correlation_version = req.correlation_version;
        emit_llm_audit(
            self,
            &llm_call_id,
            req.timestamp_ms,
            req.pid,
            &req.comm,
            req.model.as_deref(),
            "request",
            req.host.as_deref(),
            "orphan_request",
            "LLM request",
            req.body_json.as_ref(),
            0.75,
        )?;
        self.emit_llm_call(call_row)
    }

    fn insert_orphan_llm_response(&mut self, resp: &CanonicalEvent) -> ViewResult<()> {
        let response_body = response_body_json(resp);
        let model = resp
            .model
            .clone()
            .or_else(|| response_body.as_ref().and_then(extract_model))
            .unwrap_or_else(|| "unknown".to_string());
        let provider = resp
            .provider
            .clone()
            .or_else(|| resp.host.as_deref().map(provider_from_host));
        let pid = resp.pid.unwrap_or(0);
        let comm = resp.comm.clone().unwrap_or_default();
        let llm_call_id = format!("llm-orphan-{}", resp.event_id);
        let mut call_row = llm_call_row(
            &llm_call_id,
            resp.timestamp_ms,
            Some(resp.timestamp_ms),
            pid,
            &comm,
            provider.as_deref(),
            Some(&model),
            resp.host.as_deref(),
            resp.path.as_deref(),
            resp.status_code,
            None,
            response_body.as_ref(),
            0.35,
        );
        call_row.protocol = resp.protocol.clone();
        call_row.connection_id = resp.connection_id.clone();
        call_row.stream_id = resp.stream_id;
        call_row.http_exchange_id = resp.http_exchange_id.clone();
        call_row.request_id = resp.request_id.clone();
        call_row.response_id = resp.response_id.clone();
        call_row.correlation_method = resp.correlation_method.clone();
        call_row.correlation_status = Some("unlinked".to_string());
        call_row.correlation_version = resp.correlation_version;
        apply_response_outcome(&mut call_row, resp);
        if let Some(usage) = self.ingest_response_usage_and_tools(
            resp,
            &llm_call_id,
            pid,
            &comm,
            provider.as_deref(),
            &model,
            response_body.as_ref(),
            0.35,
        )? {
            call_row.input_tokens = usage.input_tokens;
            call_row.output_tokens = usage.output_tokens;
            call_row.total_tokens = usage.total_tokens;
        }
        emit_llm_audit(
            self,
            &llm_call_id,
            resp.timestamp_ms,
            pid,
            &comm,
            Some(&model),
            "response",
            resp.host.as_deref(),
            match call_row.status.as_str() {
                "error" => "failure",
                "partial" => "partial",
                _ => "orphan_response",
            },
            "LLM response",
            response_body.as_ref(),
            0.35,
        )?;
        self.emit_llm_call(call_row)
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_response_usage_and_tools(
        &mut self,
        resp: &CanonicalEvent,
        llm_call_id: &str,
        pid: u32,
        comm: &str,
        provider: Option<&str>,
        model: &str,
        response_body: Option<&Value>,
        confidence: f32,
    ) -> ViewResult<Option<TokenUsageRow>> {
        let usage = if resp.source == "sse_processor" {
            extract_token_usage_from_sse(&resp.attributes)
        } else {
            response_body.map(extract_token_usage).unwrap_or_default()
        };
        let mut usage_row = None;
        if !usage.is_empty() {
            let token_id = format!("token-{llm_call_id}");
            let row = token_usage_row(
                &token_id,
                llm_call_id,
                resp.timestamp_ms,
                pid,
                Some(comm),
                provider,
                Some(model),
                &usage,
                "response_usage",
                confidence,
            );
            self.emit_token_usage(row.clone())?;
            usage_row = Some(row);
        }
        self.ingest_sse_tools(resp, llm_call_id, pid, confidence)?;
        Ok(usage_row)
    }

    fn ingest_agent_specific_event(&mut self, event: &CanonicalEvent) -> ViewResult<()> {
        self.ingest_claude_telemetry(event)?;
        self.ingest_gemini_stdio_stats(event)?;
        self.ingest_mcp_stdio(event)
    }

    fn ingest_mcp_stdio(&mut self, event: &CanonicalEvent) -> ViewResult<()> {
        if event.kind != EventKind::StdioRpc {
            return Ok(());
        }
        let Some(payload) = event.attributes.get("rpc_payload") else {
            return Ok(());
        };
        let rpc_kind = event
            .attributes
            .get("rpc_kind")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let pid = event.pid.unwrap_or(0);
        let direction = event
            .attributes
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_ascii_uppercase();
        let fd = event.attributes.get("fd").and_then(Value::as_i64);
        let rpc_id = event
            .attributes
            .get("rpc_id")
            .and_then(Value::as_str)
            .or(event.request_id.as_deref());
        let rpc_id_key = stdio_rpc_id_key(payload.get("id"), rpc_id);

        if rpc_kind == "request" && event.method.as_deref() == Some("tools/call") {
            let Some(tool_name) = event
                .attributes
                .get("rpc_tool_name")
                .and_then(Value::as_str)
                .or_else(|| payload.pointer("/params/name").and_then(Value::as_str))
                .filter(|name| !name.is_empty())
            else {
                return Ok(());
            };
            let input = payload
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(Value::Null);
            let key = rpc_id_key.map(|id| StdioRequestKey {
                pid,
                fd,
                direction: direction.clone(),
                rpc_id: id,
            });
            let row = ToolCallRow {
                // JSON-RPC ids restart with every connection, so the row is
                // named after its request event, not after the id.
                id: format!("mcp-stdio-{}", event.event_id),
                session_id: None,
                conversation_id: None,
                timestamp_ms: event.timestamp_ms,
                tool_name: Some(tool_name.to_string()),
                tool_call_id: rpc_id.map(str::to_string),
                start_timestamp_ms: Some(event.timestamp_ms),
                end_timestamp_ms: None,
                duration_ms: None,
                status: Some("observed".to_string()),
                input,
                output: Value::Null,
                related_pid: Some(pid),
                related_event_id: Some(event.event_id.clone()),
                view_source: "view".to_string(),
                confidence: Some(0.9),
            };
            if let Some(key) = key {
                self.pending_stdio_tools.insert(key, row.clone());
            }
            return self.emit_tool_call(row);
        }

        if matches!(rpc_kind, "response" | "error")
            && let Some(rpc_id_key) = rpc_id_key.as_ref()
            && let Some(mut row) = self.take_pending_stdio_tool(pid, &direction, rpc_id_key)
        {
            row.end_timestamp_ms = Some(event.timestamp_ms);
            row.duration_ms = Some(event.timestamp_ms.saturating_sub(row.timestamp_ms));
            let failed = rpc_kind == "error"
                || payload.get("error").is_some()
                || payload
                    .pointer("/result/isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            row.status = Some(if failed { "failure" } else { "success" }.to_string());
            row.output = payload
                .get("result")
                .or_else(|| payload.get("error"))
                .cloned()
                .unwrap_or(Value::Null);
            row.related_event_id = Some(event.event_id.clone());
            return self.emit_tool_call(row);
        }
        Ok(())
    }

    fn take_pending_stdio_tool(
        &mut self,
        pid: u32,
        direction: &str,
        rpc_id: &StdioRpcId,
    ) -> Option<ToolCallRow> {
        enum Match<T> {
            None,
            One(T),
            Ambiguous,
        }
        fn find_unique<I, T, F>(iter: I, mut pred: F) -> Match<T>
        where
            I: IntoIterator<Item = T>,
            F: FnMut(&T) -> bool,
        {
            let mut matched = None;
            for item in iter {
                if pred(&item) {
                    if matched.is_some() {
                        return Match::Ambiguous;
                    }
                    matched = Some(item);
                }
            }
            match matched {
                Some(item) => Match::One(item),
                None => Match::None,
            }
        }

        // JSON-RPC ids are scoped to the sender, so on one process a response
        // answers a request that travelled the other way (a server READs the
        // request and WRITEs the response).
        match find_unique(self.pending_stdio_tools.keys(), |key| {
            key.pid == pid && key.rpc_id.matches(rpc_id) && key.direction != direction
        }) {
            Match::One(key) => {
                let key = key.clone();
                return self.pending_stdio_tools.remove(&key);
            }
            Match::Ambiguous => return None,
            Match::None => {}
        }
        // Session-level stdio capture fallback: request in client, response in
        // server (different PIDs, same direction).
        match find_unique(self.pending_stdio_tools.keys(), |key| {
            key.pid != pid && key.rpc_id.matches(rpc_id) && key.direction == direction
        }) {
            Match::One(key) => {
                let key = key.clone();
                self.pending_stdio_tools.remove(&key)
            }
            _ => None,
        }
    }

    fn ingest_claude_telemetry(&mut self, event: &CanonicalEvent) -> ViewResult<()> {
        let host = event.host.as_deref().unwrap_or_default();
        if !host.contains("datadoghq.com") && event.source != "ssl" {
            return Ok(());
        }
        let body = body_json(&event.attributes).or_else(|| {
            event
                .attributes
                .get("data")
                .and_then(|v| v.as_str())
                .and_then(parse_json_str)
        });
        let Some(Value::Array(items)) = body else {
            return Ok(());
        };
        let pid = event.pid.unwrap_or(0);
        let comm = event.comm.as_deref().unwrap_or_default();
        for (idx, item) in items.iter().enumerate() {
            let message = item
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if message == "tengu_api_success" {
                let input = json_i64(item, "input_tokens");
                let output = json_i64(item, "output_tokens");
                let cache = json_i64(item, "cached_input_tokens");
                let total = input + output + cache;
                if total <= 0 {
                    continue;
                }
                let model = item
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let llm_call_id = format!("claude-telemetry-{}-{idx}", event.event_id);
                let usage = observed_token_usage(input, output, cache, total);
                self.emit_token_usage(token_usage_row(
                    &format!("token-{llm_call_id}"),
                    &llm_call_id,
                    event.timestamp_ms,
                    pid,
                    Some(comm),
                    Some("anthropic"),
                    Some(model),
                    &usage,
                    "claude_telemetry",
                    0.80,
                ))?;
            } else if message == "tengu_tool_use_success" {
                let tool_name = item.get("tool_name").and_then(Value::as_str).unwrap_or("?");
                let duration_ms = item
                    .get("duration_ms")
                    .and_then(Value::as_i64)
                    .map(|v| v as u64);
                let request_id = item.get("request_id").and_then(Value::as_str);
                self.emit_tool_call(ToolCallRow {
                    id: format!("claude-tool-telemetry-{}-{idx}", event.event_id),
                    session_id: None,
                    conversation_id: None,
                    timestamp_ms: event.timestamp_ms,
                    tool_name: Some(tool_name.to_string()),
                    tool_call_id: request_id.map(str::to_string),
                    start_timestamp_ms: duration_ms.and_then(|d| event.timestamp_ms.checked_sub(d)),
                    end_timestamp_ms: Some(event.timestamp_ms),
                    duration_ms,
                    status: Some("completed".to_string()),
                    input: serde_json::Value::Object(serde_json::Map::new()),
                    output: serde_json::json!({}),
                    related_pid: Some(pid),
                    related_event_id: Some(event.event_id.clone()),
                    view_source: "view".to_string(),
                    confidence: Some(0.75),
                })?;
            }
        }
        Ok(())
    }

    fn ingest_gemini_stdio_stats(&mut self, event: &CanonicalEvent) -> ViewResult<()> {
        if !matches!(event.kind, EventKind::StdioMessage | EventKind::StdioRpc) {
            return Ok(());
        }
        let Some(payload) = event.attributes.get("data").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(obj) = parse_json_str(payload) else {
            return Ok(());
        };
        let Some(models) = obj.pointer("/stats/models").and_then(Value::as_object) else {
            return Ok(());
        };
        let pid = event.pid.unwrap_or(0);
        let comm = event.comm.as_deref().unwrap_or("gemini");
        for (model, stats) in models {
            let tokens = stats.get("tokens").unwrap_or(stats);
            let input = json_i64(tokens, "prompt").max(json_i64(tokens, "input"));
            let output = json_i64(tokens, "candidates")
                + json_i64(tokens, "thoughts")
                + json_i64(tokens, "tool");
            let cache = json_i64(tokens, "cached");
            let total = json_i64(tokens, "total").max(input + output + cache);
            if total <= 0 {
                continue;
            }
            let llm_call_id = format!("gemini-stdout-{}-{}", event.event_id, sanitize_id(model));
            let usage = observed_token_usage(input, output, cache, total);
            self.emit_token_usage(token_usage_row(
                &format!("token-{llm_call_id}"),
                &llm_call_id,
                event.timestamp_ms,
                pid,
                Some(comm),
                Some("gcp.gen_ai"),
                Some(model),
                &usage,
                "gemini_cli_stdout_stats",
                0.85,
            ))?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_observed_sse_tool(
        &mut self,
        event: &CanonicalEvent,
        llm_call_id: &str,
        pid: u32,
        confidence: f32,
        name: &str,
        tool_call_id: Option<&str>,
        fallback_id: String,
        input: Value,
    ) -> ViewResult<()> {
        let tool_id = tool_call_id.map(str::to_string).unwrap_or(fallback_id);
        self.emit_tool_call(ToolCallRow {
            id: format!("tool-{llm_call_id}-{tool_id}"),
            session_id: None,
            conversation_id: Some(format!("conv-{llm_call_id}")),
            timestamp_ms: event.timestamp_ms,
            tool_name: Some(name.to_string()),
            tool_call_id: tool_call_id.map(str::to_string),
            start_timestamp_ms: Some(event.timestamp_ms),
            end_timestamp_ms: None,
            duration_ms: None,
            status: Some("observed".to_string()),
            input,
            output: Value::Null,
            related_pid: Some(pid),
            related_event_id: Some(event.event_id.clone()),
            view_source: "view".to_string(),
            confidence: Some(confidence),
        })
    }

    fn ingest_sse_tools(
        &mut self,
        event: &CanonicalEvent,
        llm_call_id: &str,
        pid: u32,
        confidence: f32,
    ) -> ViewResult<()> {
        let parsed_json = event
            .attributes
            .get("json_content")
            .and_then(Value::as_str)
            .and_then(parse_json_str);

        if let Some(tool_calls) = parsed_json
            .as_ref()
            .and_then(|json| json.get("tool_calls"))
            .and_then(Value::as_array)
        {
            for (idx, tool_call) in tool_calls.iter().enumerate() {
                let function = tool_call.get("function").unwrap_or(&Value::Null);
                let name = function.get("name").and_then(Value::as_str).unwrap_or("?");
                let tool_call_id = tool_call.get("id").and_then(Value::as_str);
                let arguments = function.get("arguments").and_then(Value::as_str);
                self.emit_observed_sse_tool(
                    event,
                    llm_call_id,
                    pid,
                    confidence,
                    name,
                    tool_call_id,
                    format!("openai-tool-{idx}"),
                    parse_optional_json(arguments),
                )?;
            }
        }

        // Prefer reconstructed Anthropic content_blocks from SSEProcessor, which
        // carry arguments streamed across `input_json_delta` frames, and merge any
        // additional tool_use entries that only appear in legacy `sse_events`.
        let mut emitted_tool_ids: HashSet<String> = HashSet::new();
        let mut emitted_block_indices: HashSet<u64> = HashSet::new();
        if let Some(blocks) = parsed_json
            .as_ref()
            .and_then(|json| json.get("content_blocks"))
            .and_then(Value::as_array)
        {
            for (idx, block) in blocks.iter().enumerate() {
                if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let name = block.get("name").and_then(Value::as_str).unwrap_or("?");
                let tool_call_id = block.get("id").and_then(Value::as_str);
                if let Some(id) = tool_call_id {
                    emitted_tool_ids.insert(id.to_string());
                }
                if let Some(block_idx) = block.get("index").and_then(Value::as_u64) {
                    emitted_block_indices.insert(block_idx);
                }
                let is_complete = block
                    .get("complete")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let input = match block.get("input") {
                    Some(v) if !v.is_null() => v.clone(),
                    _ if is_complete => {
                        let partial = block.get("partial_json").and_then(Value::as_str);
                        if partial.is_none_or(|s| s.trim().is_empty()) {
                            Value::Object(serde_json::Map::new())
                        } else {
                            parse_optional_json(partial)
                        }
                    }
                    _ => Value::Null,
                };
                self.emit_observed_sse_tool(
                    event,
                    llm_call_id,
                    pid,
                    confidence,
                    name,
                    tool_call_id,
                    format!("tool-{idx}"),
                    input,
                )?;
            }
        }

        let Some(events) = event.attributes.get("sse_events").and_then(Value::as_array) else {
            return Ok(());
        };
        for (idx, sse) in events.iter().enumerate() {
            let Some(block) = sse.pointer("/parsed_data/content_block") else {
                continue;
            };
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let name = block.get("name").and_then(Value::as_str).unwrap_or("?");
            let tool_call_id = block.get("id").and_then(Value::as_str);
            if tool_call_id.is_some_and(|id| emitted_tool_ids.contains(id)) {
                continue;
            }
            if tool_call_id.is_none()
                && sse
                    .pointer("/parsed_data/index")
                    .and_then(Value::as_u64)
                    .is_some_and(|block_idx| emitted_block_indices.contains(&block_idx))
            {
                continue;
            }
            let input_json = block.get("input").map(Value::to_string);
            self.emit_observed_sse_tool(
                event,
                llm_call_id,
                pid,
                confidence,
                name,
                tool_call_id,
                format!("tool-{idx}"),
                parse_optional_json(input_json.as_deref()),
            )?;
        }
        Ok(())
    }

    fn ingest_process_audit(&mut self, event: &CanonicalEvent, action: &str) -> ViewResult<()> {
        let target = event.attributes.get("filename").and_then(Value::as_str);
        self.emit_audit_event(AuditEventRow {
            sandbox_id: None,
            id: format!("audit-{}", event.event_id),
            timestamp_ms: event.timestamp_ms,
            audit_type: "process".to_string(),
            pid: event.pid,
            comm: event.comm.clone(),
            subject: event.comm.clone(),
            action: Some(action.to_string()),
            target: target.map(str::to_string),
            status: Some(process_audit_status(action, &event.attributes).to_string()),
            summary: event.summary.clone(),
            details: event.attributes.clone(),
            view_source: "view".to_string(),
            confidence: event.confidence,
        })?;
        if let Some(row) = self
            .process_node_id(event, action)
            .and_then(|id| process_node_from_event(event, action, id))
        {
            self.emit_process_node(row)?;
        }
        Ok(())
    }

    fn process_node_id(&mut self, event: &CanonicalEvent, action: &str) -> Option<String> {
        let pid = event.pid?;
        let instance = event
            .attributes
            .get("process_instance_id")
            .and_then(Value::as_u64);
        let key = (pid, instance);
        match action {
            "exec" => {
                let id = self
                    .active_processes
                    .entry(key)
                    .or_insert_with(|| match instance {
                        Some(instance_id) => {
                            format!("process-{pid}-{instance_id}-{}", event.timestamp_ms)
                        }
                        None => format!("process-{pid}-{}", event.timestamp_ms),
                    });
                Some(id.clone())
            }
            "exit" => {
                let id = self.active_processes.remove(&key);
                Some(id.unwrap_or_else(|| format!("process-{pid}-{}", event.timestamp_ms)))
            }
            _ => None,
        }
    }

    fn ingest_file_audit(&mut self, event: &CanonicalEvent) -> ViewResult<()> {
        let target = event
            .attributes
            .get("path")
            .or_else(|| event.attributes.get("filepath"))
            .or_else(|| event.attributes.get("detail"))
            .and_then(Value::as_str);
        let action = file_audit_action(event);
        let status = file_audit_status(event);
        self.emit_audit_event(AuditEventRow {
            sandbox_id: None,
            id: format!("audit-{}", event.event_id),
            timestamp_ms: event.timestamp_ms,
            audit_type: "file".to_string(),
            pid: event.pid,
            comm: event.comm.clone(),
            subject: event.comm.clone(),
            action: Some(action.to_string()),
            target: target.map(str::to_string),
            status: Some(status.to_string()),
            summary: event.summary.clone(),
            details: event.attributes.clone(),
            view_source: "view".to_string(),
            confidence: event.confidence,
        })
    }

    fn ingest_network_audit(&mut self, event: &CanonicalEvent) -> ViewResult<()> {
        let target = if matches!(event.kind, EventKind::HttpRequest | EventKind::HttpResponse) {
            event.host.as_ref().map(|host| {
                format!(
                    "{} {}{}",
                    event.method.as_deref().unwrap_or("HTTP"),
                    host,
                    event.path.as_deref().unwrap_or("")
                )
            })
        } else {
            event
                .attributes
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let action = match event.kind {
            EventKind::HttpRequest => "http_request",
            EventKind::HttpResponse => "http_response",
            _ => process_network_action(&event.attributes).unwrap_or("network"),
        };
        self.emit_audit_event(AuditEventRow {
            sandbox_id: None,
            id: format!("audit-{}", event.event_id),
            timestamp_ms: event.timestamp_ms,
            audit_type: "network".to_string(),
            pid: event.pid,
            comm: event.comm.clone(),
            subject: event.comm.clone(),
            action: Some(action.to_string()),
            target,
            status: Some(
                if event.status_code.is_some_and(|c| c >= 400) {
                    "failure"
                } else if event.kind == EventKind::HttpResponse && event.status_code.is_some() {
                    "success"
                } else {
                    "observed"
                }
                .to_string(),
            ),
            summary: event.summary.clone(),
            details: event.attributes.clone(),
            view_source: "view".to_string(),
            confidence: event.confidence,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_llm_audit(
    view: &mut MaterializedView,
    llm_call_id: &str,
    timestamp_ms: u64,
    pid: u32,
    comm: &str,
    subject: Option<&str>,
    action: &str,
    target: Option<&str>,
    status: &str,
    summary: &str,
    details: Option<&Value>,
    confidence: f32,
) -> ViewResult<()> {
    view.emit_audit_event(AuditEventRow {
        sandbox_id: None,
        id: format!("audit-{llm_call_id}-{action}"),
        timestamp_ms,
        audit_type: "llm".to_string(),
        pid: Some(pid),
        comm: Some(comm.to_string()),
        subject: subject.map(str::to_string),
        action: Some(action.to_string()),
        target: target.map(str::to_string),
        status: Some(status.to_string()),
        summary: Some(summary.to_string()),
        details: details.cloned().unwrap_or_else(|| serde_json::json!({})),
        view_source: "view".to_string(),
        confidence: Some(confidence),
    })
}

#[allow(clippy::too_many_arguments)]
fn token_usage_row(
    id: &str,
    llm_call_id: &str,
    timestamp_ms: u64,
    pid: u32,
    comm: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
    usage: &TokenUsage,
    source: &str,
    confidence: f32,
) -> TokenUsageRow {
    TokenUsageRow {
        id: id.to_string(),
        llm_call_id: llm_call_id.to_string(),
        timestamp_ms,
        pid: Some(pid),
        comm: comm.map(str::to_string),
        provider: provider.map(str::to_string),
        model: model.map(str::to_string),
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_creation_tokens: usage.cache_creation_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        total_tokens: usage.total_tokens(),
        source: source.to_string(),
        view_source: "view".to_string(),
        confidence: Some(confidence),
    }
}

fn observed_token_usage(input: i64, output: i64, cache_read: i64, total: i64) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        total_override: Some(total),
        ..Default::default()
    }
}

fn response_body_json(event: &CanonicalEvent) -> Option<Value> {
    body_json(&event.attributes)
        .or_else(|| (event.source == "sse_processor").then(|| event.attributes.clone()))
}

fn process_audit_status(action: &str, attributes: &Value) -> &'static str {
    if action != "exit" {
        return "observed";
    }
    if exit_signal(attributes).is_some() {
        return "failure";
    }
    match attributes.get("exit_code").and_then(Value::as_i64) {
        Some(0) => "success",
        Some(_) => "failure",
        None => "observed",
    }
}

/// The signal that ended a process, from a Linux process exit event.
fn exit_signal(attributes: &Value) -> Option<i32> {
    attributes
        .get("exit_signal")
        .and_then(Value::as_i64)
        .filter(|signal| *signal > 0)
        .map(|signal| signal as i32)
}

fn process_node_from_event(
    event: &CanonicalEvent,
    action: &str,
    id: String,
) -> Option<ProcessNodeRow> {
    let pid = event.pid?;
    let status = process_audit_status(action, &event.attributes).to_string();
    let argv = process_argv(&event.attributes);
    Some(ProcessNodeRow {
        sandbox_id: event
            .attributes
            .get("sandbox_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        id,
        pid,
        ppid: event.ppid,
        root_pid: None,
        start_timestamp_ms: (action == "exec").then_some(event.timestamp_ms),
        end_timestamp_ms: (action == "exit").then_some(event.timestamp_ms),
        comm: event.comm.clone(),
        command: process_command(&event.attributes, &argv),
        argv,
        cwd: event
            .attributes
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_string),
        exit_code: (action == "exit")
            .then(|| event.attributes.get("exit_code").and_then(Value::as_i64))
            .flatten()
            .map(|value| value as i32),
        exit_signal: (action == "exit")
            .then(|| exit_signal(&event.attributes))
            .flatten(),
        status: Some(status),
        view_source: "view".to_string(),
        confidence: event.confidence,
    })
}

fn process_command(attributes: &Value, argv: &[String]) -> Option<String> {
    attributes
        .get("filename")
        .and_then(Value::as_str)
        .or_else(|| attributes.get("command").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| argv.first().cloned())
}

fn process_argv(attributes: &Value) -> Vec<String> {
    attributes
        .get("argv")
        .and_then(Value::as_array)
        .map(|argv| {
            argv.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn is_writable_open(event: &CanonicalEvent) -> bool {
    let flags = event
        .attributes
        .get("flags")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    const O_ACCMODE: i64 = 0o3;
    const O_CREAT: i64 = 0o100;
    const O_TRUNC: i64 = 0o1000;
    const O_APPEND: i64 = 0o2000;
    (flags & O_ACCMODE) != 0 || (flags & (O_CREAT | O_TRUNC | O_APPEND)) != 0
}

fn file_audit_action(event: &CanonicalEvent) -> &'static str {
    if let Some(action) = event.attributes.get("action").and_then(Value::as_str) {
        return match action {
            "create" => "create",
            "overwrite" => "overwrite",
            "supersede" => "supersede",
            "write" => "write",
            "read" => "read",
            "delete" | "unlink" => "delete",
            "rename" => "rename",
            "link" => "link",
            "truncate" => "truncate",
            "set_info" => "set_info",
            "open" => "open",
            _ => "write",
        };
    }
    if event.kind == EventKind::FsRead {
        return "read";
    }
    if event.kind == EventKind::FsOpen && !is_writable_open(event) {
        return "open";
    }
    match process_event_name(&event.attributes) {
        Some(name) if name.contains("FILE_CREATE") => "create",
        Some(name) if name.contains("FILE_DELETE") || name.contains("FILE_UNLINK") => "delete",
        Some(name) if name.contains("FILE_RENAME") => "rename",
        Some(name) if name.contains("FILE_LINK") => "link",
        Some(name) if name.contains("FILE_SET_INFO") => "set_info",
        _ => "write",
    }
}

fn file_audit_status(event: &CanonicalEvent) -> &'static str {
    let raw = event
        .attributes
        .get("outcome")
        .or_else(|| event.attributes.get("status"))
        .and_then(Value::as_str);
    match raw {
        Some("success") => "success",
        Some("failure") => "failure",
        Some("unknown") => "unknown",
        _ => "observed",
    }
}

fn is_explicit_file_failure(event: &CanonicalEvent) -> bool {
    file_audit_status(event) == "failure"
}

fn is_process_summary_write_event(event: &CanonicalEvent) -> bool {
    event.source == "process"
        && process_event_name(&event.attributes) == Some("SUMMARY")
        && event.attributes.get("type").and_then(Value::as_str) == Some("WRITE")
}

fn is_process_network_event(event: &CanonicalEvent) -> bool {
    event.source == "process"
        && process_network_action(&event.attributes).is_some_and(|name| name.starts_with("NET_"))
}

fn process_event_name(attributes: &Value) -> Option<&str> {
    attributes.get("event").and_then(Value::as_str)
}

fn process_network_action(attributes: &Value) -> Option<&str> {
    let event = process_event_name(attributes)?;
    if event == "SUMMARY" {
        attributes.get("type").and_then(Value::as_str)
    } else {
        Some(event)
    }
}

fn parse_json_str(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

fn number_or_string(value: Option<&Value>) -> Option<f64> {
    value.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    })
}

fn network_target_from_event(event: &CanonicalEvent) -> Option<NetworkTargetRow> {
    let host = event.host.as_deref().filter(|host| !host.is_empty())?;
    let path = event.path.as_deref().filter(|path| !path.is_empty());
    let error_count = i64::from(
        event.kind == EventKind::LlmError
            || event.status_code.map(|code| code >= 400).unwrap_or(false),
    );
    Some(NetworkTargetRow {
        sandbox_id: event
            .attributes
            .get("sandbox_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        pid: event.pid,
        comm: event.comm.clone(),
        host: host.to_string(),
        path: path.map(str::to_string),
        count: 1,
        error_count,
        first_timestamp_ms: Some(event.timestamp_ms),
        last_timestamp_ms: Some(event.timestamp_ms),
    })
}

fn resource_sample_from_event(event: &CanonicalEvent) -> Option<ResourceSampleRow> {
    if event.kind != EventKind::ResourceSample {
        return None;
    }
    let cpu = number_or_string(event.attributes.get("cpu").and_then(|v| v.get("percent")));
    let rss_mb = number_or_string(event.attributes.get("memory").and_then(|v| v.get("rss_mb")));
    Some(ResourceSampleRow {
        timestamp_ms: event.timestamp_ms,
        pid: event.pid,
        comm: event.comm.clone(),
        cpu_percent: cpu,
        rss_mb: rss_mb.map(|v| v.max(0.0) as i64),
    })
}

#[allow(clippy::too_many_arguments)]
fn llm_call_row(
    id: &str,
    start_timestamp_ms: u64,
    end_timestamp_ms: Option<u64>,
    pid: u32,
    comm: &str,
    provider: Option<&str>,
    model: Option<&str>,
    host: Option<&str>,
    path: Option<&str>,
    status_code: Option<u16>,
    request_body: Option<&Value>,
    response_body: Option<&Value>,
    confidence: f32,
) -> LlmCallRow {
    let status = llm_call_status(end_timestamp_ms, status_code);
    let error_type = status_code
        .filter(|code| *code >= 400)
        .map(|code| format!("http_{code}"));
    let session_id = request_body
        .and_then(session_id_from_body)
        .or_else(|| response_body.and_then(session_id_from_body));
    let conversation_id = request_body
        .and_then(conversation_id_from_body)
        .or_else(|| response_body.and_then(conversation_id_from_body));
    LlmCallRow {
        id: id.to_string(),
        session_id,
        conversation_id,
        start_timestamp_ms,
        end_timestamp_ms,
        pid: Some(pid),
        comm: Some(comm.to_string()),
        provider: provider.map(str::to_string),
        model: model.map(str::to_string),
        call_kind: path.and_then(call_kind_from_path).map(str::to_string),
        status,
        error_type,
        finish_reason: response_body.and_then(finish_reason_from_body),
        host: host.map(str::to_string),
        path: path.map(str::to_string),
        status_code,
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        request: request_body.cloned().unwrap_or(Value::Null),
        response: response_body.cloned().unwrap_or(Value::Null),
        view_source: "view".to_string(),
        confidence: Some(confidence),
        protocol: None,
        connection_id: None,
        stream_id: None,
        http_exchange_id: None,
        request_id: None,
        response_id: None,
        correlation_method: None,
        correlation_status: None,
        correlation_version: None,
        completion_reason: None,
    }
}

fn stdio_rpc_id_key(payload_id: Option<&Value>, fallback_id: Option<&str>) -> Option<StdioRpcId> {
    match payload_id {
        Some(Value::Number(n)) => Some(StdioRpcId::Number(n.to_string())),
        Some(Value::String(s)) => Some(StdioRpcId::String(s.clone())),
        Some(Value::Null) => None,
        Some(other) => Some(StdioRpcId::Other(other.to_string())),
        None => fallback_id.map(|id| StdioRpcId::Untyped(id.to_string())),
    }
}

fn is_incomplete_completion_reason(reason: Option<&str>) -> bool {
    matches!(
        reason,
        Some(
            "truncated"
                | "capture_end"
                | "capture_loss"
                | "decompression_error"
                | "evicted"
                | "timeout"
                | "protocol_error"
        )
    )
}

fn apply_response_outcome(call_row: &mut LlmCallRow, resp: &CanonicalEvent) {
    call_row.completion_reason = resp.completion_reason.clone();
    let incomplete = resp.attributes.get("incomplete").and_then(Value::as_bool) == Some(true)
        || resp.attributes.get("body_truncated").and_then(Value::as_bool) == Some(true)
        || is_incomplete_completion_reason(resp.completion_reason.as_deref());
    if resp.completion_reason.as_deref() == Some("error")
        || call_row.status_code.is_some_and(|code| code >= 400)
    {
        call_row.status = "error".to_string();
    } else if incomplete {
        call_row.status = "partial".to_string();
    }
}

fn llm_call_status(end_timestamp_ms: Option<u64>, status_code: Option<u16>) -> String {
    if end_timestamp_ms.is_none() {
        return "pending".to_string();
    }
    if status_code.map(|code| code >= 400).unwrap_or(false) {
        "error".to_string()
    } else {
        "complete".to_string()
    }
}

fn call_kind_from_path(path: &str) -> Option<&'static str> {
    if path.contains("/v1/responses") || path.contains("/codex/responses") {
        Some("responses")
    } else if path.contains("/v1/messages") {
        Some("messages")
    } else if path.contains("/chat/completions") {
        Some("chat")
    } else if path.contains(":streamGenerateContent") {
        Some("stream_generate_content")
    } else if path.contains(":generateContent") {
        Some("generate_content")
    } else {
        None
    }
}

fn session_id_from_body(body: &Value) -> Option<String> {
    string_at(body, &["session_id"])
        .or_else(|| string_at(body, &["sessionId"]))
        .or_else(|| string_at(body, &["metadata", "session_id"]))
        .or_else(|| string_at(body, &["metadata", "sessionId"]))
        .or_else(|| metadata_user_session_id(body))
}

fn conversation_id_from_body(body: &Value) -> Option<String> {
    string_at(body, &["conversation_id"])
        .or_else(|| string_at(body, &["conversationId"]))
        .or_else(|| string_at(body, &["metadata", "conversation_id"]))
        .or_else(|| string_at(body, &["metadata", "conversationId"]))
        .or_else(|| string_at(body, &["response", "id"]))
        .or_else(|| string_at(body, &["id"]))
        .or_else(|| string_at(body, &["message_id"]))
        .or_else(|| string_at(body, &["message", "id"]))
}

fn metadata_user_session_id(body: &Value) -> Option<String> {
    let user_id = string_at(body, &["metadata", "user_id"])
        .or_else(|| string_at(body, &["metadata", "userId"]))?;
    if let Ok(json) = serde_json::from_str::<Value>(&user_id)
        && let Some(session) = session_id_from_body(&json)
    {
        return Some(session);
    }
    user_id
        .split("_session_")
        .nth(1)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

fn finish_reason_from_body(body: &Value) -> Option<String> {
    string_at(body, &["finish_reason"])
        .or_else(|| string_at(body, &["stop_reason"]))
        .or_else(|| string_at(body, &["choices", "0", "finish_reason"]))
        .or_else(|| string_at(body, &["candidates", "0", "finishReason"]))
        .or_else(|| finish_reason_from_sse(body))
}

fn finish_reason_from_sse(body: &Value) -> Option<String> {
    let events = body.get("sse_events")?.as_array()?;
    events.iter().rev().find_map(|event| {
        let parsed = event.get("parsed_data")?;
        finish_reason_from_body(parsed)
    })
}

fn string_at(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for key in path {
        if let Ok(index) = key.parse::<usize>() {
            current = current.get(index)?;
        } else {
            current = current.get(*key)?;
        }
    }
    current
        .as_str()
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn process_node_id(
        view: &mut MaterializedView,
        timestamp: u64,
        event: &str,
        exit_code: Option<i32>,
        process_instance_id: Option<u64>,
    ) -> String {
        let label = process_instance_id
            .map(|instance_id| instance_id.to_string())
            .unwrap_or_else(|| "keyless".to_string());
        let command = format!("cmd-{label}-{timestamp}");
        let mut data = json!({"event": event, "filename": command});
        if let Some(code) = exit_code {
            data["exit_code"] = json!(code);
        }
        if let Some(instance_id) = process_instance_id {
            data["process_instance_id"] = json!(instance_id);
        }
        let event = Event::new_with_timestamp(
            timestamp,
            "process".to_string(),
            42,
            "cmd".to_string(),
            data,
        );
        view.ingest_event(&event).expect("ingest process event");
        view.export_snapshot(crate::model::SnapshotOptions { audit_limit: 100 })
            .process_nodes
            .into_iter()
            .find(|row| {
                row.command.as_deref() == Some(&command) || row.end_timestamp_ms == Some(timestamp)
            })
            .map(|row| row.id)
            .expect("process node update")
    }

    #[test]
    fn a_signal_exit_is_a_failure_and_keeps_its_signal() {
        let mut view = MaterializedView::new();
        for (timestamp, data) in [
            (
                1_000,
                json!({"event": "EXEC", "filename": "/usr/bin/claude"}),
            ),
            (
                2_000,
                json!({"event": "EXIT", "exit_code": 0, "exit_signal": 2}),
            ),
        ] {
            let event = Event::new_with_timestamp(
                timestamp,
                "process".to_string(),
                42,
                "claude".to_string(),
                data,
            );
            view.ingest_event(&event).expect("ingest process event");
        }
        let node = view
            .export_snapshot(crate::model::SnapshotOptions { audit_limit: 100 })
            .process_nodes
            .into_iter()
            .find(|row| row.pid == 42)
            .expect("process node");
        assert_eq!(node.end_timestamp_ms, Some(2_000));
        assert_eq!(node.exit_code, Some(0));
        assert_eq!(node.exit_signal, Some(2));
        assert_eq!(node.status.as_deref(), Some("failure"));
    }

    #[test]
    fn process_node_id_survives_pid_reuse() {
        let mut view = MaterializedView::new();
        let first_exec = process_node_id(&mut view, 1_000, "EXEC", None, None);
        let second_execve = process_node_id(&mut view, 1_500, "EXEC", None, None);
        let first_exit = process_node_id(&mut view, 2_000, "EXIT", Some(0), None);
        let second_exec = process_node_id(&mut view, 3_000, "EXEC", None, None);
        let second_exit = process_node_id(&mut view, 4_000, "EXIT", Some(1), None);

        assert_eq!(first_exec, second_execve);
        assert_eq!(first_exec, first_exit);
        assert_eq!(second_exec, second_exit);
        assert_ne!(first_exec, second_exec);
    }

    #[test]
    fn process_node_id_keeps_overlapping_instances_of_one_pid_separate() {
        let mut view = MaterializedView::new();
        let first = process_node_id(&mut view, 1_000, "EXEC", None, Some(10));
        let second = process_node_id(&mut view, 1_500, "EXEC", None, Some(20));
        let first_exit = process_node_id(&mut view, 2_000, "EXIT", Some(0), Some(10));
        let second_exit = process_node_id(&mut view, 3_000, "EXIT", Some(1), Some(20));

        assert_ne!(first, second);
        assert_eq!(first, first_exit);
        assert_eq!(second, second_exit);
    }

    #[test]
    fn process_node_id_keeps_same_millisecond_instances_separate() {
        let mut view = MaterializedView::new();
        let first = process_node_id(&mut view, 1_000, "EXEC", None, Some(10));
        let second = process_node_id(&mut view, 1_000, "EXEC", None, Some(20));

        assert_ne!(first, second);
        assert_eq!(
            process_node_id(&mut view, 2_000, "EXIT", Some(0), Some(10)),
            first
        );
        assert_eq!(
            process_node_id(&mut view, 3_000, "EXIT", Some(0), Some(20)),
            second
        );
    }

    #[test]
    fn keyless_exit_does_not_close_a_keyed_instance() {
        let mut view = MaterializedView::new();
        let keyed_exec = process_node_id(&mut view, 1_000, "EXEC", None, Some(10));
        let keyless_exit = process_node_id(&mut view, 2_000, "EXIT", Some(0), None);

        assert_ne!(keyed_exec, keyless_exit);
        assert_eq!(
            process_node_id(&mut view, 3_000, "EXIT", Some(0), Some(10)),
            keyed_exec
        );
    }

    #[test]
    fn keyless_exit_is_ambiguous_when_a_pid_has_multiple_keyed_instances() {
        let mut view = MaterializedView::new();
        let first = process_node_id(&mut view, 1_000, "EXEC", None, Some(10));
        let second = process_node_id(&mut view, 1_100, "EXEC", None, Some(20));
        let keyless_exit = process_node_id(&mut view, 2_000, "EXIT", Some(0), None);

        assert_ne!(keyless_exit, first);
        assert_ne!(keyless_exit, second);
        assert_eq!(
            process_node_id(&mut view, 3_000, "EXIT", Some(0), Some(10)),
            first
        );
        assert_eq!(
            process_node_id(&mut view, 4_000, "EXIT", Some(0), Some(20)),
            second
        );
    }

    #[test]
    fn llm_request_audit_survives_response_pairing() {
        let mut view = MaterializedView::new();
        let req = Event::new_with_timestamp(
            1_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "request",
                "method": "POST",
                "path": "/v1/messages",
                "headers": { "host": "api.anthropic.com" },
                "body": "{\"model\":\"claude-sonnet\"}"
            }),
        );
        let resp = Event::new_with_timestamp(
            2_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "response",
                "status_code": 200,
                "headers": { "host": "api.anthropic.com" },
                "body": "{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}"
            }),
        );

        view.ingest_event(&req).expect("ingest request");
        view.ingest_event(&resp).expect("ingest response");

        let snapshot = view.export_snapshot(crate::model::SnapshotOptions { audit_limit: 100 });
        let llm_audits = snapshot
            .audit_events
            .iter()
            .filter(|row| row.audit_type == "llm")
            .collect::<Vec<_>>();
        let llm_actions = llm_audits
            .iter()
            .filter_map(|row| row.action.as_deref())
            .collect::<Vec<_>>();
        assert!(llm_actions.contains(&"request"));
        assert!(llm_actions.contains(&"call"));
        assert!(
            llm_audits
                .iter()
                .all(|row| row.view_source == "view" && row.confidence == Some(0.75))
        );
    }

    #[test]
    fn llm_call_keeps_exact_request_id_match_confidence() {
        let mut view = MaterializedView::new();
        let req = Event::new_with_timestamp(
            1_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "request_id": "req-exact",
                "message_type": "request",
                "method": "POST",
                "path": "/v1/messages",
                "headers": { "host": "api.anthropic.com" },
                "body": "{\"model\":\"claude-sonnet\"}"
            }),
        );
        let resp = Event::new_with_timestamp(
            2_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "request_id": "req-exact",
                "message_type": "response",
                "status_code": 200,
                "headers": { "host": "api.anthropic.com" },
                "body": "{\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}"
            }),
        );

        view.ingest_event(&req).expect("ingest request");
        view.ingest_event(&resp).expect("ingest response");

        let calls = view.llm_call_rows(10);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].view_source, "view");
        assert_eq!(calls[0].confidence, Some(0.95));
    }

    #[test]
    fn orphan_llm_response_keeps_low_confidence() {
        let mut view = MaterializedView::new();
        let resp = Event::new_with_timestamp(
            2_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "request_id": "missing-request",
                "message_type": "response",
                "status_code": 200,
                "headers": { "host": "api.anthropic.com" },
                "body": "{\"model\":\"claude-sonnet\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}"
            }),
        );

        view.ingest_event(&resp).expect("ingest orphan response");

        let calls = view.llm_call_rows(10);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].view_source, "view");
        assert_eq!(calls[0].confidence, Some(0.35));
    }

    #[test]
    fn llm_call_health_promotes_pending_to_complete() {
        let mut view = MaterializedView::new();
        let req = Event::new_with_timestamp(
            1_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "request",
                "method": "POST",
                "path": "/v1/chat/completions",
                "headers": { "host": "api.openai.com" },
                "body": "{\"model\":\"gpt-test\",\"metadata\":{\"session_id\":\"sess-1\"}}"
            }),
        );

        view.ingest_event(&req).expect("ingest request");
        let pending = view.llm_call_rows(10);
        assert_eq!(pending[0].status, "pending");
        assert_eq!(pending[0].session_id.as_deref(), Some("sess-1"));
        assert_eq!(pending[0].call_kind.as_deref(), Some("chat"));

        let resp = Event::new_with_timestamp(
            2_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "response",
                "status_code": 200,
                "headers": { "host": "api.openai.com" },
                "body": "{\"choices\":[{\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2}}"
            }),
        );

        view.ingest_event(&resp).expect("ingest response");
        let complete = view.llm_call_rows(10);
        assert_eq!(complete[0].status, "complete");
        assert_eq!(complete[0].finish_reason.as_deref(), Some("stop"));
        assert_eq!(complete[0].total_tokens, 3);
    }

    #[test]
    fn llm_call_health_marks_http_errors() {
        let mut view = MaterializedView::new();
        let req = Event::new_with_timestamp(
            1_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "request",
                "method": "POST",
                "path": "/v1/chat/completions",
                "headers": { "host": "api.openai.com" },
                "body": "{\"model\":\"gpt-test\"}"
            }),
        );
        let resp = Event::new_with_timestamp(
            2_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "response",
                "status_code": 429,
                "headers": { "host": "api.openai.com" },
                "body": "{\"error\":{\"message\":\"rate limited\"}}"
            }),
        );

        view.ingest_event(&req).expect("ingest request");
        view.ingest_event(&resp).expect("ingest response");
        let calls = view.llm_call_rows(10);
        assert_eq!(calls[0].status, "error");
        assert_eq!(calls[0].error_type.as_deref(), Some("http_429"));
    }

    #[test]
    fn exchange_id_pairs_cross_thread_response_before_legacy_fallback() {
        let mut view = MaterializedView::new();
        let request = Event::new_with_timestamp(
            1_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "request",
                "method": "POST",
                "path": "/v1/chat/completions",
                "protocol": "HTTP/2",
                "headers": { "host": "api.openai.com" },
                "body": "{\"model\":\"gpt-test\"}",
                "connection_id": "conn-1",
                "stream_id": 3,
                "http_exchange_id": "exchange-1",
                "correlation_method": "h2_stream",
                "correlation_status": "exact",
                "correlation_version": 2,
                "confidence": 1.0
            }),
        );
        let response = Event::new_with_timestamp(
            2_000,
            "sse_processor".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 99,
                "protocol": "HTTP/2",
                "connection_id": "conn-1",
                "stream_id": 3,
                "http_exchange_id": "exchange-1",
                "response_id": "chatcmpl-1",
                "correlation_method": "h2_stream",
                "correlation_status": "exact",
                "correlation_version": 2,
                "confidence": 1.0,
                "completion_reason": "done",
                "text_content": "ok",
                "json_content": "",
                "sse_events": [
                    { "parsed_data": { "usage": { "prompt_tokens": 2, "completion_tokens": 3 } } }
                ]
            }),
        );

        view.ingest_event(&request).unwrap();
        view.ingest_event(&response).unwrap();
        let calls = view.llm_call_rows(10);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].http_exchange_id.as_deref(), Some("exchange-1"));
        assert_eq!(calls[0].connection_id.as_deref(), Some("conn-1"));
        assert_eq!(calls[0].stream_id, Some(3));
        assert_eq!(calls[0].response_id.as_deref(), Some("chatcmpl-1"));
        assert_eq!(calls[0].correlation_method.as_deref(), Some("h2_stream"));
        assert_eq!(calls[0].confidence, Some(1.0));
        assert_eq!(calls[0].total_tokens, 5);
    }

    #[test]
    fn expired_exchange_is_persisted_with_timeout_reason() {
        let mut view = MaterializedView::new();
        let request = Event::new_with_timestamp(
            1_000,
            "http_parser".to_string(),
            42,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "request",
                "method": "POST",
                "path": "/v1/chat/completions",
                "headers": { "host": "api.openai.com" },
                "body": "{\"model\":\"gpt-test\"}",
                "connection_id": "conn-timeout",
                "stream_id": 1,
                "http_exchange_id": "exchange-timeout",
                "correlation_method": "h2_stream",
                "correlation_status": "exact",
                "correlation_version": 2,
                "confidence": 1.0
            }),
        );
        let later_event = Event::new_with_timestamp(
            1_000 + PENDING_REQUEST_TTL_MS + 1,
            "system".to_string(),
            0,
            "system".to_string(),
            json!({ "cpu_percent": 1.0 }),
        );

        view.ingest_event(&request).unwrap();
        view.ingest_event(&later_event).unwrap();
        let calls = view.llm_call_rows(10);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].status, "pending");
        assert_eq!(calls[0].correlation_status.as_deref(), Some("unlinked"));
        assert_eq!(calls[0].completion_reason.as_deref(), Some("timeout"));
    }

    #[test]
    fn explicit_exchange_miss_cannot_consume_legacy_thread_request() {
        let mut view = MaterializedView::new();
        let request = Event::new_with_timestamp(
            1000,
            "http_parser".into(),
            42,
            "agent".into(),
            json!({
                "tid": 7, "message_type": "request", "method": "POST", "path": "/v1/messages",
                "body": "{\"model\":\"test\"}"
            }),
        );
        let response = Event::new_with_timestamp(
            2000,
            "sse_processor".into(),
            42,
            "agent".into(),
            json!({
                "tid": 7, "http_exchange_id": "another-exchange", "correlation_version": 2,
                "text_content": "unrelated", "json_content": "{}"
            }),
        );
        view.ingest_event(&request).unwrap();
        view.ingest_event(&response).unwrap();
        let rows = view.llm_call_rows(10);
        assert_eq!(rows.len(), 2);
        assert_eq!(view.pending.get(&(42, 7)).unwrap().len(), 1);
        assert!(
            rows.iter()
                .any(|row| row.status == "pending" && row.http_exchange_id.is_none())
        );
        assert!(rows.iter().any(
            |row| row.http_exchange_id.as_deref() == Some("another-exchange")
                && row.correlation_status.as_deref() == Some("unlinked")
        ));
    }

    #[test]
    fn projects_file_actions_outcomes_and_keeps_reads_distinct_from_mutations() {
        let mut view = MaterializedView::new();

        for (ts, comm, data) in [
            // Legacy writable open -> action="write", status="observed"
            (
                1000,
                "claude",
                json!({
                    "event": "FILE_OPEN",
                    "filepath": "/tmp/legacy.txt",
                    "flags": 1
                }),
            ),
            // Legacy readonly open -> ignored
            (
                1001,
                "claude",
                json!({
                    "event": "FILE_OPEN",
                    "filepath": "/tmp/readonly.txt",
                    "flags": 0
                }),
            ),
            // Explicit ETW file events
            (
                1002,
                "codex.exe",
                json!({
                    "event": "FILE_CREATE",
                    "action": "create",
                    "outcome": "success",
                    "path": r"C:\work\created.txt"
                }),
            ),
            (
                1003,
                "codex.exe",
                json!({
                    "event": "FILE_DELETE",
                    "action": "delete",
                    "outcome": "failure",
                    "nt_status": "0xC0000121",
                    "path": r"C:\work\locked.txt"
                }),
            ),
            (
                1004,
                "codex.exe",
                json!({
                    "event": "FILE_WRITE",
                    "action": "write",
                    "outcome": "unknown",
                    "path": r"C:\work\inflight.txt"
                }),
            ),
            (
                1005,
                "codex.exe",
                json!({
                    "event": "FILE_READ",
                    "action": "read",
                    "outcome": "success",
                    "path": r"C:\work\readme.md"
                }),
            ),
            (
                1006,
                "codex.exe",
                json!({
                    "event": "FILE_OPEN",
                    "action": "open",
                    "outcome": "failure",
                    "nt_status": "0xC0000022",
                    "path": r"C:\work\secret.txt"
                }),
            ),
        ] {
            view.ingest_event(&Event::new_with_timestamp(
                ts,
                "process".to_string(),
                42,
                comm.to_string(),
                data,
            ))
            .unwrap();
        }

        let audits = view.audit_rows(Some("file"), 20);
        assert_eq!(audits.len(), 6);
        let by_target: std::collections::HashMap<_, _> = audits
            .iter()
            .filter_map(|row| row.target.as_deref().map(|t| (t, row)))
            .collect();

        assert!(!by_target.contains_key("/tmp/readonly.txt"));
        assert_eq!(by_target["/tmp/legacy.txt"].action.as_deref(), Some("write"));
        assert_eq!(by_target["/tmp/legacy.txt"].status.as_deref(), Some("observed"));

        assert_eq!(by_target[r"C:\work\created.txt"].action.as_deref(), Some("create"));
        assert_eq!(by_target[r"C:\work\created.txt"].status.as_deref(), Some("success"));

        assert_eq!(by_target[r"C:\work\locked.txt"].action.as_deref(), Some("delete"));
        assert_eq!(by_target[r"C:\work\locked.txt"].status.as_deref(), Some("failure"));

        assert_eq!(by_target[r"C:\work\inflight.txt"].action.as_deref(), Some("write"));
        assert_eq!(by_target[r"C:\work\inflight.txt"].status.as_deref(), Some("unknown"));

        // Reads never become "write"
        assert_eq!(by_target[r"C:\work\readme.md"].action.as_deref(), Some("read"));
        assert_eq!(by_target[r"C:\work\readme.md"].status.as_deref(), Some("success"));

        // Failed open renders as open + failure
        assert_eq!(by_target[r"C:\work\secret.txt"].action.as_deref(), Some("open"));
        assert_eq!(by_target[r"C:\work\secret.txt"].status.as_deref(), Some("failure"));
    }

    fn mcp_stdio_rpc(timestamp: u64, pid: u32, direction: &str, payload: Value) -> Event {
        let kind = if payload.get("method").is_some() {
            "request"
        } else {
            "response"
        };
        let mut data = json!({
            "direction": direction,
            "fd": if direction == "READ" { 0 } else { 1 },
            "data": payload.to_string(),
            "rpc_kind": kind,
            "rpc_id": payload["id"].to_string(),
            "rpc_payload": payload.clone(),
        });
        if let Some(method) = payload.get("method") {
            data["rpc_method"] = method.clone();
        }
        if let Some(name) = payload.pointer("/params/name") {
            data["rpc_tool_name"] = name.clone();
        }
        Event::new_with_timestamp(timestamp, "stdio".to_string(), pid, "mcp".to_string(), data)
    }

    fn tools_call(id: u64) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": "echo", "arguments": {"text": "hi"}}})
    }

    fn tool_rows(view: &MaterializedView) -> Vec<ToolCallRow> {
        view.export_snapshot(crate::model::SnapshotOptions { audit_limit: 100 })
            .tool_calls
    }

    #[test]
    fn mcp_stdio_reply_in_the_request_direction_does_not_complete_the_call() {
        // The server READs tools/call id 7, then sends its own roots/list with
        // id 7; the client's reply to that is also a READ on the server and
        // must not complete the tool call. The server's WRITE of id 7 does.
        let mut view = MaterializedView::new();
        view.ingest_event(&mcp_stdio_rpc(1_000, 42, "READ", tools_call(7)))
            .unwrap();
        view.ingest_event(&mcp_stdio_rpc(
            1_005,
            42,
            "READ",
            json!({"jsonrpc": "2.0", "id": 7, "result": {"roots": []}}),
        ))
        .unwrap();
        assert_eq!(tool_rows(&view)[0].status.as_deref(), Some("observed"));

        view.ingest_event(&mcp_stdio_rpc(
            1_020,
            42,
            "WRITE",
            json!({"jsonrpc": "2.0", "id": 7, "result": {"content": []}}),
        ))
        .unwrap();
        let rows = tool_rows(&view);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status.as_deref(), Some("success"));
        assert_eq!(rows[0].duration_ms, Some(20));
        assert_eq!(rows[0].output, json!({"content": []}));
    }

    #[test]
    fn mcp_stdio_response_from_another_process_completes_in_the_same_direction() {
        // Client pid 10 WRITEs the request, server pid 20 WRITEs the response.
        let mut view = MaterializedView::new();
        view.ingest_event(&mcp_stdio_rpc(1_000, 10, "WRITE", tools_call(1)))
            .unwrap();
        view.ingest_event(&mcp_stdio_rpc(
            1_002,
            20,
            "READ",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"roots": []}}),
        ))
        .unwrap();
        assert_eq!(tool_rows(&view)[0].status.as_deref(), Some("observed"));

        view.ingest_event(&mcp_stdio_rpc(
            1_010,
            20,
            "WRITE",
            json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
        ))
        .unwrap();
        assert_eq!(tool_rows(&view)[0].status.as_deref(), Some("success"));
    }

    fn tool_result(id: u64, text: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": {"content": text}})
    }

    #[test]
    fn mcp_stdio_reused_request_id_keeps_both_calls() {
        let mut view = MaterializedView::new();
        for (start, text) in [(1_000, "first"), (2_000, "second")] {
            view.ingest_event(&mcp_stdio_rpc(start, 42, "READ", tools_call(1)))
                .unwrap();
            view.ingest_event(&mcp_stdio_rpc(
                start + 10,
                42,
                "WRITE",
                tool_result(1, text),
            ))
            .unwrap();
        }

        let mut rows = tool_rows(&view);
        rows.sort_by_key(|row| row.timestamp_ms);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].output["content"], "first");
        assert_eq!(rows[1].output["content"], "second");
        assert!(rows.iter().all(|row| row.duration_ms == Some(10)));
    }

    #[test]
    fn mcp_stdio_same_id_on_two_servers_pairs_with_its_own_response() {
        let mut view = MaterializedView::new();
        for (timestamp, pid) in [(1_000, 42), (1_001, 43)] {
            view.ingest_event(&mcp_stdio_rpc(timestamp, pid, "READ", tools_call(1)))
                .unwrap();
        }
        for (timestamp, pid, text) in [(1_010, 43, "from 43"), (1_020, 42, "from 42")] {
            view.ingest_event(&mcp_stdio_rpc(
                timestamp,
                pid,
                "WRITE",
                tool_result(1, text),
            ))
            .unwrap();
        }

        let rows = tool_rows(&view);
        assert_eq!(rows.len(), 2);
        for row in rows {
            let pid = row.related_pid.unwrap();
            assert_eq!(row.output["content"], format!("from {pid}"));
        }
    }

    #[test]
    fn mcp_stdio_same_id_on_two_fds_of_one_client_is_not_guessed() {
        // With --stdio-all-fds a client's pipes to two servers share its PID,
        // and nothing in the capture says which pipes belong together.
        let mut view = MaterializedView::new();
        for (timestamp, fd) in [(1_000, 20), (1_001, 30)] {
            let mut request = mcp_stdio_rpc(timestamp, 10, "WRITE", tools_call(1));
            request.data["fd"] = json!(fd);
            view.ingest_event(&request).unwrap();
        }
        let mut response = mcp_stdio_rpc(1_010, 10, "READ", tool_result(1, "from the first"));
        response.data["fd"] = json!(21);
        view.ingest_event(&response).unwrap();

        let rows = tool_rows(&view);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|row| row.status.as_deref() == Some("observed"))
        );
    }

    #[test]
    fn mcp_stdio_pending_call_expires_with_the_request_ttl() {
        // A response over stdiocap's capture size arrives truncated and is
        // never parsed, so its request must not stay pending forever.
        let mut view = MaterializedView::new();
        view.ingest_event(&mcp_stdio_rpc(1_000, 42, "READ", tools_call(9)))
            .unwrap();
        assert_eq!(view.pending_stdio_tools.len(), 1);

        let later = 1_000 + PENDING_REQUEST_TTL_MS + 1;
        view.ingest_event(&mcp_stdio_rpc(
            later,
            42,
            "WRITE",
            json!({"jsonrpc": "2.0", "id": 9, "result": {}}),
        ))
        .unwrap();
        assert!(view.pending_stdio_tools.is_empty());
        assert_eq!(tool_rows(&view)[0].status.as_deref(), Some("observed"));
    }

    #[test]
    fn mcp_stdio_tools_call_becomes_a_completed_tool_row() {
        let mut view = MaterializedView::new();
        let request = Event::new_with_timestamp(
            1_000,
            "stdio".to_string(),
            42,
            "mcp-server".to_string(),
            json!({
                "direction": "READ",
                "fd": 0,
                "data": "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\"}",
                "rpc_kind": "request",
                "rpc_method": "tools/call",
                "rpc_id": "7",
                "rpc_tool_name": "echo",
                "rpc_payload": {
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "tools/call",
                    "params": {"name": "echo", "arguments": {"text": "hello"}}
                }
            }),
        );
        let response = Event::new_with_timestamp(
            1_025,
            "stdio".to_string(),
            42,
            "mcp-server".to_string(),
            json!({
                "direction": "WRITE",
                "fd": 1,
                "data": "{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}",
                "rpc_kind": "response",
                "rpc_id": "7",
                "rpc_payload": {
                    "jsonrpc": "2.0",
                    "id": 7,
                    "result": {"content": [{"type": "text", "text": "echo:hello"}]}
                }
            }),
        );

        view.ingest_event(&request).expect("ingest MCP request");
        view.ingest_event(&response).expect("ingest MCP response");
        let snapshot = view.export_snapshot(crate::model::SnapshotOptions { audit_limit: 100 });

        assert_eq!(snapshot.tool_calls.len(), 1);
        let row = &snapshot.tool_calls[0];
        assert_eq!(row.tool_name.as_deref(), Some("echo"));
        assert_eq!(row.status.as_deref(), Some("success"));
        assert_eq!(row.duration_ms, Some(25));
        assert_eq!(row.output["content"][0]["text"], "echo:hello");
    }

    #[test]
    fn truncated_http_200_and_sse_provider_error_align_call_and_audit_status() {
        let mut view = MaterializedView::new();
        view.ingest_event(&Event::new_with_timestamp(
            1_000,
            "http_parser".to_string(),
            50,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "request",
                "http_exchange_id": "ex-trunc",
                "method": "POST",
                "path": "/v1/messages",
                "headers": { "host": "api.anthropic.com" },
                "body": "{\"model\":\"claude-sonnet-4\"}"
            }),
        ))
        .unwrap();
        view.ingest_event(&Event::new_with_timestamp(
            1_100,
            "http_parser".to_string(),
            50,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "response",
                "http_exchange_id": "ex-trunc",
                "status_code": 200,
                "body_truncated": true,
                "completion_reason": "truncated",
                "body": "{\"id\":\"msg_1\""
            }),
        ))
        .unwrap();

        view.ingest_event(&Event::new_with_timestamp(
            2_000,
            "http_parser".to_string(),
            50,
            "agent".to_string(),
            json!({
                "tid": 7,
                "message_type": "request",
                "http_exchange_id": "ex-err",
                "method": "POST",
                "path": "/v1/messages",
                "headers": { "host": "api.anthropic.com" },
                "body": "{\"model\":\"claude-sonnet-4\"}"
            }),
        ))
        .unwrap();
        view.ingest_event(&Event::new_with_timestamp(
            2_100,
            "sse_processor".to_string(),
            50,
            "agent".to_string(),
            json!({
                "tid": 7,
                "http_exchange_id": "ex-err",
                "status_code": 200,
                "completion_reason": "error",
                "incomplete": false,
                "text_content": "",
                "sse_events": [{ "event": "error", "parsed_data": { "type": "error", "error": { "type": "overloaded_error" } } }]
            }),
        ))
        .unwrap();

        let calls = view.llm_call_rows(50);
        let trunc_call = calls
            .iter()
            .find(|c| c.http_exchange_id.as_deref() == Some("ex-trunc"))
            .unwrap();
        assert_eq!(trunc_call.status, "partial");
        let err_call = calls
            .iter()
            .find(|c| c.http_exchange_id.as_deref() == Some("ex-err"))
            .unwrap();
        assert_eq!(err_call.status, "error");

        let audits = view.audit_rows(Some("llm"), 50);
        assert!(audits.iter().any(|a| a.id.contains(&trunc_call.id) && a.status.as_deref() == Some("partial")));
        assert!(audits.iter().any(|a| a.id.contains(&err_call.id) && a.status.as_deref() == Some("failure")));
    }

    #[test]
    fn streamed_anthropic_tool_uses_reconstructed_content_block_input() {
        let mut view = MaterializedView::new();
        view.ingest_event(&Event::new_with_timestamp(
            1_000,
            "http_parser".to_string(),
            77,
            "claude".to_string(),
            json!({
                "tid": 7,
                "message_type": "request",
                "http_exchange_id": "ex-todo",
                "method": "POST",
                "path": "/v1/messages",
                "headers": { "host": "api.anthropic.com" },
                "body": "{\"model\":\"claude-sonnet-4\"}"
            }),
        ))
        .unwrap();
        let json_content = json!({
            "content_blocks": [{
                "index": 0,
                "type": "tool_use",
                "id": "toolu_plan_1",
                "name": "TodoWrite",
                "partial_json": "{\"todos\":[{\"content\":\"ship\",\"status\":\"in_progress\"}]}",
                "input": { "todos": [{ "content": "ship", "status": "in_progress" }] },
                "complete": true
            }]
        })
        .to_string();
        view.ingest_event(&Event::new_with_timestamp(
            1_200,
            "sse_processor".to_string(),
            77,
            "claude".to_string(),
            json!({
                "tid": 7,
                "http_exchange_id": "ex-todo",
                "status_code": 200,
                "completion_reason": "done",
                "incomplete": false,
                "json_content": json_content,
                "sse_events": [{
                    "event": "content_block_start",
                    "parsed_data": {
                        "type": "content_block_start",
                        "index": 0,
                        "content_block": {
                            "type": "tool_use",
                            "id": "toolu_plan_1",
                            "name": "TodoWrite",
                            "input": {}
                        }
                    }
                }]
            }),
        ))
        .unwrap();

        let snap = view.export_snapshot(crate::model::SnapshotOptions { audit_limit: 50 });
        assert_eq!(snap.tool_calls.len(), 1);
        let tool = &snap.tool_calls[0];
        assert_eq!(tool.tool_name.as_deref(), Some("TodoWrite"));
        assert_eq!(tool.input["todos"][0]["content"], "ship");
        assert_eq!(tool.input["todos"][0]["status"], "in_progress");
    }

    #[test]
    fn mcp_stdio_distinguishes_numeric_and_string_rpc_ids() {
        let mut view = MaterializedView::new();
        let make = |ts: u64, dir: &str, payload: Value| {
            let mut ev = mcp_stdio_rpc(ts, 42, dir, payload);
            // Match mcp_stdio::stringify_rpc_id, which formats both 1 and "1" as "1".
            ev.data["rpc_id"] = json!("1");
            ev
        };
        // Concurrent request with numeric id 1 and string id "1" on the same PID/FD.
        view.ingest_event(&make(
            1_000,
            "READ",
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "num_tool", "arguments": {}}}),
        ))
        .unwrap();
        view.ingest_event(&make(
            1_005,
            "READ",
            json!({"jsonrpc": "2.0", "id": "1", "method": "tools/call", "params": {"name": "str_tool", "arguments": {}}}),
        ))
        .unwrap();
        // Answer string "1" first, then numeric 1.
        view.ingest_event(&make(
            1_015,
            "WRITE",
            json!({"jsonrpc": "2.0", "id": "1", "result": {"content": "str-reply"}}),
        ))
        .unwrap();
        view.ingest_event(&make(
            1_020,
            "WRITE",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"content": "num-reply"}}),
        ))
        .unwrap();

        let rows = tool_rows(&view);
        assert_eq!(rows.len(), 2);
        let num_row = rows.iter().find(|r| r.tool_name.as_deref() == Some("num_tool")).unwrap();
        let str_row = rows.iter().find(|r| r.tool_name.as_deref() == Some("str_tool")).unwrap();
        assert_eq!(num_row.output["content"], "num-reply");
        assert_eq!(str_row.output["content"], "str-reply");
        assert_eq!(num_row.tool_call_id.as_deref(), Some("1"));
        assert_eq!(str_row.tool_call_id.as_deref(), Some("1"));
    }

    #[test]
    fn stdio_mcp_correlates_mixed_typed_and_untyped_ids_and_ignores_null_id() {
        let mut view = MaterializedView::new();
        // Typed numeric request id = 7
        view.ingest_event(&Event::new_with_timestamp(
            1_000,
            "stdio".to_string(),
            500,
            "mcp-server".to_string(),
            json!({
                "direction": "READ",
                "fd": 0,
                "rpc_kind": "request",
                "rpc_id": "7",
                "rpc_method": "tools/call",
                "rpc_payload": {"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "legacy_match", "arguments": {}}}
            }),
        ))
        .unwrap();
        // Legacy response without payload.id, only stringified rpc_id = "7"
        view.ingest_event(&Event::new_with_timestamp(
            1_010,
            "stdio".to_string(),
            500,
            "mcp-server".to_string(),
            json!({
                "direction": "WRITE",
                "fd": 1,
                "rpc_kind": "response",
                "rpc_id": "7",
                "rpc_payload": {"jsonrpc": "2.0", "result": {"ok": true}}
            }),
        ))
        .unwrap();
        // Explicit JSON id: null must NOT correlate even if rpc_id fallback is populated.
        view.ingest_event(&Event::new_with_timestamp(
            1_020,
            "stdio".to_string(),
            500,
            "mcp-server".to_string(),
            json!({
                "direction": "READ",
                "fd": 0,
                "rpc_kind": "request",
                "rpc_id": "null",
                "rpc_method": "tools/call",
                "rpc_payload": {"jsonrpc": "2.0", "id": null, "method": "tools/call", "params": {"name": "null_id_tool", "arguments": {}}}
            }),
        ))
        .unwrap();
        view.ingest_event(&Event::new_with_timestamp(
            1_030,
            "stdio".to_string(),
            500,
            "mcp-server".to_string(),
            json!({
                "direction": "WRITE",
                "fd": 1,
                "rpc_kind": "response",
                "rpc_id": "null",
                "rpc_payload": {"jsonrpc": "2.0", "id": null, "result": {"ok": true}}
            }),
        ))
        .unwrap();

        let rows = tool_rows(&view);
        let matched = rows.iter().find(|r| r.tool_name.as_deref() == Some("legacy_match")).unwrap();
        assert_eq!(matched.status.as_deref(), Some("success"));
        assert_eq!(matched.output["ok"], true);
        let null_row = rows.iter().find(|r| r.tool_name.as_deref() == Some("null_id_tool")).unwrap();
        assert_eq!(null_row.status.as_deref(), Some("observed"));
        assert!(null_row.output.is_null());
    }

    #[test]
    fn incomplete_completion_reason_marks_partial_and_incomplete_anthropic_tool_input_stays_null() {
        let mut view = MaterializedView::new();
        let json_content = json!({
            "model": "claude-test",
            "content_blocks": [{
                "index": 0,
                "type": "tool_use",
                "id": "toolu_partial",
                "name": "TodoWrite",
                "partial_json": "{\"todos\":[{\"content\":\"half\"}]}",
                "input": null,
                "complete": false
            }]
        })
        .to_string();
        let sse = Event::new_with_timestamp(
            2_000,
            "sse_processor".to_string(),
            600,
            "claude".to_string(),
            json!({
                "message_type": "response",
                "host": "api.anthropic.com",
                "status_code": 200,
                "completion_reason": "decompression_error",
                "json_content": json_content
            }),
        );
        view.ingest_event(&sse).unwrap();

        let snap = view.export_snapshot(crate::view::SnapshotOptions { audit_limit: 10 });
        let call = view.llm_call_rows(10).into_iter().next().unwrap();
        assert_eq!(call.status, "partial");
        assert_eq!(snap.audit_events[0].status.as_deref(), Some("partial"));
        let tool = tool_rows(&view).into_iter().next().unwrap();
        assert_eq!(tool.tool_name.as_deref(), Some("TodoWrite"));
        assert!(tool.input.is_null(), "incomplete partial_json must not be parsed as authoritative input: {:?}", tool.input);
    }
}
