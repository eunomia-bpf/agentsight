# HTTP exchange correlation

This is the second stage of the TLS identity work in #208 and #210. It consumes
the additive capture metadata from #210; it does not change the BPF probes,
ring-buffer allocation, provider adapters, or agent-native session parsing.

## Identity and processing order

For captures with a nonzero `transport_handle`, a nonzero `process_start_ns`,
and a known `tls_library`, the parser resolves
`(pid, process_start_ns, tls_library, transport_handle)` to an opaque,
capture-local `connection_id`. TID remains execution provenance, not a
connection key. A supported `CLOSE`, ten-minute idle expiration, or state
eviction retires the identity. A later observation receives a new ID. Raw TLS
addresses are not embedded in these IDs or added to the SQLite/OTel call model.

The HTTP analyzer chain is:

```text
TLS events -> legacy SSE pass-through for known transport identities
           -> HTTPParser -> HTTPDecompressor -> SSEProcessor -> materialized view
```

Standalone raw SSE processing remains available. Events with incomplete or
unknown transport identity (rustls-based captures such as Codex and Grok, and
traces recorded before #210) use the same HTTP/1 reassembly, keyed per
`(pid, tid)` as before; their evidence is labeled `inferred` and must not be
interpreted as exact connection evidence. Because there is no close event for
them, a response without Content-Length or chunked framing is emitted with the
bytes buffered so far.

* HTTP/1.1 buffers are separate for each connection and direction. A message
  is a request or a response according to its start line, not the TLS
  direction, so a captured server (requests read, responses written) pairs the
  same way. Complete requests receive successive exchange IDs; final responses
  use the pending request FIFO. Invalid or conflicting Content-Length values and
  malformed chunking are protocol errors (see below). Informational responses do not consume that FIFO. HEAD, 204,
  and 304 responses do not require a body. Content-Length, chunked encoding
  (including trailers), and close-delimited responses are supported.
* HTTP/2 frame remainders, directional HPACK decoders, pending CONTINUATION
  blocks, and streams belong to one connection. The exchange key includes the
  stream ID. Actual TIDs are retained, not replaced with synthetic stream TIDs.
  Responses finish at END_STREAM; RST_STREAM and GOAWAY produce terminal
  correlation records for affected streams.
* The stage-2 baseline converts complete HTTP bodies into SSE aggregates while
  preserving exchange evidence. [Stage 3](sse-aggregation.md) additionally binds
  known SSE responses (uncompressed, or with one gzip/deflate/br/zstd coding
  decoded incrementally by `HTTPDecompressor`) at header completion and emits
  incremental body chunks for bounded aggregation by exchange. Ordinary HTTP,
  other compressed bodies, and legacy routing retain their complete-body paths.

## Derived event fields

| Field | Meaning |
| --- | --- |
| `connection_id` | Opaque identity within this parser/capture instance |
| `connection_generation` | Diagnostic generation for recently retired handles; bounded history, not a globally persistent counter |
| `stream_id` | HTTP/2 stream ID; null for HTTP/1.1 |
| `http_exchange_id` | Shared request/response key, distinct from provider IDs |
| `correlation_method` | `h1_connection_fifo`, `h2_stream`, or explicitly labeled legacy evidence |
| `correlation_status` | `exact` for protocol matching with known identity, `inferred` for legacy evidence, `unlinked` for unmatched/terminated calls |
| `correlation_version` | 2 for known transport identity, 1 for legacy behavior |
| `confidence` | Ranking of the matching evidence, not a calibrated probability or a promise of loss-free capture |
| `completion_reason` | Normal completion, TLS close, capture end, timeout, eviction, capture loss, reset, GOAWAY, truncation, or protocol error |
| `end_stream` | Whether this HTTP message is complete; false for informational responses |

Capture provenance retains #210's summary contract. Each contributing TLS call
is counted once per derived HTTP message, including fragments containing only
a partial header/frame. A single TLS call can contribute to multiple messages;
therefore their capture length totals are not additive traffic accounting.
Binary bodies are preserved in `body_hex` before decompression.
For incremental SSE chunks, `capture_metadata_scope="http_message"` denotes a
cumulative response snapshot: replace the preceding snapshot rather than
adding each chunk's capture totals. See the [SSE contract](sse-aggregation.md).

`source="http_correlation"` denotes terminal/partial evidence, not an HTTP
response. `completion_reason="partial"` may additionally carry
`termination_reason`, `buffered_bytes`, and optional raw bytes. Pending call
rows retain `status="pending"` for compatibility but gain
`correlation_status="unlinked"` and the terminal reason.

## Loss and incomplete captures

A record that arrives with `truncated: true` lost its tail inside the capture.
For HTTP/1.1 the message it belongs to is **not dropped**: it is emitted for the
prefix that was seen (start line, parsed headers, body prefix) with
`body_truncated: true`, `body_truncation_reason` (`capture_truncated`, or
`body_limit` when a message passes the 1 MiB cap) and `body_captured_bytes`;
`content_length` is still the size the peer declared and `completion_reason` is
`truncated`. Requests still enter the exchange FIFO, so their responses pair
normally. When the message has a declared Content-Length and the record reports
how many bytes it lost (`bytes_lost`), the parser discards exactly the rest of
that body and the connection stays usable for later requests. A chunked message
that passes the 1 MiB cap is followed the same way: the rest of its body is
discarded chunk by chunk up to the zero chunk and its trailers. That also holds
when the record reports how many bytes it lost and they all fall inside one
chunk's data, because no chunk-size line can be among them.
Otherwise (a chunked loss that may cover a chunk-size line, an unreported or
too-large loss, a loss that left no visible message start) the framing cannot
be realigned: the connection's pending exchanges are terminated as `truncated`
and matching stops until the connection is retired. A close-delimited response
also stops matching once it is cut or passes the cap; nothing is lost by that,
because its body runs to the close and no later exchange can follow it on the
same connection.

On an HTTP/2 connection already being parsed, a truncated record that reports
`bytes_lost` keeps the connection matching when all lost bytes fall inside the
payload of the DATA frame the kept bytes end in: no frame header and no HPACK
block can be among them. The rest of that frame is discarded, and the stream
ends with a `capture_loss` terminal record instead of a response. Its later
frames are consumed without being emitted; HEADERS on it are still decoded so
the connection's HPACK state stays in step. Other streams on the connection
keep pairing. Any other truncated HTTP/2 record (an unreported loss, or one
that may cover a frame header) stops matching the connection, and so does any
truncated record for WebSocket compression state.

The ring-buffer failure counter is tracer-wide. A changed counter, including
the final `CAPTURE_LOSS` record, invalidates all currently active connections'
pending parser state. A truncated TLS payload invalidates its connection unless
the HTTP/1 or HTTP/2 recovery described above can realign it. Incremental
SSE conservatively terminates as partial on truncation; it does not introduce
additional framing recovery.
Those connection lifetimes stop protocol matching until retirement; raw input
is retained. This intentionally sacrifices coverage instead of guessing an
HTTP/1 FIFO position or continuing with an unreliable HPACK dictionary.

An explicit exchange ID that has no pending request never falls back to a
different PID/TID request. Only legacy events without explicit HTTP identity
use the existing request-ID/unique-thread-candidate fallback.

End of input terminates remaining known exchanges with `capture_end`. It is
not treated as a TLS close, so an unfinished close-delimited body is not
silently declared complete. This finalization requires the event stream to be
drained; abrupt cancellation cannot guarantee it.

## Persistence and compatibility

SQLite `llm_calls` and exported call rows add nullable protocol, connection,
stream, exchange, provider request/response ID, and correlation evidence
columns. Writable databases use additive column migration. Read-only legacy
databases synthesize nulls for absent columns. OTel includes the corresponding
evidence attributes when present. Existing request/response payloads remain
unchanged; no historical rows are retrospectively re-correlated.

## Rollback switch

Connection-aware correlation is on by default. Setting
`AGENTSIGHT_CORRELATION_V2=0` (also `false`, `off` or `no`) in the
environment of the process that runs the analyzers turns it off for that
process: every TLS event is treated as if it carried no transport identity,
so it takes the legacy per-`(pid, tid)` path described above, including the
raw SSE parsing used for rustls captures. Its evidence is labeled
`legacy_pid_tid_single`, `inferred` and `correlation_version` 1, so rows
written with the switch set are distinguishable from exact ones. The variable
is read once per process; a warning is logged when it disables the path. It is
meant for comparing results or working around a regression, not as a
long-term mode: incremental SSE binding, HTTP/2 stream separation and
connection close handling all depend on the transport identity it ignores.
With `sudo`, pass it through, for example
`sudo AGENTSIGHT_CORRELATION_V2=0 ./agentsight record -- <command>`.

## Limits

This is passive reconstruction, not a full HTTP endpoint. Capture starting
mid-connection, a missed lifecycle event followed by address reuse, unreported
loss, or plaintext delivered out of protocol order cannot be proven correct
from TLS handles alone. A new opaque ID is not proof of a new TCP connection.

State is bounded: 1,024 active connections, 1,024 HTTP/2 streams/pending header
blocks per connection, 64 KiB header blocks, 1 MiB HTTP/2 bodies, and a 1 MiB
HTTP/1 message prefix per direction (beyond it the message is emitted with
`body_truncated`; a Content-Length or chunked message over the cap is skipped
to its end, and a close-delimited one runs to the connection's close). Buffered fragment provenance is capped at 4,096 entries per
direction, and HTTP/1 pending request queues at 1,024. Materialization retains
at most 16,384 pending exchanges with a
five-minute expiry. Exceeding limits produces terminal evidence rather than a
successful association. Stage 3 drains SSE incrementally, allowing
the overall response, and a single HTTP/1 transfer chunk within it, to exceed
the HTTP whole-message bound. SSE has
its own [retention limits and partial-result contract](sse-aggregation.md);
large/long-running or interrupted calls can still be partial or unlinked.
