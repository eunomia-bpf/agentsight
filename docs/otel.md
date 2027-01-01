# OpenTelemetry GenAI Export

AgentSight can export the LLM calls it captures as **OpenTelemetry GenAI
semantic-convention** (`gen_ai.*`) spans, sent to any OpenTelemetry Collector
over **OTLP/HTTP**. Because AgentSight reconstructs the traffic from the kernel
(eBPF) side, you get standards-compliant GenAI telemetry for **any agent** —
including closed-source CLIs — with **zero in-process instrumentation**.

Spec: <https://opentelemetry.io/docs/specs/semconv/gen-ai/>

## Quick start

Point AgentSight at a running collector with `--otel`:

```bash
sudo ./agentsight debug trace --otel --otel-endpoint http://localhost:4318
```

Each LLM request/response pair becomes a `chat {model}` CLIENT span. By default
only metadata is exported; pass `--otel-capture-content` to also include the
prompt/completion text (off by default for privacy).

Calls in the same conversation share a trace ID. When no conversation ID is
available, AgentSight groups by session ID, then falls back to one trace for the
current recording. Each call still has a unique span ID; root and child spans
are not inferred yet.

### Flags

| Flag | Default | Description |
|------|---------|-------------|
| `--otel` | off | Enable GenAI span export. |
| `--otel-endpoint <URL>` | `$OTEL_EXPORTER_OTLP_ENDPOINT` or `http://localhost:4318` | OTLP/HTTP base endpoint. `/v1/traces` is appended. |
| `--otel-capture-content` | off | Include `gen_ai.input.messages` / `gen_ai.output.messages`. |
| `--content-redaction <MODE>` | `preview` | Redact high-confidence secrets/PII (`preview`, `full`, or `off`) before persistence, UI, and OTLP export. |

Standard OTel env vars are honored: `OTEL_EXPORTER_OTLP_ENDPOINT`,
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` (used as-is if set), and `OTEL_SERVICE_NAME`
(default `agentsight`).

Content capture and redaction are independent controls:

- `--otel-capture-content` defaults to off so no prompt or completion text is
  exported unless explicitly requested.
- When content is captured (for SQLite, `debug` output, or `--otel-capture-content`),
  `--content-redaction` defaults to `preview`, masking private keys, AWS/provider
  API keys, JWTs, credential URIs, Bearer/key-value secrets, Luhn/IIN-validated
  payment cards, validated national IDs, and phone numbers while keeping short
  prefixes/suffixes for troubleshooting. Use `full` for `[REDACTED:<rule>]`
  placeholders or `off` to keep raw content.

## Run a collector

A minimal collector that prints received spans:

```yaml
# otel-collector-config.yaml
receivers:
  otlp:
    protocols:
      http:
        endpoint: 0.0.0.0:4318
exporters:
  debug:
    verbosity: detailed
service:
  pipelines:
    traces:
      receivers: [otlp]
      exporters: [debug]
```

```bash
docker run -d --name otelcol -p 4318:4318 \
  -v $(pwd)/otel-collector-config.yaml:/etc/otelcol/config.yaml \
  otel/opentelemetry-collector:latest
```

## Integrating with other tools

Because the export is plain OTLP, anything in the OpenTelemetry ecosystem can be
the backend — just change the collector's exporters:

- **Jaeger** — Jaeger accepts OTLP natively (ports 4317/4318); point AgentSight
  at Jaeger, or fan out from the collector with an `otlp` exporter.
- **Grafana Tempo** — add an `otlp` exporter targeting Tempo.
- **Vendors** (Datadog, Honeycomb, New Relic, …) — all consume the OTel GenAI
  conventions; add the vendor exporter to the collector pipeline.

Example collector pipeline forwarding to a vendor:

```yaml
exporters:
  otlphttp/vendor:
    endpoint: https://otlp.example-vendor.com
    headers: { "api-key": "${VENDOR_API_KEY}" }
service:
  pipelines:
    traces:
      receivers: [otlp]
      exporters: [otlphttp/vendor]
