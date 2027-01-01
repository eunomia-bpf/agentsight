// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

//! OpenTelemetry GenAI exporter.
//!
//! Maps completed materialized `llm_call` rows onto
//! OpenTelemetry **GenAI semantic-convention** (`gen_ai.*`) spans and ships them
//! to an OpenTelemetry Collector via **OTLP/HTTP (JSON)** — the standard wire
//! format understood by the OTel Collector, Jaeger, Grafana Tempo, and the major
//! observability vendors. Because AgentSight captures the traffic at the kernel
//! (eBPF) level, this produces vendor-neutral GenAI telemetry for *any* agent
//! binary with **zero in-process instrumentation**.
//!
//! Spec: <https://opentelemetry.io/docs/specs/semconv/gen-ai/>
//!
//! Each completed call becomes one `chat {model}` CLIENT span. Correlation and
//! token extraction happen before this sink sees the row; this sink only maps
//! stable view data to OTLP.
//!
//! Tool rows are mapped as well. A tool request the model produced in a
//! response (no end time) becomes a `gen_ai.tool.call` event on that call's
//! chat span, and an executed tool (with an end time) becomes an
//! `execute_tool {name}` INTERNAL span. The view emits a response's tool rows
//! before the call row itself, so rows that belong to a call are held until the
//! call is exported and then share its trace, with the chat span as parent.
//!
//! Calls that carry an agent session id are grouped under one
//! `invoke_agent {name}` INTERNAL span per session and agent process: its chat
//! spans name it as parent, and an agent process started below another agent's
//! process becomes a child of that agent's span in the same trace. The span is
//! exported when the agent process exits (failure from a non-zero exit code
//! or a terminating signal),
//! or, best effort, when the exporter is dropped. It carries no
//! `gen_ai.usage.*`: usage stays on the chat spans, so a rollup that sums chat
//! spans counts each call once.
//!
//! Plan updates (Codex `update_plan`, Claude Code `TodoWrite`) of one session
//! are followed as one `plan` INTERNAL span, from the first update until one
//! marks every step completed (OK), or until the plan is cleared, its agent
//! exits or the exporter is dropped (status unset).
//!
use crate::analyzers::{AnalyzerError, RedactionMode, redact_json_value};
use crate::model::{LlmCallRow, ProcessNodeRow, ToolCallRow, ViewResult, ViewSink};
use crate::view::llm::provider_from_host;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Default OTLP/HTTP receiver endpoint (OpenTelemetry Collector).
const DEFAULT_OTLP_ENDPOINT: &str = "http://localhost:4318";

/// Calls whose tool rows are held while waiting for the call row. A call that
/// never completes would otherwise keep its rows forever.
const MAX_PENDING_TOOL_CALLS: usize = 1024;

/// Agents whose `invoke_agent` span is still open. The oldest is exported (and
/// forgotten) when more are open, so a recording that never sees its agents
/// exit stays bounded.
const MAX_OPEN_AGENTS: usize = 1024;

/// Processes remembered to find the agent a new agent process runs under.
const MAX_PROCESSES: usize = 65_536;

/// Plans whose `plan` span is still open, bounded like the open agents.
const MAX_OPEN_PLANS: usize = 1024;

/// Step counts of one plan update.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PlanCounts {
    steps: i64,
    completed: i64,
    in_progress: i64,
    pending: i64,
}

/// A plan, from its first update until an update marks every step completed.
#[derive(Clone, Debug)]
struct PlanSpan {
    session_id: Option<String>,
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    start_ms: u64,
    end_ms: u64,
    updates: i64,
    counts: PlanCounts,
    /// Tool call id of the last update, so the same call seen as a request
    /// and as an execution counts once.
    last_tool_call_id: Option<String>,
}

/// An agent invocation: one agent session in one process, open until that
/// process exits.
#[derive(Clone, Debug)]
struct AgentSpan {
    session_id: String,
    pid: Option<u32>,
    name: String,
    provider: Option<String>,
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    start_ms: u64,
    end_ms: u64,
}

#[derive(Clone, Default)]
struct SpanInput {
    start_unix_nano: u128,
    provider: String,
    server_address: String,
    model: Option<String>,
    conversation_id: Option<String>,
    max_tokens: Option<i64>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    protocol: Option<String>,
    connection_id: Option<String>,
    stream_id: Option<u32>,
    http_exchange_id: Option<String>,
    request_id: Option<String>,
    response_id: Option<String>,
    correlation_method: Option<String>,
    correlation_status: Option<String>,
    correlation_version: Option<u16>,
    completion_reason: Option<String>,
    call_status: Option<String>,
    confidence: Option<f32>,
    /// Opt-in: the request messages, captured only when content capture is on.
    input_messages: Option<String>,
}

/// Exports GenAI spans for LLM HTTP exchanges via OTLP/HTTP (JSON).
pub struct OtelExporter {
    /// Full traces URL, e.g. `http://localhost:4318/v1/traces`.
    traces_url: String,
    /// `service.name` reported on the OTLP Resource.
    service_name: String,
    /// Whether to attach prompt/completion content (`gen_ai.{input,output}.messages`).
    capture_content: bool,
    /// Redaction applied when `capture_content` is enabled.
    redaction_mode: RedactionMode,
    /// Trace IDs assigned to conversation/session identifiers in this recording.
    trace_ids: HashMap<String, String>,
    /// Recording-scoped trace used when a call has no correlation identifier.
    fallback_trace_id: String,
    /// Tool rows waiting for the LLM call they belong to, keyed by call id.
    pending_tools: HashMap<String, Vec<ToolCallRow>>,
    /// Call ids in `pending_tools`, oldest first, to bound the buffer.
    pending_order: VecDeque<String>,
    /// Open agent invocations keyed by session id.
    agents: HashMap<String, AgentSpan>,
    /// Session ids in `agents`, oldest first, to bound the map.
    agent_order: VecDeque<String>,
    /// Parent pid and process name of each process seen in the recording.
    processes: HashMap<u32, (Option<u32>, Option<String>)>,
    process_order: VecDeque<u32>,
    /// Open plans keyed by session (`session:{id}`) or, without one, by trace.
    plans: HashMap<String, PlanSpan>,
    /// Keys in `plans`, oldest first, to bound the map.
    plan_order: VecDeque<String>,
    /// Plan key and tool call id of recent updates that ended a plan, so the
    /// other copy of that update does not open a new one.
    ended_plan_updates: VecDeque<(String, String)>,
    /// Payloads exported by tests, instead of posting them.
    #[cfg(test)]
    sent: std::cell::RefCell<Vec<Value>>,
    client: Arc<Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>>,
}

impl OtelExporter {
    /// Create an exporter. `endpoint` is the OTLP/HTTP base (e.g.
    /// `http://collector:4318`); when `None`, `OTEL_EXPORTER_OTLP_ENDPOINT` is
    /// honored, falling back to `http://localhost:4318`. A full traces endpoint
    /// in `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` takes precedence and is used as-is.
    pub fn new(endpoint: Option<String>, capture_content: bool) -> Self {
        let traces_url = if let Ok(full) = std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") {
            full
        } else {
            let base = endpoint
                .or_else(|| std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok())
                .unwrap_or_else(|| DEFAULT_OTLP_ENDPOINT.to_string());
            format!("{}/v1/traces", base.trim_end_matches('/'))
        };

