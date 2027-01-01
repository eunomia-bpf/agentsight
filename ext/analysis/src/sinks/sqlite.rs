// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use crate::json::{parse_optional_value as parse_optional_json, parse_value as parse_json_value};
use crate::model::{
    AuditEventRow, LlmCallRow, NetworkTargetRow, ProcessNodeRow, ResourceSampleRow, SandboxRow,
    TokenUsageRow, ToolCallRow, ViewResult, ViewSink,
};
use rusqlite::{Connection, OpenFlags, params};
use std::path::Path;

pub struct SqliteStore {
    conn: Connection,
}

impl SqliteStore {
    pub fn open(path: impl AsRef<Path>) -> ViewResult<Self> {
        let conn = Connection::open(path)?;
        let mut store = Self { conn };
        store.init()?;
        Ok(store)
    }

    pub fn open_readonly(path: impl AsRef<Path>) -> ViewResult<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Self { conn })
    }

    fn has_column(&self, table: &str, column: &str) -> bool {
        self.conn
            .prepare(&format!("SELECT {column} FROM {table} LIMIT 0"))
            .is_ok()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    fn init(&mut self) -> ViewResult<()> {
        self.conn.pragma_update(None, "journal_mode", "WAL").ok();
        self.conn
            .busy_timeout(std::time::Duration::from_millis(500))
            .ok();
        self.conn.pragma_update(None, "foreign_keys", "ON")?;
        self.conn.execute_batch(SCHEMA)?;
        self.ensure_llm_call_columns()?;
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_llm_calls_exchange ON llm_calls(http_exchange_id);
             CREATE INDEX IF NOT EXISTS idx_llm_calls_connection_stream
             ON llm_calls(connection_id, stream_id);",
        )?;
        self.ensure_audit_event_columns()?;
        for table in ["process_nodes", "network_targets", "audit_events"] {
            if !self.has_column(table, "sandbox_id") {
                self.conn.execute(
                    &format!("ALTER TABLE {table} ADD COLUMN sandbox_id TEXT"),
                    [],
                )?;
            }
        }
        if !self.has_column("process_nodes", "exit_signal") {
            self.conn
                .execute("ALTER TABLE process_nodes ADD COLUMN exit_signal INTEGER", [])?;
        }
        Ok(())
    }

    fn ensure_llm_call_columns(&self) -> ViewResult<()> {
        for (column, ty) in [
            ("session_id", "TEXT"),
            ("conversation_id", "TEXT"),
            ("call_kind", "TEXT"),
            ("status", "TEXT NOT NULL DEFAULT 'observed'"),
            ("error_type", "TEXT"),
            ("finish_reason", "TEXT"),
            ("view_source", "TEXT NOT NULL DEFAULT 'unknown'"),
            ("confidence", "REAL"),
            ("protocol", "TEXT"),
            ("connection_id", "TEXT"),
            ("stream_id", "INTEGER"),
            ("http_exchange_id", "TEXT"),
            ("request_id", "TEXT"),
            ("response_id", "TEXT"),
            ("correlation_method", "TEXT"),
            ("correlation_status", "TEXT"),
            ("correlation_version", "INTEGER"),
            ("completion_reason", "TEXT"),
        ] {
            if !self.has_column("llm_calls", column) {
                self.conn.execute(
                    &format!("ALTER TABLE llm_calls ADD COLUMN {column} {ty}"),
                    [],
                )?;
            }
        }
        Ok(())
    }

    fn ensure_audit_event_columns(&self) -> ViewResult<()> {
        for (column, ty) in [
            ("view_source", "TEXT NOT NULL DEFAULT 'unknown'"),
            ("confidence", "REAL"),
        ] {
            if !self.has_column("audit_events", column) {
                self.conn.execute(
                    &format!("ALTER TABLE audit_events ADD COLUMN {column} {ty}"),
                    [],
                )?;
            }
        }
        Ok(())
    }

    fn optional_sandbox_column(&self, table: &str) -> &str {
        if self.has_column(table, "sandbox_id") {
            "sandbox_id"
        } else {
            "NULL AS sandbox_id"
        }
    }

    pub fn sandbox_rows(&self) -> ViewResult<Vec<SandboxRow>> {
        // Old recordings predate this additive table.
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT row_json FROM sandboxes ORDER BY id")
        else {
            return Ok(Vec::new());
        };
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    fn upsert_network_target(&self, target: &NetworkTargetRow) -> ViewResult<()> {
        let id = network_target_id(target);
        self.conn.execute(
            "INSERT INTO network_targets (
                id, pid, comm, host, path, count, error_count, first_timestamp_ms, last_timestamp_ms, sandbox_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                count = count + excluded.count,
                error_count = error_count + excluded.error_count,
                first_timestamp_ms = MIN(first_timestamp_ms, excluded.first_timestamp_ms),
                last_timestamp_ms = MAX(last_timestamp_ms, excluded.last_timestamp_ms)",
            params![
                id,
                target.pid.map(|v| v as i64),
                target.comm.as_deref(),
                target.host.as_str(),
                target.path.as_deref(),
                target.count,
                target.error_count,
                target.first_timestamp_ms.map(|v| v as i64),
                target.last_timestamp_ms.map(|v| v as i64),
                target.sandbox_id,
            ],
        )?;
        Ok(())
    }

    fn insert_resource_sample(&self, sample: &ResourceSampleRow) -> ViewResult<()> {
        self.conn.execute(
            "INSERT INTO resource_samples (timestamp_ms, pid, comm, cpu_percent, rss_mb)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                sample.timestamp_ms as i64,
                sample.pid.map(|v| v as i64),
                sample.comm.as_deref(),
                sample.cpu_percent,
                sample.rss_mb,
            ],
        )?;
        Ok(())
    }

    fn insert_llm_call(&self, call: &LlmCallRow) -> ViewResult<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO llm_calls (
                id, session_id, conversation_id, start_timestamp_ms, end_timestamp_ms,
                pid, comm, provider, model, call_kind, status, error_type, finish_reason,
                host, path, status_code, request_body_json, response_body_json,
                view_source, confidence, protocol, connection_id, stream_id,
                http_exchange_id, request_id, response_id, correlation_method,
                correlation_status, correlation_version, completion_reason
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30)",
            params![
                call.id,
                call.session_id.as_deref(),
                call.conversation_id.as_deref(),
                call.start_timestamp_ms as i64,
                call.end_timestamp_ms.map(|v| v as i64),
                call.pid.map(|v| v as i64),
                call.comm.as_deref(),
                call.provider.as_deref(),
                call.model.as_deref(),
                call.call_kind.as_deref(),
                call.status.as_str(),
                call.error_type.as_deref(),
                call.finish_reason.as_deref(),
                call.host.as_deref(),
                call.path.as_deref(),
                call.status_code.map(|v| v as i64),
                call.request.to_string(),
                call.response.to_string(),
                call.view_source,
                call.confidence,
                call.protocol.as_deref(),
                call.connection_id.as_deref(),
                call.stream_id.map(i64::from),
                call.http_exchange_id.as_deref(),
                call.request_id.as_deref(),
                call.response_id.as_deref(),
                call.correlation_method.as_deref(),
                call.correlation_status.as_deref(),
                call.correlation_version.map(i64::from),
                call.completion_reason.as_deref(),
            ],
        )?;
        Ok(())
    }

    fn insert_token_usage(&self, token: &TokenUsageRow) -> ViewResult<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO token_usage (
                id, llm_call_id, timestamp_ms, pid, comm, provider, model,
                input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                total_tokens, source, view_source, confidence
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                token.id,
                token.llm_call_id,
                token.timestamp_ms as i64,
                token.pid.map(|v| v as i64),
                token.comm.as_deref(),
                token.provider.as_deref(),
                token.model.as_deref(),
                token.input_tokens,
                token.output_tokens,
                token.cache_creation_tokens,
                token.cache_read_tokens,
                token.total_tokens,
                token.source,
                token.view_source,
                token.confidence.unwrap_or(1.0),
            ],
        )?;
        Ok(())
    }

    fn insert_audit_event(&self, audit: &AuditEventRow) -> ViewResult<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO audit_events (
                id, timestamp_ms, audit_type, pid, comm, subject,
                action, target, status, summary, details_json, view_source, confidence, sandbox_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                audit.id,
                audit.timestamp_ms as i64,
                audit.audit_type,
                audit.pid.map(|v| v as i64),
                audit.comm.as_deref(),
                audit.subject.as_deref(),
                audit.action.as_deref(),
                audit.target.as_deref(),
                audit.status.as_deref(),
                audit.summary.as_deref(),
                audit.details.to_string(),
                audit.view_source,
                audit.confidence,
                audit.sandbox_id,
            ],
        )?;
        Ok(())
    }

    fn upsert_process_node(&self, process: &ProcessNodeRow) -> ViewResult<()> {
        self.conn.execute(
            "INSERT INTO process_nodes (
                id, pid, ppid, root_pid, start_timestamp_ms, end_timestamp_ms,
                comm, command, argv_json, cwd, exit_code, exit_signal, status, view_source, confidence, sandbox_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(id) DO UPDATE SET
                sandbox_id = COALESCE(excluded.sandbox_id, sandbox_id),
                ppid = COALESCE(excluded.ppid, ppid),
                root_pid = COALESCE(excluded.root_pid, root_pid),
                start_timestamp_ms = CASE
                    WHEN start_timestamp_ms IS NULL THEN excluded.start_timestamp_ms
                    WHEN excluded.start_timestamp_ms IS NULL THEN start_timestamp_ms
                    ELSE MIN(start_timestamp_ms, excluded.start_timestamp_ms)
                END,
                end_timestamp_ms = CASE
                    WHEN end_timestamp_ms IS NULL THEN excluded.end_timestamp_ms
                    WHEN excluded.end_timestamp_ms IS NULL THEN end_timestamp_ms
                    ELSE MAX(end_timestamp_ms, excluded.end_timestamp_ms)
                END,
                comm = COALESCE(excluded.comm, comm),
                command = COALESCE(excluded.command, command),
                argv_json = CASE
                    WHEN argv_json = '[]' AND excluded.argv_json != '[]' THEN excluded.argv_json
                    ELSE argv_json
                END,
                cwd = COALESCE(excluded.cwd, cwd),
                exit_code = COALESCE(excluded.exit_code, exit_code),
                exit_signal = COALESCE(excluded.exit_signal, exit_signal),
                status = COALESCE(excluded.status, status),
                confidence = MAX(COALESCE(confidence, 0), COALESCE(excluded.confidence, 0))",
            params![
                process.id,
                process.pid as i64,
                process.ppid.map(|v| v as i64),
                process.root_pid.map(|v| v as i64),
                process.start_timestamp_ms.map(|v| v as i64),
                process.end_timestamp_ms.map(|v| v as i64),
                process.comm.as_deref(),
                process.command.as_deref(),
                serde_json::to_string(&process.argv)?,
                process.cwd.as_deref(),
                process.exit_code.map(|v| v as i64),
                process.exit_signal.map(|v| v as i64),
                process.status.as_deref(),
                process.view_source,
                process.confidence.unwrap_or(1.0),
                process.sandbox_id,
            ],
        )?;
        Ok(())
    }

    fn insert_tool_call(&self, tool: &ToolCallRow) -> ViewResult<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO tool_calls (
                id, session_id, conversation_id, timestamp_ms, tool_name, tool_call_id,
                start_timestamp_ms, end_timestamp_ms, duration_ms, status, input_json,
                output_json, related_pid, related_event_id, view_source, confidence
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                tool.id,
                tool.session_id.as_deref(),
                tool.conversation_id.as_deref(),
                tool.timestamp_ms as i64,
                tool.tool_name.as_deref(),
                tool.tool_call_id.as_deref(),
                tool.start_timestamp_ms.map(|v| v as i64),
                tool.end_timestamp_ms.map(|v| v as i64),
                tool.duration_ms.map(|v| v as i64),
                tool.status.as_deref(),
                tool.input.to_string(),
                tool.output.to_string(),
                tool.related_pid.map(|v| v as i64),
                tool.related_event_id.as_deref(),
                tool.view_source,
                tool.confidence.unwrap_or(1.0),
            ],
        )?;
        Ok(())
    }

    pub fn all_llm_call_rows(&self) -> ViewResult<Vec<LlmCallRow>> {
        let optional_cols = [
            ("session_id", "NULL AS session_id"),
            ("conversation_id", "NULL AS conversation_id"),
            ("call_kind", "NULL AS call_kind"),
            ("status", "'observed' AS status"),
            ("error_type", "NULL AS error_type"),
            ("finish_reason", "NULL AS finish_reason"),
            ("view_source", "'unknown' AS view_source"),
            ("confidence", "NULL AS confidence"),
        ];
        let optional_select = optional_cols
            .iter()
            .map(|(column, fallback)| {
                if self.has_column("llm_calls", column) {
                    (*column).to_string()
                } else {
                    (*fallback).to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let correlation_cols = [
            ("protocol", "NULL AS protocol"),
            ("connection_id", "NULL AS connection_id"),
            ("stream_id", "NULL AS stream_id"),
            ("http_exchange_id", "NULL AS http_exchange_id"),
            ("request_id", "NULL AS request_id"),
            ("response_id", "NULL AS response_id"),
            ("correlation_method", "NULL AS correlation_method"),
            ("correlation_status", "NULL AS correlation_status"),
            ("correlation_version", "NULL AS correlation_version"),
            ("completion_reason", "NULL AS completion_reason"),
        ]
        .iter()
        .map(|(column, fallback)| {
            if self.has_column("llm_calls", column) {
                (*column).to_string()
            } else {
                (*fallback).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, {optional_select}, start_timestamp_ms, end_timestamp_ms, pid, comm,
                    provider, model, host, path, status_code,
                    COALESCE(request_body_json, '{{}}'), COALESCE(response_body_json, '{{}}'),
                    {correlation_cols}
             FROM llm_calls
             ORDER BY start_timestamp_ms DESC"
        ))?;
        let rows = stmt.query_map([], read_llm_call_row)?;
        collect_rows(rows)
    }

    pub fn token_usage_rows(&self) -> ViewResult<Vec<TokenUsageRow>> {
        let has_view_source = self.has_column("token_usage", "view_source");
        let extra_cols = if has_view_source {
            ", view_source, confidence"
        } else {
            ""
        };
        let sql = format!(
            "SELECT id, llm_call_id, timestamp_ms, pid, comm, provider, model,
                    input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                    total_tokens, source{extra_cols}
             FROM token_usage
             ORDER BY timestamp_ms, id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], move |row| {
            Ok(TokenUsageRow {
                id: row.get(0)?,
                llm_call_id: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                timestamp_ms: row.get::<_, i64>(2)? as u64,
                pid: row.get::<_, Option<i64>>(3)?.map(|v| v as u32),
                comm: row.get(4)?,
                provider: row.get(5)?,
                model: row.get(6)?,
                input_tokens: row.get(7)?,
                output_tokens: row.get(8)?,
                cache_creation_tokens: row.get(9)?,
                cache_read_tokens: row.get(10)?,
                total_tokens: row.get(11)?,
                source: row
                    .get::<_, Option<String>>(12)?
                    .unwrap_or_else(|| "unknown".to_string()),
                view_source: if has_view_source {
                    row.get::<_, Option<String>>(13)?
                        .unwrap_or_else(|| "view".to_string())
                } else {
                    "view".to_string()
                },
                confidence: if has_view_source { row.get(14)? } else { None },
            })
        })?;
        collect_rows(rows)
    }

    pub fn tool_call_rows(&self) -> ViewResult<Vec<ToolCallRow>> {
        let has_view_source = self.has_column("tool_calls", "view_source");
        let extra_cols = if has_view_source {
            ", view_source, confidence"
        } else {
            ""
        };
        let sql = format!(
            "SELECT id, session_id, conversation_id, timestamp_ms, tool_name, tool_call_id,
                    start_timestamp_ms, end_timestamp_ms, duration_ms, status, input_json,
                    output_json, related_pid, related_event_id{extra_cols}
             FROM tool_calls
             ORDER BY timestamp_ms, id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], move |row| {
            let input_json: Option<String> = row.get(10)?;
            let output_json: Option<String> = row.get(11)?;
            Ok(ToolCallRow {
                id: row.get(0)?,
                session_id: row.get(1)?,
                conversation_id: row.get(2)?,
                timestamp_ms: row.get::<_, i64>(3)? as u64,
                tool_name: row.get(4)?,
                tool_call_id: row.get(5)?,
                start_timestamp_ms: row.get::<_, Option<i64>>(6)?.map(|v| v as u64),
                end_timestamp_ms: row.get::<_, Option<i64>>(7)?.map(|v| v as u64),
                duration_ms: row.get::<_, Option<i64>>(8)?.map(|v| v as u64),
                status: row.get(9)?,
                input: parse_optional_json(input_json.as_deref()),
                output: parse_optional_json(output_json.as_deref()),
                related_pid: row.get::<_, Option<i64>>(12)?.map(|v| v as u32),
                related_event_id: row.get(13)?,
                view_source: if has_view_source {
                    row.get::<_, Option<String>>(14)?
                        .unwrap_or_else(|| "view".to_string())
                } else {
                    "view".to_string()
                },
                confidence: if has_view_source { row.get(15)? } else { None },
            })
        })?;
        collect_rows(rows)
    }

    pub fn resource_sample_rows(&self) -> ViewResult<Vec<ResourceSampleRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT timestamp_ms, pid, comm, cpu_percent, rss_mb
             FROM resource_samples
             ORDER BY timestamp_ms",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ResourceSampleRow {
                timestamp_ms: row.get::<_, i64>(0)? as u64,
                pid: row.get::<_, Option<i64>>(1)?.map(|v| v as u32),
                comm: row.get(2)?,
                cpu_percent: row.get(3)?,
                rss_mb: row.get(4)?,
            })
        })?;
        collect_rows(rows)
    }

    pub fn network_target_rows(&self) -> ViewResult<Vec<NetworkTargetRow>> {
        let sandbox = self.optional_sandbox_column("network_targets");
        let mut stmt = self.conn.prepare(&format!(
            "SELECT pid, comm, host, path, count, error_count, first_timestamp_ms, last_timestamp_ms, {sandbox}
             FROM network_targets ORDER BY count DESC, host, path"
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok(NetworkTargetRow {
                sandbox_id: row.get(8)?,
                pid: row.get::<_, Option<i64>>(0)?.map(|v| v as u32),
                comm: row.get(1)?,
                host: row.get(2)?,
                path: row.get(3)?,
                count: row.get(4)?,
                error_count: row.get(5)?,
                first_timestamp_ms: row.get::<_, Option<i64>>(6)?.map(|v| v as u64),
                last_timestamp_ms: row.get::<_, Option<i64>>(7)?.map(|v| v as u64),
            })
        })?;
        collect_rows(rows)
    }

    pub fn all_audit_event_rows(&self) -> ViewResult<Vec<AuditEventRow>> {
        let view_source_col = if self.has_column("audit_events", "view_source") {
            "view_source"
        } else {
            "'unknown' AS view_source"
        };
        let confidence_col = if self.has_column("audit_events", "confidence") {
            "confidence"
        } else {
            "NULL AS confidence"
        };
        let sandbox = self.optional_sandbox_column("audit_events");
        let sql = format!(
            "SELECT id, timestamp_ms, audit_type, pid, comm, subject, action,
                    target, status, summary, details_json, {view_source_col}, {confidence_col}, {sandbox}
             FROM audit_events
             ORDER BY timestamp_ms, id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], read_audit_event_row)?;
        collect_rows(rows)
    }

    pub fn process_node_rows(&self) -> ViewResult<Vec<ProcessNodeRow>> {
        let has_view_source = self.has_column("process_nodes", "view_source");
        let provenance = if has_view_source {
            "view_source, confidence"
        } else {
            "'view', NULL"
        };
        let sandbox = self.optional_sandbox_column("process_nodes");
        let exit_signal_col = if self.has_column("process_nodes", "exit_signal") {
            "exit_signal"
        } else {
            "NULL"
        };
        let extra_cols = format!(", {provenance}, {sandbox}, {exit_signal_col}");
        let sql = format!(
            "SELECT id, pid, ppid, root_pid, start_timestamp_ms, end_timestamp_ms,
                    comm, command, argv_json, cwd, exit_code, status{extra_cols}
             FROM process_nodes
             ORDER BY COALESCE(start_timestamp_ms, end_timestamp_ms, 0), pid, id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], move |row| {
            let argv_json: String = row.get(8)?;
            Ok(ProcessNodeRow {
                sandbox_id: row.get(14)?,
                id: row.get(0)?,
                pid: row.get::<_, i64>(1)? as u32,
                ppid: row.get::<_, Option<i64>>(2)?.map(|v| v as u32),
                root_pid: row.get::<_, Option<i64>>(3)?.map(|v| v as u32),
                start_timestamp_ms: row.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                end_timestamp_ms: row.get::<_, Option<i64>>(5)?.map(|v| v as u64),
                comm: row.get(6)?,
                command: row.get(7)?,
                argv: serde_json::from_str(&argv_json).unwrap_or_default(),
                cwd: row.get(9)?,
                exit_code: row.get::<_, Option<i64>>(10)?.map(|v| v as i32),
                exit_signal: row.get::<_, Option<i64>>(15)?.map(|v| v as i32),
                status: row.get(11)?,
                view_source: if has_view_source {
                    row.get::<_, Option<String>>(12)?
                        .unwrap_or_else(|| "view".to_string())
                } else {
                    "view".to_string()
                },
                confidence: if has_view_source { row.get(13)? } else { None },
            })
        })?;
        collect_rows(rows)
    }
}