```

## Emitted attributes

Per the GenAI agent/model span conventions:

| Attribute | Source |
|-----------|--------|
| `gen_ai.operation.name` | `chat` |
| `gen_ai.provider.name` | derived from the API host (`openai`, `anthropic`, `gcp.gen_ai`, `azure.ai.openai`, …) |
| `gen_ai.conversation.id` | real conversation/thread id from the provider request or response body when available; never synthesized |
| `gen_ai.request.model` | request body `model` |
| `gen_ai.request.max_tokens` / `temperature` / `top_p` | request body |
| `gen_ai.response.model` / `gen_ai.response.id` | response body |
| `gen_ai.usage.input_tokens` / `output_tokens` | response `usage` (OpenAI & Anthropic shapes) |
| `gen_ai.response.finish_reasons` | `choices[].finish_reason` or `stop_reason` |
| `http.response.status_code` | response status (≥400 marks the span ERROR) |
| `server.address` | API host |
| `gen_ai.input.messages` / `gen_ai.output.messages` | **opt-in** via `--otel-capture-content` |

The span's start/end times come from the captured request and response
timestamps, so latency is measured at the wire.

### Tool calls

Tool rows from the same recording are exported too:

- A tool request the model made in a response (no end time) becomes a
  `gen_ai.tool.call` event on that call's `chat` span.
- An executed tool (with an end time, such as Claude Code's tool telemetry)
  becomes an `execute_tool {gen_ai.tool.name}` INTERNAL span. When the row
  belongs to a call, it is a child of that call's `chat` span in the same trace;
  otherwise it goes to the session trace, or the recording trace without one.

| Attribute | Source |
|-----------|--------|
| `gen_ai.operation.name` | `execute_tool` (spans only) |
| `gen_ai.tool.name` / `gen_ai.tool.call.id` | tool row |
| `process.pid` | process the tool row was observed in |
| `gen_ai.tool.call.arguments` / `gen_ai.tool.call.result` | **opt-in** via `--otel-capture-content`, redacted like the messages |

The view's synthetic per-call conversation id is used only to find the call and
is never exported as `gen_ai.conversation.id`.

A plan update (Codex `update_plan`, Claude Code `TodoWrite`) is a tool call like
any other. Its span or event also carries the plan's step counts, so a trace
shows how the plan progressed without `--otel-capture-content`. The step text
is exported only as part of the opt-in tool arguments.

| Attribute | Source |
|-----------|--------|
| `agentsight.plan.steps` | number of steps in the updated plan |
| `agentsight.plan.steps.completed` / `.in_progress` / `.pending` | steps with that status; a step without a status counts as pending |

### Agent invocations

A call whose request carries an agent session id (for example Claude Code's
`metadata.user_id` session) is grouped under an `invoke_agent {name}` INTERNAL
span, one per session and agent process:

- The `chat` spans of that session name the agent span as their parent, in the
  session's trace. Calls without a session id keep exporting as before, with no
  agent span.
- When the recording includes process events (`record`, or `debug trace
  --process`), an agent process started below another agent's process (for
  example Claude Code running `codex exec` through a shell) is a child of that
  agent's span, in the parent agent's trace.
- The span is exported when the agent process exits. It starts at the agent's
  first call and ends at the exit. A non-zero exit code marks it ERROR; zero
  marks it OK. A process ended by a signal is ERROR too, with the signal in
  `error.type` (`SIGINT`, `SIGTERM`, `SIGKILL`, ...), whatever its exit code.
  Agents still running when the recording stops are exported best effort on
  shutdown, ending at their last call, with an unset status.
- The span carries no `gen_ai.usage.*`. Token usage stays on each `chat` span,
  so a rollup that sums `chat` spans counts every call once, nested agents
  included.

| Attribute | Source |
|-----------|--------|
| `gen_ai.operation.name` | `invoke_agent` |
| `gen_ai.agent.name` | process name of the agent's first call |
| `agentsight.session.id` | agent session id from the request |
| `gen_ai.provider.name` | provider of the agent's first call |
| `process.pid` | agent process |
| `process.exit.code` | exit code, when the exit was observed and no signal ended it |
| `agentsight.process.exit.signal` | number of the signal that ended the process (Linux) |
| `error.type` | signal name, when a signal ended the process |

Sub-agents that run inside the same process and share the parent's session id
(such as Claude Code's Task sub-agents) are part of that one invocation: the
captured traffic carries nothing that separates them. A cancelled agent shows
as a span that a signal ended: `SIGINT` for Ctrl-C, `SIGTERM` or `SIGHUP` for a
supervisor or a closed terminal. An agent that catches the signal and exits
with its own status (many CLIs exit 130 after Ctrl-C) is reported by that exit
code instead, since the process probe sees only how the process ended.

### Plans

The plan updates of one agent session are also followed as one `plan` INTERNAL
span, in the trace of the update that opened it, and under the session's
`invoke_agent` span when that span is open in the same trace:

- The span starts at the first update that has at least one step.
- It ends at the update that marks every step completed, with status OK. A later
  update starts the next plan.
- An update with an empty plan (a cleared todo list) ends it with an unset
  status, and so do the exit of the session's agent process and the end of the
  recording while steps remain. The span then ends at the last update.
- An update that replaces the plan's steps before they are all completed is the
  same plan: the updates carry nothing that tells a revised plan from a new one.
- The same tool call seen as a request and as an execution counts once.
- Updates without a session id are grouped by trace. Such a plan has no agent
  exit to end it, so it ends only when completed or cleared, or when the
  recording stops.

| Attribute | Source |
|-----------|--------|
| `agentsight.plan.steps` and `.completed` / `.in_progress` / `.pending` | step counts of the last update |
| `agentsight.plan.updates` | plan updates the span covers |
| `agentsight.session.id` | agent session id, when known |

The step text is never put on the `plan` span; it is exported only with the
opt-in tool arguments.

## How it works

```
agent → SSL_write/SSL_read (captured by eBPF sslsniff)
      → HTTPParser reconstructs request + response
      → OtelExporter pairs them by (pid, tid), maps to gen_ai.* attributes
      → POST OTLP/HTTP JSON to the collector's /v1/traces
```

Provider detection is host-based and falls back to the host name for
OpenAI-compatible endpoints (self-hosted vLLM, llama.cpp, …), so those still
produce useful spans. Streamed (SSE) responses whose body can't be reparsed as
JSON still emit a span with the request attributes and HTTP status.

## Notes & limitations

- OTLP/**HTTP** only (the standard collector receiver). For a remote collector
  behind TLS, run a local collector and let it forward upstream.
- Workflow spans (`invoke_workflow`) are not emitted: the capture has no
  workflow lifecycle to map them from yet. `plan` is an AgentSight span name;
  the GenAI conventions define no plan operation.
  AgentSight-specific provenance stays in AgentSight rows.
- The GenAI conventions are still experimental; attribute names track the
  current spec.