        let service_name =
            std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "agentsight".to_string());

        Self {
            traces_url,
            service_name,
            capture_content,
            redaction_mode: RedactionMode::Preview,
            trace_ids: HashMap::new(),
            fallback_trace_id: new_trace_id(),
            pending_tools: HashMap::new(),
            pending_order: VecDeque::new(),
            agents: HashMap::new(),
            agent_order: VecDeque::new(),
            processes: HashMap::new(),
            process_order: VecDeque::new(),
            plans: HashMap::new(),
            plan_order: VecDeque::new(),
            ended_plan_updates: VecDeque::new(),
            #[cfg(test)]
            sent: Default::default(),
            client: Arc::new(Client::builder(TokioExecutor::new()).build_http()),
        }
    }

    /// Override the content redaction strategy used when `capture_content` is enabled.
    pub fn with_redaction(mut self, mode: RedactionMode) -> Self {
        self.redaction_mode = mode;
        self
    }

    fn trace_id_for(&mut self, conversation_id: Option<&str>, session_id: Option<&str>) -> String {
        let key = conversation_id
            .filter(|id| !id.is_empty())
            .map(|id| format!("conversation:{id}"))
            .or_else(|| {
                session_id
                    .filter(|id| !id.is_empty())
                    .map(|id| format!("session:{id}"))
            });
        let Some(key) = key else {
            return self.fallback_trace_id.clone();
        };
        self.trace_ids
            .entry(key)
            .or_insert_with(new_trace_id)
            .clone()
    }

    /// Hold a tool row until the call it belongs to is exported. A row emitted
    /// again under the same id replaces the earlier one.
    fn hold_tool(&mut self, call_id: String, row: &ToolCallRow) {
        let rows = self.pending_tools.entry(call_id.clone()).or_default();
        if rows.is_empty() {
            self.pending_order.push_back(call_id);
        }
        match rows.iter_mut().find(|held| held.id == row.id) {
            Some(held) => *held = row.clone(),
            None => rows.push(row.clone()),
        }
        while self.pending_order.len() > MAX_PENDING_TOOL_CALLS {
            if let Some(oldest) = self.pending_order.pop_front() {
                self.pending_tools.remove(&oldest);
            }
        }
    }

    fn take_tools(&mut self, call_id: &str) -> Vec<ToolCallRow> {
        let rows = self.pending_tools.remove(call_id).unwrap_or_default();
        if !rows.is_empty() {
            self.pending_order.retain(|id| id != call_id);
        }
        rows
    }

    /// The open agent for a call's session, created on the call that first
    /// shows it. A new agent whose process descends from another open agent's
    /// process joins that agent's trace as its child.
    fn agent_for(&mut self, call: &LlmCallRow, conversation_id: Option<&str>) -> Option<String> {
        let session_id = call.session_id.as_deref().filter(|id| !id.is_empty())?;
        if let Some(agent) = self.agents.get_mut(session_id) {
            agent.start_ms = agent.start_ms.min(call.start_timestamp_ms);
            agent.end_ms = agent
                .end_ms
                .max(call.end_timestamp_ms.unwrap_or(call.start_timestamp_ms));
            return Some(session_id.to_string());
        }
        let parent = call.pid.and_then(|pid| self.parent_agent(pid, session_id));
        let (trace_id, parent_span_id) = match parent {
            Some((trace_id, span_id)) => {
                // Calls of the nested agent go to the parent's trace, unless an
                // explicit conversation id already names another trace.
                self.trace_ids
                    .entry(format!("session:{session_id}"))
                    .or_insert_with(|| trace_id.clone());
                (trace_id, Some(span_id))
            }
            None => (self.trace_id_for(conversation_id, Some(session_id)), None),
        };
        let agent = AgentSpan {
            session_id: session_id.to_string(),
            pid: call.pid,
            // The call's comm is the thread that wrote the TLS record (Claude
            // Code's is "HTTP Client"), so prefer the process name.
            name: call
                .pid
                .and_then(|pid| self.processes.get(&pid))
                .and_then(|(_, comm)| comm.clone())
                .or_else(|| call.comm.clone())
                .filter(|comm| !comm.is_empty())
                .unwrap_or_else(|| "agent".to_string()),
            provider: call.provider.clone(),
            trace_id,
            span_id: new_span_id(),
            parent_span_id,
            start_ms: call.start_timestamp_ms,
            end_ms: call.end_timestamp_ms.unwrap_or(call.start_timestamp_ms),
        };
        self.agents.insert(session_id.to_string(), agent);
        self.agent_order.push_back(session_id.to_string());
        while self.agent_order.len() > MAX_OPEN_AGENTS {
            if let Some(oldest) = self.agent_order.pop_front()
                && let Some(agent) = self.agents.remove(&oldest)
            {
                self.export(otlp_request(
                    &self.service_name,
                    vec![invoke_agent_span(&agent, None)],
                ));
            }
        }
        Some(session_id.to_string())
    }

    /// The trace and span of the nearest open agent, of another session, whose
    /// process is an ancestor of `pid`.
    fn parent_agent(&self, pid: u32, session_id: &str) -> Option<(String, String)> {
        let mut current = pid;
        for _ in 0..64 {
            let parent = self.processes.get(&current)?.0?;
            if parent == current || parent == 0 {
                return None;
            }
            if let Some(agent) = self
                .agents
                .values()
                .find(|agent| agent.pid == Some(parent) && agent.session_id != session_id)
            {
                return Some((agent.trace_id.clone(), agent.span_id.clone()));
            }
            current = parent;
        }
        None
    }

    fn remember_process(&mut self, row: &ProcessNodeRow) {
        let comm = row.comm.clone().filter(|comm| !comm.is_empty());
        match self.processes.get_mut(&row.pid) {
            Some(known) => {
                known.0 = row.ppid.or(known.0);
                known.1 = comm.or(known.1.take());
            }
            None => {
                self.processes.insert(row.pid, (row.ppid, comm));
                self.process_order.push_back(row.pid);
            }
        }
        while self.process_order.len() > MAX_PROCESSES {
            if let Some(oldest) = self.process_order.pop_front() {
                self.processes.remove(&oldest);
            }
        }
    }

    /// Export and forget every open agent running in `pid`.
    fn finish_agents(&mut self, pid: u32, end_ms: u64, exit: AgentExit) {
        let sessions: Vec<String> = self
            .agents
            .values()
            .filter(|agent| agent.pid == Some(pid))
            .map(|agent| agent.session_id.clone())
            .collect();
        for session_id in sessions {
            if let Some(mut agent) = self.agents.remove(&session_id) {
                self.agent_order.retain(|id| id != &session_id);
                agent.end_ms = agent.end_ms.max(end_ms);
                self.export(otlp_request(
                    &self.service_name,
                    vec![invoke_agent_span(&agent, Some(exit))],
                ));
            }
            // The agent will not update its plan again.
            self.finish_plan(&format!("session:{session_id}"));
        }
    }

    /// Follow a plan through a plan-update tool row placed in `trace_id`.
    /// The first update opens the plan; an update that marks every step
    /// completed, or that clears the plan, ends it.
    fn observe_plan(&mut self, row: &ToolCallRow, trace_id: &str, session_id: Option<&str>) {
        let Some(counts) = plan_counts(row) else {
            return;
        };
        let session_id = session_id
            .or(row.session_id.as_deref())
            .filter(|id| !id.is_empty());
        let key = match session_id {
            Some(id) => format!("session:{id}"),
            None => format!("trace:{trace_id}"),
        };
        let time_ms = row
            .end_timestamp_ms
            .or(row.start_timestamp_ms)
            .unwrap_or(row.timestamp_ms);
        let tool_call_id = row.tool_call_id.clone().filter(|id| !id.is_empty());
        match self.plans.get_mut(&key) {
            Some(plan) => {
                if tool_call_id.is_some() && plan.last_tool_call_id == tool_call_id {
                    return;
                }
                plan.start_ms = plan.start_ms.min(time_ms);
                plan.end_ms = plan.end_ms.max(time_ms);
                plan.updates += 1;
                plan.counts = counts;
                plan.last_tool_call_id = tool_call_id;
            }
            None => {
                let ended = tool_call_id.as_ref().is_some_and(|id| {
                    self.ended_plan_updates
                        .iter()
                        .any(|(ended_key, ended_id)| ended_key == &key && ended_id == id)
                });
                if counts.steps == 0 || ended {
                    return;
                }
                let parent_span_id = session_id
                    .and_then(|id| self.agents.get(id))
                    .filter(|agent| agent.trace_id == trace_id)
                    .map(|agent| agent.span_id.clone());
                self.plans.insert(
                    key.clone(),
                    PlanSpan {
                        session_id: session_id.map(str::to_string),
                        trace_id: trace_id.to_string(),
                        span_id: new_span_id(),
                        parent_span_id,
                        start_ms: time_ms,
                        end_ms: time_ms,
                        updates: 1,
                        counts,
                        last_tool_call_id: tool_call_id,
                    },
                );
                self.plan_order.push_back(key.clone());
                while self.plan_order.len() > MAX_OPEN_PLANS {
                    if let Some(oldest) = self.plan_order.pop_front() {
                        self.finish_plan(&oldest);
                    }
                }
            }
        }
        if counts.steps == 0 || counts.completed == counts.steps {
            if let Some(id) = row.tool_call_id.clone().filter(|id| !id.is_empty()) {
                self.ended_plan_updates.push_back((key.clone(), id));
                while self.ended_plan_updates.len() > MAX_OPEN_PLANS {
                    self.ended_plan_updates.pop_front();
                }
            }
            self.finish_plan(&key);
        }
    }

    /// Export and forget the open plan under `key`.
    fn finish_plan(&mut self, key: &str) {
        if let Some(plan) = self.plans.remove(key) {
            self.plan_order.retain(|open| open != key);
            self.export(otlp_request(&self.service_name, vec![plan_span(&plan)]));
        }
    }

    fn export(&self, payload: Value) {
        #[cfg(test)]
        {
            self.sent.borrow_mut().push(payload);
            return;
        }
        #[allow(unreachable_code)]
        let client = self.client.clone();
        let url = self.traces_url.clone();
        tokio::spawn(async move {
            if let Err(e) = post_otlp(&client, &url, payload).await {
                log::warn!("OtelExporter: failed to export span: {}", e);
            }
        });
    }
}

/// The LLM call a tool row was found in. The view builds these rows with
/// `conversation_id: conv-{llm_call_id}` (and `id: tool-{llm_call_id}-…`); the
/// conversation form is used because it holds the call id alone.
fn tool_call_llm_id(row: &ToolCallRow) -> Option<&str> {
    row.conversation_id
        .as_deref()
        .and_then(|id| id.strip_prefix("conv-"))
        .filter(|id| !id.is_empty())
}

fn tool_attributes(
    row: &ToolCallRow,
    capture_content: bool,
    redaction_mode: RedactionMode,
) -> Vec<Value> {
    let mut attributes = vec![attr_str(
        "gen_ai.tool.name",
        row.tool_name.as_deref().unwrap_or("unknown"),
    )];
    if let Some(call_id) = &row.tool_call_id {
        attributes.push(attr_str("gen_ai.tool.call.id", call_id));
    }
    if let Some(pid) = row.related_pid {
        attributes.push(attr_int("process.pid", pid as i64));
    }
    attributes.extend(plan_attributes(row));
    if capture_content {
        if !row.input.is_null() {
            attributes.push(attr_str(
                "gen_ai.tool.call.arguments",
                &redact_for_export(&row.input, redaction_mode),
            ));
        }
        if !row.output.is_null() {
            attributes.push(attr_str(
                "gen_ai.tool.call.result",
                &redact_for_export(&row.output, redaction_mode),
            ));
        }
    }
    attributes
}

/// Step counts of a plan update (Codex `update_plan`, Claude Code
/// `TodoWrite`). Only counts are exported, so a plan's progress is visible
/// without `--otel-capture-content`; the step text stays in the arguments.
fn plan_attributes(row: &ToolCallRow) -> Vec<Value> {
    plan_counts(row)
        .map(plan_count_attributes)
        .unwrap_or_default()
}

fn plan_count_attributes(counts: PlanCounts) -> Vec<Value> {
    vec![
        attr_int("agentsight.plan.steps", counts.steps),
        attr_int("agentsight.plan.steps.completed", counts.completed),
        attr_int("agentsight.plan.steps.in_progress", counts.in_progress),
        attr_int("agentsight.plan.steps.pending", counts.pending),
    ]
}