impl ViewSink for SqliteStore {
    fn sandbox(&mut self, row: &SandboxRow) -> ViewResult<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sandboxes (id, row_json) VALUES (?1, ?2)",
            params![row.identity.id, serde_json::to_string(row)?],
        )?;
        Ok(())
    }

    fn llm_call(&mut self, row: &LlmCallRow) -> ViewResult<()> {
        self.insert_llm_call(row)
    }

    fn token_usage(&mut self, row: &TokenUsageRow) -> ViewResult<()> {
        self.insert_token_usage(row)
    }

    fn audit_event(&mut self, row: &AuditEventRow) -> ViewResult<()> {
        self.insert_audit_event(row)
    }

    fn process_node(&mut self, row: &ProcessNodeRow) -> ViewResult<()> {
        self.upsert_process_node(row)
    }

    fn tool_call(&mut self, row: &ToolCallRow) -> ViewResult<()> {
        self.insert_tool_call(row)
    }

    fn network_target(&mut self, row: &NetworkTargetRow) -> ViewResult<()> {
        self.upsert_network_target(row)
    }

    fn resource_sample(&mut self, row: &ResourceSampleRow) -> ViewResult<()> {
        self.insert_resource_sample(row)
    }
}

fn read_llm_call_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LlmCallRow> {
    let request_json: String = row.get(18)?;
    let response_json: String = row.get(19)?;
    Ok(LlmCallRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        conversation_id: row.get(2)?,
        call_kind: row.get(3)?,
        status: row
            .get::<_, Option<String>>(4)?
            .unwrap_or_else(|| "observed".to_string()),
        error_type: row.get(5)?,
        finish_reason: row.get(6)?,
        view_source: row
            .get::<_, Option<String>>(7)?
            .unwrap_or_else(|| "unknown".to_string()),
        confidence: row.get(8)?,
        start_timestamp_ms: row.get::<_, i64>(9)? as u64,
        end_timestamp_ms: row.get::<_, Option<i64>>(10)?.map(|v| v as u64),
        pid: row.get::<_, Option<i64>>(11)?.map(|v| v as u32),
        comm: row.get(12)?,
        provider: row.get(13)?,
        model: row.get(14)?,
        host: row.get(15)?,
        path: row.get(16)?,
        status_code: row.get::<_, Option<i64>>(17)?.map(|v| v as u16),
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        request: parse_json_value(&request_json),
        response: parse_json_value(&response_json),
        protocol: row.get(20)?,
        connection_id: row.get(21)?,
        stream_id: row.get::<_, Option<i64>>(22)?.map(|value| value as u32),
        http_exchange_id: row.get(23)?,
        request_id: row.get(24)?,
        response_id: row.get(25)?,
        correlation_method: row.get(26)?,
        correlation_status: row.get(27)?,
        correlation_version: row.get::<_, Option<i64>>(28)?.map(|value| value as u16),
        completion_reason: row.get(29)?,
    })
}