/// The step counts of a plan-update tool row, or `None` for any other row.
fn plan_counts(row: &ToolCallRow) -> Option<PlanCounts> {
    let name = row.tool_name.as_deref().unwrap_or_default();
    if !matches!(
        name.to_ascii_lowercase().as_str(),
        "update_plan" | "todowrite" | "todo_write"
    ) {
        return None;
    }
    // Function-call arguments can arrive as the JSON text the model wrote.
    let parsed;
    let input = match &row.input {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text).unwrap_or(Value::Null);
            &parsed
        }
        value => value,
    };
    let steps = input
        .get("plan")
        .or_else(|| input.get("todos"))
        .and_then(Value::as_array)?;
    let count = |status: &str| {
        steps
            .iter()
            .filter(|step| {
                step.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("pending")
                    == status
            })
            .count() as i64
    };
    Some(PlanCounts {
        steps: steps.len() as i64,
        completed: count("completed"),
        in_progress: count("in_progress"),
        pending: count("pending"),
    })
}

/// A plan as a `plan` INTERNAL span. A plan whose last update completed every
/// step is OK; one that was cleared, or still open when its agent exited or
/// the recording stopped, has an unset status.
fn plan_span(plan: &PlanSpan) -> Value {
    let mut attributes = plan_count_attributes(plan.counts);
    attributes.push(attr_int("agentsight.plan.updates", plan.updates));
    if let Some(session_id) = &plan.session_id {
        attributes.push(attr_str("agentsight.session.id", session_id));
    }
    let completed = plan.counts.steps > 0 && plan.counts.completed == plan.counts.steps;
    let mut span = json!({
        "traceId": plan.trace_id,
        "spanId": plan.span_id,
        "name": "plan",
        "kind": 1, // SPAN_KIND_INTERNAL
        "startTimeUnixNano": ((plan.start_ms as u128) * 1_000_000).to_string(),
        "endTimeUnixNano": ((plan.end_ms as u128) * 1_000_000).to_string(),
        "attributes": attributes,
        "status": { "code": if completed { 1 } else { 0 } },
    });
    if let Some(parent) = &plan.parent_span_id {
        span["parentSpanId"] = json!(parent);
    }
    span
}

/// A tool request seen in a model response, as an event on the chat span.
fn tool_request_event(
    row: &ToolCallRow,
    capture_content: bool,
    redaction_mode: RedactionMode,
) -> Value {
    let time_ms = row.start_timestamp_ms.unwrap_or(row.timestamp_ms);
    json!({
        "timeUnixNano": ((time_ms as u128) * 1_000_000).to_string(),
        "name": "gen_ai.tool.call",
        "attributes": tool_attributes(row, capture_content, redaction_mode),
    })
}

/// An executed tool as an `execute_tool` span, or `None` for a row without an
/// end time, which is a request rather than an execution.
fn execute_tool_span(
    row: &ToolCallRow,
    trace_id: &str,
    parent_span_id: Option<&str>,
    capture_content: bool,
    redaction_mode: RedactionMode,
) -> Option<Value> {
    let end_ms = row.end_timestamp_ms?;
    let start_ms = row
        .start_timestamp_ms
        .or_else(|| row.duration_ms.and_then(|d| end_ms.checked_sub(d)))
        .unwrap_or(end_ms);
    let mut attributes = vec![attr_str("gen_ai.operation.name", "execute_tool")];
    attributes.extend(tool_attributes(row, capture_content, redaction_mode));
    let failed = matches!(row.status.as_deref(), Some("error" | "failed" | "failure"));
    let status = if failed {
        json!({ "code": 2 })
    } else {
        json!({ "code": 1 })
    };
    let mut span = json!({
        "traceId": trace_id,
        "spanId": new_span_id(),
        "name": format!("execute_tool {}", row.tool_name.as_deref().unwrap_or("unknown")),
        "kind": 1, // SPAN_KIND_INTERNAL
        "startTimeUnixNano": ((start_ms as u128) * 1_000_000).to_string(),
        "endTimeUnixNano": ((end_ms as u128) * 1_000_000).to_string(),
        "attributes": attributes,
        "status": status,
    });
    if let Some(parent) = parent_span_id {
        span["parentSpanId"] = json!(parent);
    }
    Some(span)
}

/// An agent invocation as an `invoke_agent {name}` INTERNAL span. `exit` is
/// `Some` when the agent's process exit was seen: a non-zero exit code marks
/// the span ERROR, zero marks it OK. Without an exit the status stays unset.
/// Usage is never aggregated onto this span.
/// How an agent's process ended, as the process probe reported it.
#[derive(Debug, Clone, Copy)]
struct AgentExit {
    code: Option<i32>,
    signal: Option<i32>,
}

/// Name of a signal that commonly ends an agent, for `error.type`.
fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => return None,
    })
}

fn invoke_agent_span(agent: &AgentSpan, exit: Option<AgentExit>) -> Value {
    let mut attributes = vec![
        attr_str("gen_ai.operation.name", "invoke_agent"),
        attr_str("gen_ai.agent.name", &agent.name),
        attr_str("agentsight.session.id", &agent.session_id),
    ];
    if let Some(provider) = &agent.provider {
        attributes.push(attr_str("gen_ai.provider.name", provider));
    }
    if let Some(pid) = agent.pid {
        attributes.push(attr_int("process.pid", pid as i64));
    }
    let status = match exit {
        Some(AgentExit {
            signal: Some(signal),
            ..
        }) => {
            // Killed by a signal: interrupted or cancelled (SIGINT, SIGTERM,
            // SIGHUP), or crashed. The exit code is meaningless here.
            let name = signal_name(signal)
                .map(str::to_string)
                .unwrap_or_else(|| format!("signal {signal}"));
            attributes.push(attr_int("agentsight.process.exit.signal", signal as i64));
            attributes.push(attr_str("error.type", &name));
            json!({ "code": 2, "message": format!("killed by {name}") })
        }
        Some(AgentExit {
            code: Some(code), ..
        }) if code != 0 => {
            attributes.push(attr_int("process.exit.code", code as i64));
            json!({ "code": 2, "message": format!("exit code {code}") })
        }
        Some(AgentExit {
            code: Some(code), ..
        }) => {
            attributes.push(attr_int("process.exit.code", code as i64));
            json!({ "code": 1 })
        }
        Some(AgentExit { code: None, .. }) => json!({ "code": 1 }),
        None => json!({ "code": 0 }),
    };
    let mut span = json!({
        "traceId": agent.trace_id,
        "spanId": agent.span_id,
        "name": format!("invoke_agent {}", agent.name),
        "kind": 1, // SPAN_KIND_INTERNAL
        "startTimeUnixNano": ((agent.start_ms as u128) * 1_000_000).to_string(),
        "endTimeUnixNano": ((agent.end_ms as u128) * 1_000_000).to_string(),
        "attributes": attributes,
        "status": status,
    });
    if let Some(parent) = &agent.parent_span_id {
        span["parentSpanId"] = json!(parent);
    }
    span
}

/// Wrap spans in an OTLP/HTTP JSON `ExportTraceServiceRequest`.
fn otlp_request(service_name: &str, spans: Vec<Value>) -> Value {
    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [ attr_str("service.name", service_name) ]
            },
            "scopeSpans": [{
                "scope": { "name": "agentsight", "version": env!("CARGO_PKG_VERSION") },
                "spans": spans
            }]
        }]
    })
}

/// Add a call's held tool rows to its chat span payload: requests as events on
/// the chat span, executions as child spans in the same trace.
fn attach_tools(
    payload: &mut Value,
    tools: &[ToolCallRow],
    capture_content: bool,
    redaction_mode: RedactionMode,
) {
    let spans = &mut payload["resourceSpans"][0]["scopeSpans"][0]["spans"];
    let chat = &spans[0];
    let trace_id = chat["traceId"].as_str().unwrap_or_default().to_string();
    let span_id = chat["spanId"].as_str().unwrap_or_default().to_string();
    let mut events = Vec::new();
    let mut children = Vec::new();
    for row in tools {
        match execute_tool_span(
            row,
            &trace_id,
            Some(&span_id),
            capture_content,
            redaction_mode,
        ) {
            Some(span) => children.push(span),
            None => events.push(tool_request_event(row, capture_content, redaction_mode)),
        }
    }
    if !events.is_empty() {
        spans[0]["events"] = Value::Array(events);
    }
    if let Some(list) = spans.as_array_mut() {
        list.extend(children);
    }
}

/// Pull an integer token count from a usage object, tolerating both the
/// OpenAI (`prompt_tokens`/`completion_tokens`) and Anthropic/Responses
/// (`input_tokens`/`output_tokens`) field names.
fn usage_int(usage: &Value, names: &[&str]) -> Option<i64> {
    names
        .iter()
        .find_map(|n| usage.get(*n).and_then(|v| v.as_i64()))
}

/// Extract finish/stop reasons from a response body across provider shapes.
fn finish_reasons(body: &Value) -> Vec<String> {
    // OpenAI chat/completions: choices[].finish_reason
    if let Some(choices) = body.get("choices").and_then(|c| c.as_array()) {
        let reasons: Vec<String> = choices
            .iter()
            .filter_map(|c| {
                c.get("finish_reason")
                    .and_then(|r| r.as_str())
                    .map(String::from)
            })
            .collect();
        if !reasons.is_empty() {
            return reasons;
        }
    }
    // Anthropic messages: stop_reason
    if let Some(stop) = body.get("stop_reason").and_then(|v| v.as_str()) {
        return vec![stop.to_string()];
    }
    Vec::new()
}

/// Build an OTLP AnyValue JSON object for a string.
fn av_str(s: &str) -> Value {
    json!({ "stringValue": s })
}

/// Build an OTLP key/value attribute with a string value.
fn attr_str(key: &str, s: &str) -> Value {
    json!({ "key": key, "value": av_str(s) })
}

/// Build an OTLP key/value attribute with an int value (int64 is JSON-encoded as
/// a string per the OTLP/JSON spec).
fn attr_int(key: &str, n: i64) -> Value {
    json!({ "key": key, "value": { "intValue": n.to_string() } })
}

/// Build an OTLP key/value attribute with a double value.
fn attr_double(key: &str, n: f64) -> Value {
    json!({ "key": key, "value": { "doubleValue": n } })
}

/// Build an OTLP key/value attribute holding an array of strings.
fn attr_str_array(key: &str, items: &[String]) -> Value {
    let values: Vec<Value> = items.iter().map(|s| av_str(s)).collect();
    json!({ "key": key, "value": { "arrayValue": { "values": values } } })
}

/// Serialize a captured JSON value for OTLP export, applying content redaction unless disabled.
fn redact_for_export(value: &Value, mode: RedactionMode) -> String {
    if mode == RedactionMode::Disabled {
        return value.to_string();
    }
    let mut cloned = value.clone();
    let _ = redact_json_value(&mut cloned, mode);
    cloned.to_string()
}

/// Construct the OTLP/HTTP JSON `ExportTraceServiceRequest` body for a single
/// span built from a request/response pair.
fn build_otlp_payload(
    service_name: &str,
    trace_id: &str,
    span_id: &str,
    req: &SpanInput,
    end_unix_nano: u128,
    status_code: Option<u16>,
    response_body: Option<&Value>,
    capture_content: bool,
    redaction_mode: RedactionMode,
) -> Value {
    let model_name = req.model.as_deref().unwrap_or("unknown");

    let mut attributes = vec![
        attr_str("gen_ai.operation.name", "chat"),
        attr_str("gen_ai.provider.name", &req.provider),
        attr_str("server.address", &req.server_address),
    ];
    if let Some(conversation_id) = &req.conversation_id {
        attributes.push(attr_str("gen_ai.conversation.id", conversation_id));
    }
    if let Some(model) = &req.model {
        attributes.push(attr_str("gen_ai.request.model", model));
    }
    if let Some(mt) = req.max_tokens {
        attributes.push(attr_int("gen_ai.request.max_tokens", mt));
    }
    if let Some(t) = req.temperature {
        attributes.push(attr_double("gen_ai.request.temperature", t));
    }
    if let Some(p) = req.top_p {
        attributes.push(attr_double("gen_ai.request.top_p", p));
    }
    if let Some(protocol) = req.protocol.as_deref() {
        let (name, version) = protocol
            .split_once('/')
            .map(|(name, version)| (name.to_ascii_lowercase(), Some(version)))
            .unwrap_or_else(|| (protocol.to_ascii_lowercase(), None));
        attributes.push(attr_str("network.protocol.name", &name));
        if let Some(version) = version {
            attributes.push(attr_str("network.protocol.version", version));
        }
    }
    for (key, value) in [
        ("agentsight.connection.id", req.connection_id.as_deref()),
        (
            "agentsight.http.exchange.id",
            req.http_exchange_id.as_deref(),
        ),
        ("http.request.id", req.request_id.as_deref()),
        ("gen_ai.response.id", req.response_id.as_deref()),
        (
            "agentsight.correlation.method",
            req.correlation_method.as_deref(),
        ),
        (
            "agentsight.correlation.status",
            req.correlation_status.as_deref(),
        ),
        (
            "agentsight.completion.reason",
            req.completion_reason.as_deref(),
        ),
    ] {
        if let Some(value) = value {
            attributes.push(attr_str(key, value));
        }
    }
    if let Some(stream_id) = req.stream_id {
        attributes.push(attr_int("agentsight.http.stream_id", stream_id as i64));
    }
    if let Some(version) = req.correlation_version {
        attributes.push(attr_int("agentsight.correlation.version", version as i64));
    }
    if let Some(confidence) = req.confidence {
        attributes.push(attr_double(
            "agentsight.correlation.confidence",
            confidence as f64,
        ));
    }

    // Response-derived attributes.
    let mut span_status = json!({ "code": 1 }); // STATUS_CODE_OK
    if let Some(body) = response_body {
        if let Some(rmodel) = body.get("model").and_then(|v| v.as_str()) {
            attributes.push(attr_str("gen_ai.response.model", rmodel));
        }
        if let Some(id) = body.get("id").and_then(|v| v.as_str()) {
            attributes.push(attr_str("gen_ai.response.id", id));
        }
        if let Some(usage) = body.get("usage") {
            if let Some(input) = usage_int(usage, &["input_tokens", "prompt_tokens"]) {
                attributes.push(attr_int("gen_ai.usage.input_tokens", input));
            }
            if let Some(output) = usage_int(usage, &["output_tokens", "completion_tokens"]) {
                attributes.push(attr_int("gen_ai.usage.output_tokens", output));
            }
        }
        let reasons = finish_reasons(body);
        if !reasons.is_empty() {
            attributes.push(attr_str_array("gen_ai.response.finish_reasons", &reasons));
        }
        if capture_content {
            attributes.push(attr_str(
                "gen_ai.output.messages",
                &redact_for_export(body, redaction_mode),
            ));
        }
    }

    // HTTP error status or failed/incomplete call outcome -> span ERROR.
    if let Some(code) = status_code {
        attributes.push(attr_int("http.response.status_code", code as i64));
        if code >= 400 {
            span_status = json!({ "code": 2, "message": format!("HTTP {}", code) });
        }
    }
    if span_status["code"] != 2 {
        match req.call_status.as_deref() {
            Some("error") => {
                let message = req.completion_reason.as_deref().unwrap_or("provider error");
                span_status = json!({ "code": 2, "message": message });
            }
            Some("partial") => {
                let message = match req.completion_reason.as_deref() {
                    Some("done") | None => "incomplete response",
                    Some(reason) => reason,
                };
                span_status = json!({ "code": 2, "message": message });
            }
            _ => {}
        }
    }

    if capture_content && let Some(msgs) = &req.input_messages {
        attributes.push(attr_str("gen_ai.input.messages", msgs));
    }

    otlp_request(
        service_name,
        vec![json!({
            "traceId": trace_id,
            "spanId": span_id,
            "name": format!("chat {}", model_name),
            "kind": 3, // SPAN_KIND_CLIENT
            "startTimeUnixNano": req.start_unix_nano.to_string(),
            "endTimeUnixNano": end_unix_nano.to_string(),
            "attributes": attributes,
            "status": span_status
        })],
    )
}

fn new_trace_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn new_span_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

impl SpanInput {
    fn from_call(
        call: &LlmCallRow,
        capture_content: bool,
        redaction_mode: RedactionMode,
    ) -> Self {
        let request = &call.request;
        let host = call.host.as_deref().unwrap_or_default();
        Self {
            start_unix_nano: (call.start_timestamp_ms as u128) * 1_000_000,
            provider: call
                .provider
                .clone()
                .unwrap_or_else(|| provider_from_host(host)),
            server_address: host.to_string(),
            // The materialized row may carry a generic per-response ID here.
            // Only fields explicitly identified as a conversation or thread
            // are safe to use for grouping.
            conversation_id: explicit_conversation_id(request)
                .or_else(|| explicit_conversation_id(&call.response)),
            model: call.model.clone().or_else(|| {
                request
                    .get("model")
                    .and_then(Value::as_str)
                    .map(String::from)
            }),
            max_tokens: request
                .get("max_tokens")
                .or_else(|| request.get("max_output_tokens"))
                .and_then(Value::as_i64),
            temperature: request.get("temperature").and_then(Value::as_f64),
            top_p: request.get("top_p").and_then(Value::as_f64),
            protocol: call.protocol.clone(),
            connection_id: call.connection_id.clone(),
            stream_id: call.stream_id,
            http_exchange_id: call.http_exchange_id.clone(),
            request_id: call.request_id.clone(),
            response_id: call.response_id.clone(),
            correlation_method: call.correlation_method.clone(),
            correlation_status: call.correlation_status.clone(),
            correlation_version: call.correlation_version,
            completion_reason: call.completion_reason.clone(),
            call_status: Some(call.status.clone()),
            confidence: call.confidence,
            input_messages: capture_content
                .then(|| {
                    request
                        .get("messages")
                        .or_else(|| request.get("input"))
                        .map(|raw| redact_for_export(raw, redaction_mode))
                })
                .flatten(),
        }
    }
}

impl ViewSink for OtelExporter {
    fn llm_call(&mut self, call: &LlmCallRow) -> ViewResult<()> {
        let Some(end_ms) = call.end_timestamp_ms else {
            return Ok(());
        };
        let span_input = SpanInput::from_call(call, self.capture_content, self.redaction_mode);
        let agent = self.agent_for(call, span_input.conversation_id.as_deref());
        let trace_id = self.trace_id_for(
            span_input.conversation_id.as_deref(),
            call.session_id.as_deref(),
        );
        let span_id = new_span_id();
        let mut payload = build_otlp_payload(
            &self.service_name,
            &trace_id,
            &span_id,
            &span_input,
            (end_ms as u128) * 1_000_000,
            call.status_code,
            Some(&call.response),
            self.capture_content,
            self.redaction_mode,
        );
        if let Some(agent) = agent.and_then(|id| self.agents.get(&id))
            && agent.trace_id == trace_id
        {
            payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["parentSpanId"] =
                json!(agent.span_id);
        }
        let tools = self.take_tools(&call.id);
        attach_tools(
            &mut payload,
            &tools,
            self.capture_content,
            self.redaction_mode,
        );
        self.export(payload);
        for row in &tools {
            self.observe_plan(row, &trace_id, call.session_id.as_deref());
        }
        Ok(())
    }

    fn process_node(&mut self, row: &ProcessNodeRow) -> ViewResult<()> {
        if row.end_timestamp_ms.is_none() {
            self.remember_process(row);
        }
        if let Some(end_ms) = row.end_timestamp_ms {
            let exit = AgentExit {
                code: row.exit_code,
                signal: row.exit_signal,
            };
            self.finish_agents(row.pid, end_ms, exit);
        }
        Ok(())
    }

    fn tool_call(&mut self, row: &ToolCallRow) -> ViewResult<()> {
        if let Some(call_id) = tool_call_llm_id(row) {
            self.hold_tool(call_id.to_string(), row);
            return Ok(());
        }
        // Without a call link the synthetic ids are absent; group like a call
        // without a conversation id, by session or else the recording trace.
        let trace_id = self.trace_id_for(None, row.session_id.as_deref());
        if let Some(span) = execute_tool_span(
            row,
            &trace_id,
            None,
            self.capture_content,
            self.redaction_mode,
        ) {
            self.export(otlp_request(&self.service_name, vec![span]));
        }
        self.observe_plan(row, &trace_id, None);
        Ok(())
    }
}