fn read_audit_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditEventRow> {
    let details_json: String = row.get(10)?;
    Ok(AuditEventRow {
        sandbox_id: row.get(13)?,
        id: row.get(0)?,
        timestamp_ms: row.get::<_, i64>(1)? as u64,
        audit_type: row.get(2)?,
        pid: row.get::<_, Option<i64>>(3)?.map(|v| v as u32),
        comm: row.get(4)?,
        subject: row.get(5)?,
        action: row.get(6)?,
        target: row.get(7)?,
        status: row.get(8)?,
        summary: row.get(9)?,
        details: parse_json_value(&details_json),
        view_source: row
            .get::<_, Option<String>>(11)?
            .unwrap_or_else(|| "unknown".to_string()),
        confidence: row.get(12)?,
    })
}

fn collect_rows<T, F>(rows: rusqlite::MappedRows<'_, F>) -> ViewResult<Vec<T>>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn network_target_id(target: &NetworkTargetRow) -> String {
    let path = target.path.as_deref().unwrap_or_default();
    format!(
        "net:{}:{}:{}:{}:{}:{}",
        target.sandbox_id.as_deref().unwrap_or_default(),
        target.pid.unwrap_or_default(),
        target.host.len(),
        target.host,
        path.len(),
        path
    )
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sandboxes (
  id TEXT PRIMARY KEY,
  row_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS network_targets (
  id TEXT PRIMARY KEY,
  pid INTEGER,
  comm TEXT,
  host TEXT NOT NULL,
  path TEXT,
  count INTEGER NOT NULL DEFAULT 0,
  error_count INTEGER NOT NULL DEFAULT 0,
  first_timestamp_ms INTEGER,
  last_timestamp_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_network_targets_host ON network_targets(host);
CREATE INDEX IF NOT EXISTS idx_network_targets_pid ON network_targets(pid);

CREATE TABLE IF NOT EXISTS llm_calls (
  id TEXT PRIMARY KEY,
  session_id TEXT,
  conversation_id TEXT,
  start_timestamp_ms INTEGER NOT NULL,
  end_timestamp_ms INTEGER,
  pid INTEGER,
  comm TEXT,
  provider TEXT,
  model TEXT,
  call_kind TEXT,
  status TEXT NOT NULL DEFAULT 'observed',
  error_type TEXT,
  finish_reason TEXT,
  host TEXT,
  path TEXT,
  status_code INTEGER,
  request_body_json TEXT,
  response_body_json TEXT,
  view_source TEXT,
  confidence REAL,
  protocol TEXT,
  connection_id TEXT,
  stream_id INTEGER,
  http_exchange_id TEXT,
  request_id TEXT,
  response_id TEXT,
  correlation_method TEXT,
  correlation_status TEXT,
  correlation_version INTEGER,
  completion_reason TEXT
);

CREATE INDEX IF NOT EXISTS idx_llm_calls_time ON llm_calls(start_timestamp_ms);

CREATE TABLE IF NOT EXISTS token_usage (
  id TEXT PRIMARY KEY,
  llm_call_id TEXT,
  timestamp_ms INTEGER NOT NULL,
  pid INTEGER,
  comm TEXT,
  provider TEXT,
  model TEXT,
  input_tokens INTEGER DEFAULT 0,
  output_tokens INTEGER DEFAULT 0,
  cache_creation_tokens INTEGER DEFAULT 0,
  cache_read_tokens INTEGER DEFAULT 0,
  total_tokens INTEGER DEFAULT 0,
  source TEXT NOT NULL,
  view_source TEXT,
  confidence REAL
);

CREATE INDEX IF NOT EXISTS idx_token_time ON token_usage(timestamp_ms);
CREATE INDEX IF NOT EXISTS idx_token_model_time ON token_usage(model, timestamp_ms);
CREATE INDEX IF NOT EXISTS idx_token_comm_time ON token_usage(comm, timestamp_ms);

CREATE TABLE IF NOT EXISTS audit_events (
  id TEXT PRIMARY KEY,
  timestamp_ms INTEGER NOT NULL,
  audit_type TEXT NOT NULL,
  pid INTEGER,
  comm TEXT,
  subject TEXT,
  action TEXT,
  target TEXT,
  status TEXT,
  summary TEXT,
  details_json TEXT NOT NULL DEFAULT '{}',
  view_source TEXT NOT NULL DEFAULT 'unknown',
  confidence REAL
);

CREATE INDEX IF NOT EXISTS idx_audit_type_time ON audit_events(audit_type, timestamp_ms);
CREATE INDEX IF NOT EXISTS idx_audit_pid_time ON audit_events(pid, timestamp_ms);

CREATE TABLE IF NOT EXISTS process_nodes (
  id TEXT PRIMARY KEY,
  pid INTEGER NOT NULL,
  ppid INTEGER,
  root_pid INTEGER,
  start_timestamp_ms INTEGER,
  end_timestamp_ms INTEGER,
  comm TEXT,
  command TEXT,
  argv_json TEXT NOT NULL DEFAULT '[]',
  cwd TEXT,
  exit_code INTEGER,
  exit_signal INTEGER,
  status TEXT,
  view_source TEXT NOT NULL,
  confidence REAL
);

CREATE INDEX IF NOT EXISTS idx_process_nodes_pid ON process_nodes(pid);
CREATE INDEX IF NOT EXISTS idx_process_nodes_parent ON process_nodes(ppid);

CREATE TABLE IF NOT EXISTS tool_calls (
  id TEXT PRIMARY KEY,
  session_id TEXT,
  conversation_id TEXT,
  timestamp_ms INTEGER NOT NULL,
  start_timestamp_ms INTEGER,
  end_timestamp_ms INTEGER,
  duration_ms INTEGER,
  tool_name TEXT,
  tool_call_id TEXT,
  status TEXT,
  input_json TEXT,
  output_json TEXT,
  related_pid INTEGER,
  related_event_id TEXT,
  view_source TEXT NOT NULL,
  confidence REAL
);

CREATE INDEX IF NOT EXISTS idx_tool_time ON tool_calls(timestamp_ms);
CREATE INDEX IF NOT EXISTS idx_tool_name_time ON tool_calls(tool_name, timestamp_ms);

CREATE TABLE IF NOT EXISTS resource_samples (
  timestamp_ms INTEGER NOT NULL,
  pid INTEGER,
  comm TEXT,
  cpu_percent REAL,
  rss_mb INTEGER
);

"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn create_legacy_audit_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE audit_events (
              id TEXT PRIMARY KEY,
              timestamp_ms INTEGER NOT NULL,
              audit_type TEXT NOT NULL,
              pid INTEGER,
              comm TEXT,
              subject TEXT,
              action TEXT,
              target TEXT,
              status TEXT,
              summary TEXT,
              details_json TEXT NOT NULL DEFAULT '{}'
            );
            INSERT INTO audit_events (
              id, timestamp_ms, audit_type, pid, comm, action, target, status, details_json
            ) VALUES (
              'legacy-audit', 1000, 'file', 42, 'agent', 'write', '/tmp/example',
              'observed', '{}'
            );
            "#,
        )
        .unwrap();
    }

    #[test]
    fn open_migrates_legacy_llm_calls_schema() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("legacy.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE llm_calls (
                  id TEXT PRIMARY KEY,
                  start_timestamp_ms INTEGER NOT NULL,
                  end_timestamp_ms INTEGER,
                  pid INTEGER,
                  comm TEXT,
                  provider TEXT,
                  model TEXT,
                  host TEXT,
                  path TEXT,
                  status_code INTEGER,
                  request_body_json TEXT,
                  response_body_json TEXT
                );
                INSERT INTO llm_calls (
                  id, start_timestamp_ms, end_timestamp_ms, pid, comm, provider, model,
                  host, path, status_code, request_body_json, response_body_json
                ) VALUES (
                  'legacy-call', 1000, 1100, 42, 'agent', 'openai', 'gpt-test',
                  'api.openai.com', '/v1/chat/completions', 200, '{}', '{}'
                );
                "#,
            )
            .unwrap();
        }

        let store = SqliteStore::open(&db).unwrap();
        for column in [
            "session_id",
            "conversation_id",
            "call_kind",
            "status",
            "error_type",
            "finish_reason",
            "view_source",
            "confidence",
            "protocol",
            "connection_id",
            "stream_id",
            "http_exchange_id",
            "request_id",
            "response_id",
            "correlation_method",
            "correlation_status",
            "correlation_version",
            "completion_reason",
        ] {
            assert!(store.has_column("llm_calls", column), "{column}");
        }

        let calls = store.all_llm_call_rows().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "legacy-call");
        assert_eq!(calls[0].status, "observed");
        assert_eq!(calls[0].session_id, None);
        assert_eq!(calls[0].conversation_id, None);
        assert_eq!(calls[0].view_source, "unknown");
        assert_eq!(calls[0].confidence, None);
    }

    #[test]
    fn readonly_legacy_audit_rows_have_unknown_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("legacy-audit-readonly.db");
        create_legacy_audit_db(&db);

        let store = SqliteStore::open_readonly(&db).unwrap();
        let rows = store.all_audit_event_rows().unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].view_source, "unknown");
        assert_eq!(rows[0].confidence, None);
    }

    #[test]
    fn open_migrates_legacy_audit_provenance_columns() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("legacy-audit-migrate.db");
        create_legacy_audit_db(&db);

        let store = SqliteStore::open(&db).unwrap();

        assert!(store.has_column("audit_events", "view_source"));
        assert!(store.has_column("audit_events", "confidence"));
        let rows = store.all_audit_event_rows().unwrap();
        assert_eq!(rows[0].view_source, "unknown");
        assert_eq!(rows[0].confidence, None);
    }

    #[test]
    fn audit_event_round_trips_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("audit-provenance.db");
        let mut store = SqliteStore::open(&db).unwrap();
        store
            .audit_event(&AuditEventRow {
                sandbox_id: None,
                id: "audit-provenance".to_string(),
                timestamp_ms: 1_000,
                audit_type: "network".to_string(),
                pid: Some(42),
                comm: Some("agent".to_string()),
                subject: None,
                action: Some("connect".to_string()),
                target: Some("api.example.test:443".to_string()),
                status: Some("observed".to_string()),
                summary: None,
                details: serde_json::json!({}),
                view_source: "view".to_string(),
                confidence: Some(0.75),
            })
            .unwrap();

        let rows = store.all_audit_event_rows().unwrap();
        assert_eq!(rows[0].view_source, "view");
        assert_eq!(rows[0].confidence, Some(0.75));
    }

    #[test]
    fn llm_call_round_trips_correlation_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("correlation.db");
        let mut store = SqliteStore::open(&db).unwrap();
        store
            .llm_call(&LlmCallRow {
                id: "llm-correlation".to_string(),
                start_timestamp_ms: 1_000,
                end_timestamp_ms: Some(2_000),
                status: "complete".to_string(),
                request: serde_json::json!({"model": "gpt-test"}),
                response: serde_json::json!({"id": "chatcmpl-1"}),
                view_source: "view".to_string(),
                confidence: Some(1.0),
                protocol: Some("HTTP/2".to_string()),
                connection_id: Some("conn-1".to_string()),
                stream_id: Some(3),
                http_exchange_id: Some("exchange-1".to_string()),
                request_id: Some("request-1".to_string()),
                response_id: Some("chatcmpl-1".to_string()),
                correlation_method: Some("h2_stream".to_string()),
                correlation_status: Some("exact".to_string()),
                correlation_version: Some(2),
                completion_reason: Some("done".to_string()),
                ..Default::default()
            })
            .unwrap();

        let rows = store.all_llm_call_rows().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.protocol.as_deref(), Some("HTTP/2"));
        assert_eq!(row.connection_id.as_deref(), Some("conn-1"));
        assert_eq!(row.stream_id, Some(3));
        assert_eq!(row.http_exchange_id.as_deref(), Some("exchange-1"));
        assert_eq!(row.response_id.as_deref(), Some("chatcmpl-1"));
        assert_eq!(row.correlation_method.as_deref(), Some("h2_stream"));
        assert_eq!(row.correlation_status.as_deref(), Some("exact"));
        assert_eq!(row.correlation_version, Some(2));
        assert_eq!(row.completion_reason.as_deref(), Some("done"));
    }

    #[test]
    fn process_node_exit_signal_round_trips_and_migrates_legacy_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("exit_signal.db");

        // Create legacy table without exit_signal and verify read-only open tolerates it.
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE process_nodes (
                    id TEXT PRIMARY KEY, pid INTEGER NOT NULL, ppid INTEGER, root_pid INTEGER,
                    start_timestamp_ms INTEGER, end_timestamp_ms INTEGER, comm TEXT, command TEXT,
                    argv_json TEXT NOT NULL DEFAULT '[]', cwd TEXT, exit_code INTEGER, status TEXT,
                    view_source TEXT NOT NULL, confidence REAL
                );
                INSERT INTO process_nodes (id, pid, comm, exit_code, status, view_source)
                VALUES ('legacy-1', 100, 'sh', 0, 'success', 'view');",
            )
            .unwrap();
        }
        let ro = SqliteStore::open_readonly(&db).unwrap();
        let legacy_rows = ro.process_node_rows().unwrap();
        assert_eq!(legacy_rows.len(), 1);
        assert_eq!(legacy_rows[0].exit_signal, None);
        drop(ro);

        // Re-open read-write (migrates column), upsert signaled/normal/nonzero exits, and verify.
        let mut store = SqliteStore::open(&db).unwrap();
        for (id, pid, exit_code, exit_signal, status) in [
            ("p-term", 201, Some(0), Some(15), "failure"),
            ("p-kill", 202, Some(0), Some(9), "failure"),
            ("p-ok", 203, Some(0), None, "success"),
            ("p-err", 204, Some(2), None, "failure"),
        ] {
            store
                .process_node(&ProcessNodeRow {
                    sandbox_id: None,
                    id: id.to_string(),
                    pid,
                    ppid: Some(1),
                    root_pid: None,
                    start_timestamp_ms: Some(1000),
                    end_timestamp_ms: Some(2000),
                    comm: Some("worker".to_string()),
                    command: None,
                    argv: Vec::new(),
                    cwd: None,
                    exit_code,
                    exit_signal,
                    status: Some(status.to_string()),
                    view_source: "view".to_string(),
                    confidence: Some(1.0),
                })
                .unwrap();
        }
        let rows = store.process_node_rows().unwrap();
        let by_id: std::collections::HashMap<_, _> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
        assert_eq!(by_id["p-term"].exit_signal, Some(15));
        assert_eq!(by_id["p-kill"].exit_signal, Some(9));
        assert_eq!(by_id["p-ok"].exit_signal, None);
        assert_eq!(by_id["p-err"].exit_code, Some(2));
        assert_eq!(by_id["p-err"].exit_signal, None);
    }
}