impl Drop for OtelExporter {
    /// Best effort: agents and plans still open when the recording stops are
    /// exported with their last observed activity as end time and an unset
    /// status.
    fn drop(&mut self) {
        if (self.agents.is_empty() && self.plans.is_empty())
            || tokio::runtime::Handle::try_current().is_err()
        {
            return;
        }
        let spans: Vec<Value> = self
            .agent_order
            .iter()
            .filter_map(|id| self.agents.get(id))
            .map(|agent| invoke_agent_span(agent, None))
            .chain(
                self.plan_order
                    .iter()
                    .filter_map(|key| self.plans.get(key))
                    .map(plan_span),
            )
            .collect();
        self.export(otlp_request(&self.service_name, spans));
    }
}

fn explicit_conversation_id(body: &Value) -> Option<String> {
    [
        "/conversation_id",
        "/conversationId",
        "/thread_id",
        "/threadId",
        "/metadata/conversation_id",
        "/metadata/conversationId",
        "/metadata/thread_id",
        "/metadata/threadId",
        "/conversation/id",
        "/thread/id",
        "/response/conversation_id",
        "/response/conversationId",
        "/response/thread_id",
        "/response/threadId",
        "/response/conversation/id",
        "/response/thread/id",
    ]
    .iter()
    .filter_map(|path| body.pointer(path).and_then(Value::as_str))
    .find(|value| !value.is_empty())
    .map(str::to_string)
}

/// POST an OTLP/HTTP JSON trace payload to the collector.
async fn post_otlp(
    client: &Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>,
    url: &str,
    payload: Value,
) -> Result<(), AnalyzerError> {
    let body = serde_json::to_vec(&payload)?;
    let req = hyper::Request::builder()
        .method(hyper::Method::POST)
        .uri(url)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))?;

    let resp = client.request(req).await?;
    let status = resp.status();
    if !status.is_success() {
        let bytes = resp.into_body().collect().await?.to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        return Err(format!("collector returned {}: {}", status, text.trim()).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completed_call(
        id: &str,
        session_id: Option<&str>,
        conversation_id: Option<&str>,
        request: Value,
    ) -> LlmCallRow {
        LlmCallRow {
            id: id.to_string(),
            session_id: session_id.map(str::to_string),
            conversation_id: conversation_id.map(str::to_string),
            start_timestamp_ms: 1,
            end_timestamp_ms: Some(2),
            pid: Some(1),
            comm: Some("agent".to_string()),
            provider: Some("openai".to_string()),
            model: Some("model".to_string()),
            call_kind: Some("chat".to_string()),
            status: "complete".to_string(),
            error_type: None,
            finish_reason: None,
            host: Some("api.openai.com".to_string()),
            path: Some("/v1/chat/completions".to_string()),
            status_code: Some(200),
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            request,
            response: Value::Null,
            view_source: "view".to_string(),
            confidence: Some(0.75),
            ..Default::default()
        }
    }

    #[test]
    fn maps_providers() {
        assert_eq!(provider_from_host("api.openai.com"), "openai");
        assert_eq!(provider_from_host("api.anthropic.com"), "anthropic");
        assert_eq!(
            provider_from_host("generativelanguage.googleapis.com"),
            "gcp.gen_ai"
        );
        assert_eq!(
            provider_from_host("my-resource.openai.azure.com"),
            "azure.ai.openai"
        );
        // Unknown OpenAI-compatible host is reported as the host itself.
        assert_eq!(provider_from_host("localhost:8443"), "localhost:8443");
        assert_eq!(provider_from_host("www.codebuddy.ai"), "codebuddy");
        assert_eq!(provider_from_host("copilot.tencent.com"), "codebuddy");
    }

    #[test]
    fn parses_usage_both_shapes() {
        let openai = json!({ "usage": { "prompt_tokens": 12, "completion_tokens": 7 } });
        assert_eq!(
            usage_int(&openai["usage"], &["input_tokens", "prompt_tokens"]),
            Some(12)
        );
        assert_eq!(
            usage_int(&openai["usage"], &["output_tokens", "completion_tokens"]),
            Some(7)
        );

        let anthropic = json!({ "usage": { "input_tokens": 30, "output_tokens": 15 } });
        assert_eq!(
            usage_int(&anthropic["usage"], &["input_tokens", "prompt_tokens"]),
            Some(30)
        );
    }

    #[test]
    fn extracts_finish_reasons() {
        let openai = json!({ "choices": [{ "finish_reason": "stop" }] });
        assert_eq!(finish_reasons(&openai), vec!["stop".to_string()]);
        let anthropic = json!({ "stop_reason": "end_turn" });
        assert_eq!(finish_reasons(&anthropic), vec!["end_turn".to_string()]);
        let none = json!({ "foo": 1 });
        assert!(finish_reasons(&none).is_empty());
    }

    #[test]
    fn builds_payload_with_gen_ai_attributes() {
        let req = SpanInput {
            start_unix_nano: 1_000_000_000,
            provider: "openai".to_string(),
            server_address: "api.openai.com".to_string(),
            model: Some("gpt-4o".to_string()),
            conversation_id: Some("conv_123".to_string()),
            max_tokens: Some(256),
            temperature: Some(0.7),
            top_p: None,
            input_messages: None,
            ..Default::default()
        };
        let response = json!({
            "model": "gpt-4o-2024",
            "usage": { "prompt_tokens": 10, "completion_tokens": 5 },
            "choices": [{ "finish_reason": "stop" }]
        });
        let payload = build_otlp_payload(
            "agentsight",
            "0123456789abcdef0123456789abcdef",
            "0123456789abcdef",
            &req,
            2_000_000_000,
            Some(200),
            Some(&response),
            false,
            RedactionMode::Preview,
        );

        let span = &payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["name"], "chat gpt-4o");
        assert_eq!(span["kind"], 3);
        assert_eq!(span["startTimeUnixNano"], "1000000000");
        assert_eq!(span["endTimeUnixNano"], "2000000000");

        let attrs = span["attributes"].as_array().unwrap();
        let find = |k: &str| attrs.iter().find(|a| a["key"] == k).cloned();
        assert_eq!(
            find("gen_ai.operation.name").unwrap()["value"]["stringValue"],
            "chat"
        );
        assert_eq!(
            find("gen_ai.provider.name").unwrap()["value"]["stringValue"],
            "openai"
        );
        assert_eq!(
            find("gen_ai.request.model").unwrap()["value"]["stringValue"],
            "gpt-4o"
        );
        assert_eq!(
            find("gen_ai.conversation.id").unwrap()["value"]["stringValue"],
            "conv_123"
        );
        assert_eq!(
            explicit_conversation_id(&json!({ "conversation": { "id": "conv_123" } })).as_deref(),
            Some("conv_123")
        );
        assert_eq!(
            explicit_conversation_id(&json!({ "session_id": "sid_123" })),
            None
        );
        assert_eq!(
            find("gen_ai.request.max_tokens").unwrap()["value"]["intValue"],
            "256"
        );
        assert_eq!(
            find("gen_ai.usage.input_tokens").unwrap()["value"]["intValue"],
            "10"
        );
        assert_eq!(
            find("gen_ai.usage.output_tokens").unwrap()["value"]["intValue"],
            "5"
        );
        assert_eq!(span["status"]["code"], 1);
        // Content not captured by default.
        assert!(find("gen_ai.input.messages").is_none());
    }

    #[test]
    fn error_status_marks_span_error() {
        let req = SpanInput {
            start_unix_nano: 1,
            provider: "openai".to_string(),
            server_address: "api.openai.com".to_string(),
            model: Some("gpt-4o".to_string()),
            conversation_id: None,
            max_tokens: None,
            temperature: None,
            top_p: None,
            input_messages: None,
            ..Default::default()
        };
        let payload = build_otlp_payload(
            "agentsight",
            "t",
            "s",
            &req,
            2,
            Some(429),
            None,
            false,
            RedactionMode::Preview,
        );
        let span = &payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["status"]["code"], 2);
    }

    #[test]
    fn correlates_trace_ids_by_explicit_conversation_then_session() {
        let mut exporter = OtelExporter::new(Some("http://localhost:4318".to_string()), false);

        let conversation_a = exporter.trace_id_for(Some("conversation-a"), Some("session-a"));
        assert_eq!(
            conversation_a,
            exporter.trace_id_for(Some("conversation-a"), Some("session-b"))
        );
        assert_ne!(
            conversation_a,
            exporter.trace_id_for(Some("conversation-b"), Some("session-a"))
        );

        let session_a = exporter.trace_id_for(None, Some("session-a"));
        assert_eq!(session_a, exporter.trace_id_for(None, Some("session-a")));
        assert_ne!(session_a, exporter.trace_id_for(None, Some("session-b")));
    }

    #[test]
    fn per_response_conversation_ids_do_not_split_one_session() {
        let mut exporter = OtelExporter::new(Some("http://localhost:4318".to_string()), false);
        let first = completed_call("first", Some("session-a"), Some("chatcmpl-a"), json!({}));
        let second = completed_call("second", Some("session-a"), Some("chatcmpl-b"), json!({}));

        let first_input = SpanInput::from_call(&first, false, RedactionMode::Preview);
        let second_input = SpanInput::from_call(&second, false, RedactionMode::Preview);
        assert!(first_input.conversation_id.is_none());
        assert_eq!(
            exporter.trace_id_for(
                first_input.conversation_id.as_deref(),
                first.session_id.as_deref()
            ),
            exporter.trace_id_for(
                second_input.conversation_id.as_deref(),
                second.session_id.as_deref()
            )
        );
    }

    #[test]
    fn explicit_conversation_overrides_different_sessions() {
        let mut exporter = OtelExporter::new(Some("http://localhost:4318".to_string()), false);
        let first = completed_call(
            "first",
            Some("session-a"),
            None,
            json!({ "metadata": { "conversation_id": "conversation-a" } }),
        );
        let mut second = completed_call("second", Some("session-b"), None, json!({}));
        second.response = json!({ "thread": { "id": "conversation-a" } });

        let first_input = SpanInput::from_call(&first, false, RedactionMode::Preview);
        let second_input = SpanInput::from_call(&second, false, RedactionMode::Preview);
        assert_eq!(
            first_input.conversation_id.as_deref(),
            Some("conversation-a")
        );
        assert_eq!(first_input.conversation_id, second_input.conversation_id);
        assert_eq!(
            exporter.trace_id_for(
                first_input.conversation_id.as_deref(),
                first.session_id.as_deref()
            ),
            exporter.trace_id_for(
                second_input.conversation_id.as_deref(),
                second.session_id.as_deref()
            )
        );
    }

    #[test]
    fn uses_one_recording_trace_without_correlation_ids() {
        let mut exporter = OtelExporter::new(Some("http://localhost:4318".to_string()), false);
        assert_eq!(
            exporter.trace_id_for(None, None),
            exporter.trace_id_for(None, None)
        );
        assert_ne!(new_span_id(), new_span_id());
    }

    #[test]
    fn content_capture_redacts_secrets_according_to_redaction_mode() {
        let aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
        let openai = ["sk-proj-", "abc1234567890XYZ9876543210"].concat();
        let uri_pw = ["SuperSecret", "Pw99"].concat();
        let uri = format!("postgres://alice:{uri_pw}@db.internal:5432/prod");

        let mut call = completed_call(
            "secret-call",
            Some("session-s"),
            None,
            json!({
                "model": "gpt-4o",
                "messages": [{
                    "role": "user",
                    "content": format!("Use {aws} and {openai}")
                }]
            }),
        );
        call.response = json!({
            "id": "resp_1",
            "choices": [{ "message": { "content": format!("Connected to {uri}") } }]
        });

        let preview_input = SpanInput::from_call(&call, true, RedactionMode::Preview);
        let preview_payload = build_otlp_payload(
            "agentsight",
            "t",
            "s",
            &preview_input,
            2_000_000,
            Some(200),
            Some(&call.response),
            true,
            RedactionMode::Preview,
        );
        let preview_attrs = preview_payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0]
            ["attributes"]
            .as_array()
            .unwrap();
        let find_attr = |attrs: &[Value], k: &str| {
            attrs
                .iter()
                .find(|a| a["key"] == k)
                .and_then(|a| a["value"]["stringValue"].as_str())
                .map(str::to_string)
        };
        let in_preview = find_attr(preview_attrs, "gen_ai.input.messages").unwrap();
        let out_preview = find_attr(preview_attrs, "gen_ai.output.messages").unwrap();
        assert!(in_preview.contains("AKIA****MPLE"));
        assert!(in_preview.contains("sk-proj-****3210"));
        assert!(!in_preview.contains(&aws));
        assert!(out_preview.contains("postgres://alice:****@db.internal:5432/prod"));
        assert!(!out_preview.contains(&uri_pw));

        let full_input = SpanInput::from_call(&call, true, RedactionMode::Full);
        let full_payload = build_otlp_payload(
            "agentsight",
            "t",
            "s",
            &full_input,
            2_000_000,
            Some(200),
            Some(&call.response),
            true,
            RedactionMode::Full,
        );
        let full_attrs = full_payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["attributes"]
            .as_array()
            .unwrap();
        let in_full = find_attr(full_attrs, "gen_ai.input.messages").unwrap();
        let out_full = find_attr(full_attrs, "gen_ai.output.messages").unwrap();
        assert!(in_full.contains("[REDACTED:aws_access_key]"));
        assert!(in_full.contains("[REDACTED:provider_api_key]"));
        assert!(out_full.contains("[REDACTED:credential_uri]"));

        let disabled_input = SpanInput::from_call(&call, true, RedactionMode::Disabled);
        let disabled_payload = build_otlp_payload(
            "agentsight",
            "t",
            "s",
            &disabled_input,
            2_000_000,
            Some(200),
            Some(&call.response),
            true,
            RedactionMode::Disabled,
        );
        let disabled_attrs = disabled_payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0]
            ["attributes"]
            .as_array()
            .unwrap();
        assert!(
            find_attr(disabled_attrs, "gen_ai.input.messages")
                .unwrap()
                .contains(&aws)
        );

        let exporter_default = OtelExporter::new(Some("http://localhost:4318".to_string()), true);
        assert_eq!(exporter_default.redaction_mode, RedactionMode::Preview);
        let exporter_full = exporter_default.with_redaction(RedactionMode::Full);
        assert_eq!(exporter_full.redaction_mode, RedactionMode::Full);
    }

    fn tool_row(id: &str, conversation_id: Option<&str>, end: Option<u64>) -> ToolCallRow {
        ToolCallRow {
            id: id.to_string(),
            session_id: None,
            conversation_id: conversation_id.map(str::to_string),
            timestamp_ms: 1_500,
            tool_name: Some("bash".to_string()),
            tool_call_id: Some("toolu_1".to_string()),
            start_timestamp_ms: Some(1_500),
            end_timestamp_ms: end,
            duration_ms: None,
            status: Some(
                if end.is_some() {
                    "completed"
                } else {
                    "observed"
                }
                .to_string(),
            ),
            input: json!({ "command": "ls" }),
            output: Value::Null,
            related_pid: Some(42),
            related_event_id: None,
            view_source: "view".to_string(),
            confidence: Some(0.9),
        }
    }

    fn attr<'a>(attributes: &'a Value, key: &str) -> Option<&'a Value> {
        attributes
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == key)
            .map(|a| &a["value"])
    }

    #[test]
    fn links_tool_rows_to_their_call_by_conversation_id() {
        let row = tool_row("tool-llm-7-toolu_1", Some("conv-llm-7"), None);
        assert_eq!(tool_call_llm_id(&row), Some("llm-7"));
        assert_eq!(
            tool_call_llm_id(&tool_row("t", Some("thread_abc"), None)),
            None
        );
        assert_eq!(tool_call_llm_id(&tool_row("t", Some("conv-"), None)), None);
        assert_eq!(tool_call_llm_id(&tool_row("t", None, None)), None);
    }

    #[test]
    fn requests_become_chat_events_and_executions_child_spans() {
        let call = completed_call(
            "llm-7",
            Some("session-s"),
            None,
            json!({ "model": "gpt-4o" }),
        );
        let input = SpanInput::from_call(&call, false, RedactionMode::Preview);
        let mut payload = build_otlp_payload(
            "agentsight",
            "trace-1",
            "chat-span",
            &input,
            2_000_000,
            Some(200),
            None,
            false,
            RedactionMode::Preview,
        );
        let tools = vec![
            tool_row("tool-llm-7-a", Some("conv-llm-7"), None),
            tool_row("tool-llm-7-b", Some("conv-llm-7"), Some(1_800)),
        ];
        attach_tools(&mut payload, &tools, false, RedactionMode::Preview);

        let spans = payload["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap();
        assert_eq!(spans.len(), 2);
        let events = spans[0]["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["name"], "gen_ai.tool.call");
        assert_eq!(events[0]["timeUnixNano"], "1500000000");
        assert_eq!(
            attr(&events[0]["attributes"], "gen_ai.tool.name").unwrap()["stringValue"],
            "bash"
        );
        assert!(attr(&events[0]["attributes"], "gen_ai.tool.call.arguments").is_none());

        let child = &spans[1];
        assert_eq!(child["name"], "execute_tool bash");
        assert_eq!(child["kind"], 1);
        assert_eq!(child["traceId"], "trace-1");
        assert_eq!(child["parentSpanId"], "chat-span");
        assert_eq!(child["startTimeUnixNano"], "1500000000");
        assert_eq!(child["endTimeUnixNano"], "1800000000");
        assert_eq!(child["status"]["code"], 1);
        let attrs = &child["attributes"];
        assert_eq!(
            attr(attrs, "gen_ai.operation.name").unwrap()["stringValue"],
            "execute_tool"
        );
        assert_eq!(
            attr(attrs, "gen_ai.tool.call.id").unwrap()["stringValue"],
            "toolu_1"
        );
        assert_eq!(attr(attrs, "process.pid").unwrap()["intValue"], "42");
        assert!(attr(attrs, "gen_ai.conversation.id").is_none());
    }

    #[test]
    fn execute_tool_span_needs_an_end_time() {
        assert!(
            execute_tool_span(
                &tool_row("t", None, None),
                "t",
                None,
                false,
                RedactionMode::Preview
            )
            .is_none()
        );

        let mut row = tool_row("t", None, Some(5_000));
        row.start_timestamp_ms = None;
        row.duration_ms = Some(1_200);
        row.status = Some("error".to_string());
        let span = execute_tool_span(&row, "trace", None, false, RedactionMode::Preview).unwrap();
        assert_eq!(span["startTimeUnixNano"], "3800000000");
        assert_eq!(span["status"]["code"], 2);
        assert!(span.get("parentSpanId").is_none());
    }

    #[test]
    fn tool_content_is_opt_in_and_redacted() {
        let openai = ["sk-proj-", "abc1234567890XYZ9876543210"].concat();
        let mut row = tool_row("t", None, Some(2_000));
        row.input = json!({ "command": format!("curl -H 'Authorization: Bearer {openai}'") });
        row.output = json!({ "stdout": "ok" });

        let preview = execute_tool_span(&row, "t", None, true, RedactionMode::Preview).unwrap();
        let args =
            attr(&preview["attributes"], "gen_ai.tool.call.arguments").unwrap()["stringValue"]
                .as_str()
                .unwrap();
        assert!(!args.contains(&openai), "{args}");
        assert!(attr(&preview["attributes"], "gen_ai.tool.call.result").is_some());

        let disabled = execute_tool_span(&row, "t", None, true, RedactionMode::Disabled).unwrap();
        let raw =
            attr(&disabled["attributes"], "gen_ai.tool.call.arguments").unwrap()["stringValue"]
                .as_str()
                .unwrap();
        assert!(raw.contains(&openai));
    }

    #[test]
    fn plan_updates_export_step_counts_without_content() {
        let int = |attrs: &Value, key: &str| {
            attr(attrs, key).map(|v| v["intValue"].as_str().unwrap().to_string())
        };

        let mut codex = tool_row("t", None, Some(2_000));
        codex.tool_name = Some("update_plan".to_string());
        codex.input = json!({ "plan": [
            { "step": "secret step text", "status": "completed" },
            { "step": "b", "status": "in_progress" },
            { "step": "c", "status": "pending" },
            { "step": "d" },
        ]});
        let span = execute_tool_span(&codex, "t", None, false, RedactionMode::Preview).unwrap();
        let attrs = &span["attributes"];
        assert_eq!(int(attrs, "agentsight.plan.steps").as_deref(), Some("4"));
        assert_eq!(
            int(attrs, "agentsight.plan.steps.completed").as_deref(),
            Some("1")
        );
        assert_eq!(
            int(attrs, "agentsight.plan.steps.in_progress").as_deref(),
            Some("1")
        );
        assert_eq!(
            int(attrs, "agentsight.plan.steps.pending").as_deref(),
            Some("2")
        );
        assert!(!attrs.to_string().contains("secret step text"));

        // A model's tool request carries its arguments as JSON text.
        let mut claude = tool_row("t", None, None);
        claude.tool_name = Some("TodoWrite".to_string());
        claude.input = Value::String(
            r#"{"todos":[{"content":"x","status":"completed","activeForm":"x"}]}"#.to_string(),
        );
        let event = tool_request_event(&claude, false, RedactionMode::Preview);
        assert_eq!(
            int(&event["attributes"], "agentsight.plan.steps").as_deref(),
            Some("1")
        );
        assert_eq!(
            int(&event["attributes"], "agentsight.plan.steps.completed").as_deref(),
            Some("1")
        );

        let bash = execute_tool_span(
            &tool_row("t", None, Some(2_000)),
            "t",
            None,
            false,
            RedactionMode::Preview,
        )
        .unwrap();
        assert!(attr(&bash["attributes"], "agentsight.plan.steps").is_none());
    }

    #[test]
    fn held_tool_rows_are_replaced_by_id_and_bounded() {
        let mut exporter = OtelExporter::new(Some("http://localhost:4318".to_string()), false);
        let mut first = tool_row("tool-llm-1-a", Some("conv-llm-1"), None);
        exporter.hold_tool("llm-1".to_string(), &first);
        first.tool_name = Some("read".to_string());
        exporter.hold_tool("llm-1".to_string(), &first);
        exporter.hold_tool(
            "llm-1".to_string(),
            &tool_row("tool-llm-1-b", Some("conv-llm-1"), None),
        );

        let held = exporter.take_tools("llm-1");
        assert_eq!(held.len(), 2);
        assert_eq!(held[0].tool_name.as_deref(), Some("read"));
        assert!(exporter.take_tools("llm-1").is_empty());

        for i in 0..=MAX_PENDING_TOOL_CALLS {
            exporter.hold_tool(format!("llm-{i}"), &tool_row(&format!("t{i}"), None, None));
        }
        assert_eq!(exporter.pending_tools.len(), MAX_PENDING_TOOL_CALLS);
        assert!(exporter.take_tools("llm-0").is_empty());
        assert_eq!(
            exporter
                .take_tools(&format!("llm-{MAX_PENDING_TOOL_CALLS}"))
                .len(),
            1
        );
    }

    fn process(
        pid: u32,
        ppid: u32,
        comm: Option<&str>,
        end: Option<u64>,
        exit_code: Option<i32>,
    ) -> ProcessNodeRow {
        ProcessNodeRow {
            sandbox_id: None,
            id: format!("process-{pid}"),
            pid,
            ppid: Some(ppid),
            root_pid: None,
            start_timestamp_ms: end.is_none().then_some(1),
            end_timestamp_ms: end,
            comm: comm.map(str::to_string),
            command: None,
            argv: Vec::new(),
            cwd: None,
            exit_code,
            exit_signal: None,
            status: None,
            view_source: "view".to_string(),
            confidence: None,
        }
    }

    fn agent_call(id: &str, session: Option<&str>, pid: u32, comm: &str, start: u64) -> LlmCallRow {
        let mut call = completed_call(id, session, None, json!({ "model": "model" }));
        call.pid = Some(pid);
        call.comm = Some(comm.to_string());
        call.start_timestamp_ms = start;
        call.end_timestamp_ms = Some(start + 5);
        call.response = json!({ "usage": { "input_tokens": 7, "output_tokens": 3 } });
        call
    }

    /// Every span the exporter sent, in order.
    fn sent_spans(exporter: &OtelExporter) -> Vec<Value> {
        exporter
            .sent
            .borrow()
            .iter()
            .flat_map(|payload| {
                payload["resourceSpans"][0]["scopeSpans"][0]["spans"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .collect()
    }

    fn spans_named<'a>(spans: &'a [Value], prefix: &str) -> Vec<&'a Value> {
        spans
            .iter()
            .filter(|span| span["name"].as_str().unwrap().starts_with(prefix))
            .collect()
    }

    #[test]
    fn nested_agents_become_invoke_agent_parent_and_child() {
        let mut exporter = OtelExporter::new(Some("http://127.0.0.1:1".to_string()), false);
        // claude (100) -> sh (150) -> codex (200)
        exporter
            .process_node(&process(100, 1, Some("claude"), None, None))
            .unwrap();
        exporter
            .process_node(&process(150, 100, Some("sh"), None, None))
            .unwrap();
        exporter
            .process_node(&process(200, 150, Some("codex"), None, None))
            .unwrap();

        exporter
            .llm_call(&agent_call("p1", Some("parent"), 100, "HTTP Client", 10))
            .unwrap();
        exporter
            .llm_call(&agent_call("c1", Some("child"), 200, "codex", 20))
            .unwrap();
        // A second batch for each agent, after other spans went out.
        exporter
            .llm_call(&agent_call("c2", Some("child"), 200, "codex", 40))
            .unwrap();
        exporter
            .llm_call(&agent_call("p2", Some("parent"), 100, "claude", 60))
            .unwrap();
        // Nothing is exported for an agent before its process exits.
        assert!(spans_named(&sent_spans(&exporter), "invoke_agent").is_empty());

        exporter
            .process_node(&process(200, 150, None, Some(50), Some(1)))
            .unwrap();
        exporter
            .process_node(&process(100, 1, None, Some(90), Some(0)))
            .unwrap();

        let spans = sent_spans(&exporter);
        let agents = spans_named(&spans, "invoke_agent");
        assert_eq!(agents.len(), 2);
        let child = agents[0];
        let parent = agents[1];
        assert_eq!(child["name"], "invoke_agent codex");
        assert_eq!(parent["name"], "invoke_agent claude");
        assert_eq!(child["kind"], 1);

        // One trace; the child agent is a child of the parent agent.
        assert_eq!(child["traceId"], parent["traceId"]);
        assert_eq!(child["parentSpanId"], parent["spanId"]);
        assert!(parent.get("parentSpanId").is_none());

        // Each agent spans its own calls and ends at its process exit.
        assert_eq!(child["startTimeUnixNano"], "20000000");
        assert_eq!(child["endTimeUnixNano"], "50000000");
        assert_eq!(parent["startTimeUnixNano"], "10000000");
        assert_eq!(parent["endTimeUnixNano"], "90000000");

        // Exit status: non-zero is ERROR, zero is OK.
        assert_eq!(child["status"]["code"], 2);
        assert_eq!(
            attr(&child["attributes"], "process.exit.code").unwrap()["intValue"],
            "1"
        );
        assert_eq!(parent["status"]["code"], 1);

        assert_eq!(
            attr(&parent["attributes"], "gen_ai.operation.name").unwrap()["stringValue"],
            "invoke_agent"
        );
        assert_eq!(
            attr(&child["attributes"], "agentsight.session.id").unwrap()["stringValue"],
            "child"
        );
        // Usage stays on the chat spans; nothing is rolled up onto agents.
        for agent in &agents {
            let keys: Vec<&str> = agent["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["key"].as_str().unwrap())
                .collect();
            assert!(
                keys.iter().all(|key| !key.starts_with("gen_ai.usage.")),
                "{keys:?}"
            );
        }

        // Chat spans name their own agent as parent, across batches, in its trace.
        let chats = spans_named(&spans, "chat");
        assert_eq!(chats.len(), 4);
        for chat in &chats {
            assert_eq!(chat["traceId"], parent["traceId"]);
            assert!(attr(&chat["attributes"], "gen_ai.usage.input_tokens").is_some());
        }
        assert_eq!(chats[0]["parentSpanId"], parent["spanId"]);
        assert_eq!(chats[1]["parentSpanId"], child["spanId"]);
        assert_eq!(chats[2]["parentSpanId"], child["spanId"]);
        assert_eq!(chats[3]["parentSpanId"], parent["spanId"]);
    }

    #[test]
    fn calls_without_a_session_have_no_agent_span() {
        let mut exporter = OtelExporter::new(Some("http://127.0.0.1:1".to_string()), false);
        exporter
            .llm_call(&agent_call("x1", None, 100, "python", 10))
            .unwrap();
        exporter
            .process_node(&process(100, 1, None, Some(20), Some(0)))
            .unwrap();
        let spans = sent_spans(&exporter);
        assert!(spans_named(&spans, "invoke_agent").is_empty());
        assert!(spans_named(&spans, "chat")[0].get("parentSpanId").is_none());
    }

    #[test]
    fn a_session_after_its_agent_exited_is_a_new_invocation() {
        let mut exporter = OtelExporter::new(Some("http://127.0.0.1:1".to_string()), false);
        exporter
            .llm_call(&agent_call("a1", Some("s"), 100, "claude", 10))
            .unwrap();
        exporter
            .process_node(&process(100, 1, None, Some(20), Some(0)))
            .unwrap();
        exporter
            .llm_call(&agent_call("a2", Some("s"), 300, "claude", 30))
            .unwrap();
        exporter
            .process_node(&process(300, 1, None, Some(40), None))
            .unwrap();
        let spans = sent_spans(&exporter);
        let agents = spans_named(&spans, "invoke_agent");
        assert_eq!(agents.len(), 2);
        assert_ne!(agents[0]["spanId"], agents[1]["spanId"]);
        // Same session, same trace.
        assert_eq!(agents[0]["traceId"], agents[1]["traceId"]);
        // An exit without a code is not a failure.
        assert_eq!(agents[1]["status"]["code"], 1);
    }

    #[test]
    fn an_agent_killed_by_a_signal_is_an_error() {
        let mut exporter = OtelExporter::new(Some("http://127.0.0.1:1".to_string()), false);
        exporter
            .llm_call(&agent_call("a1", Some("s"), 100, "claude", 10))
            .unwrap();
        // A signal exit reports exit code 0 from the probe.
        let mut killed = process(100, 1, None, Some(20), Some(0));
        killed.exit_signal = Some(2);
        exporter.process_node(&killed).unwrap();
        let spans = sent_spans(&exporter);
        let agents = spans_named(&spans, "invoke_agent");
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0]["status"]["code"], 2);
        assert_eq!(agents[0]["status"]["message"], "killed by SIGINT");
        assert_eq!(
            attr(&agents[0]["attributes"], "error.type").unwrap()["stringValue"],
            "SIGINT"
        );
        assert_eq!(
            attr(&agents[0]["attributes"], "agentsight.process.exit.signal").unwrap()["intValue"],
            "2"
        );
        assert!(attr(&agents[0]["attributes"], "process.exit.code").is_none());
    }

    #[test]
    fn open_agents_are_bounded() {
        let mut exporter = OtelExporter::new(Some("http://127.0.0.1:1".to_string()), false);
        for i in 0..=MAX_OPEN_AGENTS {
            exporter
                .llm_call(&agent_call(
                    &format!("c{i}"),
                    Some(&format!("s{i}")),
                    10,
                    "agent",
                    1,
                ))
                .unwrap();
        }
        assert_eq!(exporter.agents.len(), MAX_OPEN_AGENTS);
        let spans = sent_spans(&exporter);
        let agents = spans_named(&spans, "invoke_agent");
        assert_eq!(agents.len(), 1);
        assert_eq!(
            attr(&agents[0]["attributes"], "agentsight.session.id").unwrap()["stringValue"],
            "s0"
        );
        // Evicted without an exit: status unset.
        assert_eq!(agents[0]["status"]["code"], 0);
    }

    /// A TodoWrite request with the given step statuses, as the view emits it
    /// for a call's response.
    fn todo_update(call_id: &str, tool_call_id: &str, at: u64, statuses: &[&str]) -> ToolCallRow {
        let mut row = tool_row(
            &format!("tool-{call_id}-{tool_call_id}"),
            Some(&format!("conv-{call_id}")),
            None,
        );
        row.tool_name = Some("TodoWrite".to_string());
        row.tool_call_id = Some(tool_call_id.to_string());
        row.timestamp_ms = at;
        row.start_timestamp_ms = Some(at);
        let todos: Vec<Value> = statuses
            .iter()
            .map(|status| json!({ "content": "step", "status": status, "activeForm": "step" }))
            .collect();
        row.input = Value::String(json!({ "todos": todos }).to_string());
        row
    }

    fn int_attr(span: &Value, key: &str) -> Option<String> {
        attr(&span["attributes"], key).map(|v| v["intValue"].as_str().unwrap().to_string())
    }

    #[test]
    fn a_plan_span_runs_from_first_update_to_completion() {
        let mut exporter = OtelExporter::new(Some("http://127.0.0.1:1".to_string()), false);
        exporter
            .tool_call(&todo_update("a1", "u1", 12, &["pending", "pending"]))
            .unwrap();
        exporter
            .llm_call(&agent_call("a1", Some("s"), 100, "claude", 10))
            .unwrap();
        exporter
            .tool_call(&todo_update("a2", "u2", 32, &["completed", "in_progress"]))
            .unwrap();
        exporter
            .llm_call(&agent_call("a2", Some("s"), 100, "claude", 30))
            .unwrap();
        // The same update executed, seen without a call link, counts once.
        let mut executed = todo_update("a2", "u2", 33, &["completed", "in_progress"]);
        executed.conversation_id = None;
        executed.session_id = Some("s".to_string());
        executed.end_timestamp_ms = Some(33);
        exporter.tool_call(&executed).unwrap();
        assert!(spans_named(&sent_spans(&exporter), "plan").is_empty());

        exporter
            .tool_call(&todo_update("a3", "u3", 52, &["completed", "completed"]))
            .unwrap();
        exporter
            .llm_call(&agent_call("a3", Some("s"), 100, "claude", 50))
            .unwrap();

        // The executed copy of the final update does not open another plan.
        let mut executed = todo_update("a3", "u3", 53, &["completed", "completed"]);
        executed.conversation_id = None;
        executed.session_id = Some("s".to_string());
        executed.end_timestamp_ms = Some(53);
        exporter.tool_call(&executed).unwrap();

        let spans = sent_spans(&exporter);
        let plans = spans_named(&spans, "plan");
        assert_eq!(plans.len(), 1);
        assert!(exporter.plans.is_empty());
        let plan = plans[0];
        assert_eq!(plan["name"], "plan");
        assert_eq!(plan["kind"], 1);
        assert_eq!(plan["startTimeUnixNano"], "12000000");
        assert_eq!(plan["endTimeUnixNano"], "52000000");
        assert_eq!(plan["status"]["code"], 1);
        assert_eq!(
            int_attr(plan, "agentsight.plan.steps").as_deref(),
            Some("2")
        );
        assert_eq!(
            int_attr(plan, "agentsight.plan.steps.completed").as_deref(),
            Some("2")
        );
        assert_eq!(
            int_attr(plan, "agentsight.plan.updates").as_deref(),
            Some("3")
        );
        assert_eq!(
            attr(&plan["attributes"], "agentsight.session.id").unwrap()["stringValue"],
            "s"
        );
        // In the session's trace, under its agent, which is still open.
        let chat = spans_named(&spans, "chat")[0];
        assert_eq!(plan["traceId"], chat["traceId"]);
        assert_eq!(plan["parentSpanId"], chat["parentSpanId"]);
        assert!(plan["parentSpanId"].is_string());

        // A later update starts the next plan, which ends with its agent.
        exporter
            .tool_call(&todo_update("a4", "u4", 72, &["in_progress", "pending"]))
            .unwrap();
        exporter
            .llm_call(&agent_call("a4", Some("s"), 100, "claude", 70))
            .unwrap();
        exporter
            .process_node(&process(100, 1, None, Some(90), Some(0)))
            .unwrap();
        let spans = sent_spans(&exporter);
        let plans = spans_named(&spans, "plan");
        assert_eq!(plans.len(), 2);
        let open = plans[1];
        assert_ne!(open["spanId"], plans[0]["spanId"]);
        assert_eq!(open["startTimeUnixNano"], "72000000");
        assert_eq!(open["endTimeUnixNano"], "72000000");
        assert_eq!(open["status"]["code"], 0);
        assert_eq!(
            int_attr(open, "agentsight.plan.steps.in_progress").as_deref(),
            Some("1")
        );
        assert!(exporter.plans.is_empty());
    }

    #[test]
    fn a_cleared_plan_ends_and_other_tools_open_none() {
        let mut exporter = OtelExporter::new(Some("http://127.0.0.1:1".to_string()), false);
        // Rows without a session or call link share the recording trace.
        let mut first = todo_update("x", "u1", 5, &["pending"]);
        first.conversation_id = None;
        first.end_timestamp_ms = Some(5);
        exporter.tool_call(&first).unwrap();
        let mut bash = tool_row("b", None, Some(6));
        bash.tool_call_id = Some("b1".to_string());
        exporter.tool_call(&bash).unwrap();
        assert_eq!(exporter.plans.len(), 1);

        let mut cleared = todo_update("x", "u2", 9, &[]);
        cleared.conversation_id = None;
        cleared.end_timestamp_ms = Some(9);
        exporter.tool_call(&cleared).unwrap();
        let spans = sent_spans(&exporter);
        let plans = spans_named(&spans, "plan");
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0]["status"]["code"], 0);
        assert_eq!(plans[0]["endTimeUnixNano"], "9000000");
        assert!(plans[0].get("parentSpanId").is_none());
        assert!(attr(&plans[0]["attributes"], "agentsight.session.id").is_none());

        // An empty plan alone opens nothing.
        let mut empty = todo_update("x", "u3", 12, &[]);
        empty.conversation_id = None;
        empty.end_timestamp_ms = Some(12);
        exporter.tool_call(&empty).unwrap();
        assert!(exporter.plans.is_empty());
        assert_eq!(spans_named(&sent_spans(&exporter), "plan").len(), 1);
    }

    #[test]
    fn open_plans_are_bounded() {
        let mut exporter = OtelExporter::new(Some("http://127.0.0.1:1".to_string()), false);
        for i in 0..=MAX_OPEN_PLANS {
            let mut row = todo_update("x", "u", 1, &["pending"]);
            row.conversation_id = None;
            row.session_id = Some(format!("s{i}"));
            exporter.tool_call(&row).unwrap();
        }
        assert_eq!(exporter.plans.len(), MAX_OPEN_PLANS);
        assert_eq!(exporter.plan_order.len(), MAX_OPEN_PLANS);
        let spans = sent_spans(&exporter);
        let plans = spans_named(&spans, "plan");
        assert_eq!(plans.len(), 1);
        assert_eq!(
            attr(&plans[0]["attributes"], "agentsight.session.id").unwrap()["stringValue"],
            "s0"
        );
    }

    #[test]
    fn otel_chat_span_marks_http_200_provider_error_and_partial_as_error() {
        for (status, reason, expected) in [
            ("error", "error", "error"),
            ("partial", "truncated", "truncated"),
            ("partial", "done", "incomplete response"),
        ] {
            let mut call = agent_call(&format!("llm-{status}-{reason}"), None, 42, "claude", 1000);
            call.status = status.to_string();
            call.status_code = Some(200);
            call.completion_reason = Some(reason.to_string());
            let input = SpanInput::from_call(&call, false, RedactionMode::Preview);
            let payload = build_otlp_payload(
                "agentsight",
                "0123456789abcdef0123456789abcdef",
                "0123456789abcdef",
                &input,
                1_500_000_000,
                call.status_code,
                Some(&call.response),
                false,
                RedactionMode::Preview,
            );
            let span = &payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
            assert_eq!(span["status"]["code"], 2, "status={status} reason={reason}");
            assert_eq!(span["status"]["message"], expected);
        }
    }
}
