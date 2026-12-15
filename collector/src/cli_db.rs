// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use crate::model::{AGENT_NATIVE_SOURCE, SnapshotOptions, TokenSummary};
use crate::output::{
    FileAccessSummary, SessionSummary, SummaryStats, print_audit_rows, print_exported_snapshot,
    print_json, print_llm_prompts, print_session_summary, print_token_summary, prompt_text_chars,
    sorted_top_counts,
};
use crate::sources::agent_native as agent_native_sessions;
#[cfg(test)]
use crate::sources::sqlite::load_view as load_sqlite_view;
use crate::sources::sqlite::load_view_with_observed_session_prompts as load_sqlite_view_with_observed_session_prompts;
use crate::view::MaterializedView;

#[cfg(test)]
use crate::sinks::sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

pub(crate) fn configured_db_path(cli_value: &Option<String>) -> Option<String> {
    cli_value
        .clone()
        .or_else(|| std::env::var("AGENTSIGHT_DB_PATH").ok())
}

pub(crate) fn load_agentsight_view(
    db: Option<&str>,
) -> Result<MaterializedView, Box<dyn std::error::Error + Send + Sync>> {
    match db {
        Some(db) => load_sqlite_view_with_observed_session_prompts(db),
        None => {
            let mut view = MaterializedView::new();
            view.set_source(AGENT_NATIVE_SOURCE);
            agent_native_sessions::import_recent(&mut view, 25);
            Ok(view)
        }
    }
}

pub(crate) fn run_token_query(
    db: Option<&str>,
    group_by: &str,
    json: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let view = load_agentsight_view(db)?;
    let rows = view.token_summary(group_by);
    if json {
        print_json(&rows)?;
    } else {
        print_token_summary(group_by, &rows);
    }
    Ok(())
}

pub(crate) fn run_audit_query(
    db: Option<&str>,
    audit_type: Option<&str>,
    limit: usize,
    json: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let view = load_agentsight_view(db)?;
    let rows = view.audit_rows(audit_type, limit);
    if json {
        print_json(&rows)?;
    } else {
        print_audit_rows(&rows);
    }
    Ok(())
}

pub(crate) fn run_prompts_query(
    db: Option<&str>,
    limit: usize,
    json: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let view = load_agentsight_view(db)?;
    let rows = view.llm_call_rows(limit);
    if json {
        print_json(&rows)?;
    } else {
        print_llm_prompts(&rows);
    }
    Ok(())
}

pub(crate) fn run_export(
    db: Option<&str>,
    output: &str,
    audit_limit: usize,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let view = load_agentsight_view(db)?;
    let snapshot = view.export_snapshot(SnapshotOptions { audit_limit });
    let json = serde_json::to_vec_pretty(&snapshot)?;
    if output == "-" {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&json)?;
        stdout.write_all(b"\n")?;
    } else {
        std::fs::write(output, json)?;
        print_exported_snapshot(output);
    }
    Ok(())
}

impl SessionSummary {
    pub(crate) fn from_view(
        view: &MaterializedView,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let snap = view.export_snapshot(SnapshotOptions {
            audit_limit: 50_000,
        });
        let s = &snap.summary;
        let llm_rows = view.llm_call_rows(50_000);
        let first_llm_after_ms = s.start_timestamp_ms.and_then(|start| {
            llm_rows
                .iter()
                .map(|row| row.start_timestamp_ms)
                .min()
                .and_then(|ts| ts.checked_sub(start))
        });
        let mut prompt_chars = SummaryStats::default();
        let mut llm_latency_ms = SummaryStats::default();
        for row in &llm_rows {
            if let Some(chars) = prompt_text_chars(&row.request) {
                prompt_chars.add(chars as u64);
            }
            if let Some(delta) = row
                .end_timestamp_ms
                .and_then(|end| end.checked_sub(row.start_timestamp_ms))
            {
                llm_latency_ms.add(delta);
            }
        }
        let models = token_summary_tuples(&snap.token_summary);
        let mut processes = BTreeMap::new();
        let mut process_exits = BTreeMap::new();
        for row in snap
            .audit_events
            .iter()
            .filter(|row| row.audit_type == "process")
        {
            match row.action.as_deref() {
                Some("exec") => {
                    *processes
                        .entry(row.comm.clone().unwrap_or_default())
                        .or_default() += 1;
                }
                Some("exit") => {
                    let status = row.status.as_deref().unwrap_or("observed").to_string();
                    *process_exits.entry(status).or_default() += 1;
                }
                _ => {}
            }
        }
        let mut seen_files = BTreeSet::new();
        let mut files = Vec::new();
        let mut file_access = FileAccessSummary::default();
        let mut file_dirs = BTreeMap::new();
        for row in &snap.audit_events {
            if row.audit_type != "file" {
                continue;
            }
            file_access.events += 1;
            let action = row.action.as_deref().unwrap_or("observed").to_string();
            *file_access.actions.entry(action).or_default() += 1;
            let outcome = row.status.as_deref().unwrap_or("observed").to_string();
            *file_access.outcomes.entry(outcome).or_default() += 1;
            if let Some(delta) = after_start(s.start_timestamp_ms, row.timestamp_ms) {
                file_access.first_after_ms = Some(
                    file_access
                        .first_after_ms
                        .map_or(delta, |current| current.min(delta)),
                );
                file_access.last_after_ms = Some(
                    file_access
                        .last_after_ms
                        .map_or(delta, |current| current.max(delta)),
                );
            }
            if let Some(target) = row.target.as_ref() {
                if seen_files.insert(target.clone()) {
                    files.push(target.clone());
                }
                *file_dirs.entry(file_directory(target)).or_default() += 1;
            }
        }
        file_access.directories = sorted_top_counts(file_dirs, 8);

        let mut endpoint_counts = BTreeMap::<String, usize>::new();
        let mut network_events = 0usize;
        for target in &snap.network_targets {
            network_events += target.count.max(0) as usize;
            let endpoint = target
                .path
                .as_ref()
                .filter(|path| !path.is_empty())
                .map(|path| format!("{}{}", target.host, path))
                .unwrap_or_else(|| target.host.clone());
            *endpoint_counts.entry(endpoint).or_default() += target.count.max(0) as usize;
        }
        if network_events == 0 {
            for row in snap
                .audit_events
                .iter()
                .filter(|row| row.audit_type == "network")
            {
                network_events += 1;
                if let Some(target) = row.target.as_ref().filter(|target| !target.is_empty()) {
                    *endpoint_counts.entry(target.clone()).or_default() += 1;
                }
            }
        }
        let endpoints = sorted_top_counts(endpoint_counts, 8)
            .into_iter()
            .map(|(endpoint, count)| format!("{endpoint}({count})"))
            .collect();
        let first_tool_after_ms = snap
            .tool_calls
            .iter()
            .map(|row| row.timestamp_ms)
            .min()
            .and_then(|ts| after_start(s.start_timestamp_ms, ts));
        let mut tool_calls = BTreeMap::new();
        let mut tool_duration_ms = SummaryStats::default();
        for row in &snap.tool_calls {
            *tool_calls
                .entry(row.tool_name.clone().unwrap_or_else(|| "?".to_string()))
                .or_default() += 1;
            if let Some(duration_ms) = row.duration_ms {
                tool_duration_ms.add(duration_ms);
            }
        }
        Ok(Self {
            source: s.source.clone(),
            duration_s: s.duration_s(),
            api_calls: s.llm_calls,
            total_tokens: s.total_tokens,
            first_llm_after_ms,
            first_tool_after_ms,
            prompt_chars,
            llm_latency_ms,
            models,
            processes,
            process_exits,
            tool_calls,
            tool_duration_ms,
            files,
            file_access,
            network_events,
            endpoints,
        })
    }
}

fn after_start(start_timestamp_ms: Option<u64>, timestamp_ms: u64) -> Option<u64> {
    start_timestamp_ms.and_then(|start| timestamp_ms.checked_sub(start))
}

fn token_summary_tuples(rows: &[TokenSummary]) -> Vec<(String, i64, i64, i64, i64)> {
    rows.iter()
        .filter(|row| row.input_tokens != 0 || row.output_tokens != 0 || row.total_tokens != 0)
        .map(|row| {
            (
                row.group.clone(),
                row.input_tokens,
                row.output_tokens,
                row.total_tokens,
                row.calls,
            )
        })
        .collect()
}

fn file_directory(path: &str) -> String {
    match path.rfind(['/', '\\']) {
        Some(0) => path[..1].to_string(),
        Some(pos) => {
            if path.as_bytes().get(pos - 1) == Some(&b':') {
                path[..=pos].to_string()
            } else {
                path[..pos].to_string()
            }
        }
        None => ".".to_string(),
    }
}

pub(crate) fn run_db_summary(
    db: Option<&str>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let view = load_agentsight_view(db)?;
    print_session_summary(&SessionSummary::from_view(&view)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use serde_json::json;

    fn sqlite_summary(db: &std::path::Path) -> SessionSummary {
        let view = load_sqlite_view(db).unwrap();
        SessionSummary::from_view(&view).unwrap()
    }

    #[test]
    fn sqlite_load_view_does_not_create_missing_db() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("missing.db");

        assert!(load_sqlite_view(&db).is_err());
        assert!(!db.exists());
    }

    #[test]
    fn token_queries_use_highest_priority_source_per_llm_call() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("token-priority.db");
        let store = SqliteStore::open(&db).unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO llm_calls (
                    id, start_timestamp_ms, end_timestamp_ms, pid, comm, model, view_source
                 ) VALUES ('llm-1', 1000, 1200, 42, 'claude', 'claude-sonnet-4', 'view')",
                [],
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO token_usage (
                    id, llm_call_id, timestamp_ms, pid, comm, model,
                    input_tokens, output_tokens, total_tokens, source, confidence
                 ) VALUES
                 ('token-response', 'llm-1', 1200, 42, 'claude', 'claude-sonnet-4',
                    10, 5, 15, 'response_usage', 0.95),
                 ('token-native', 'llm-1', 1201, 42, 'claude', 'claude-sonnet-4',
                    100, 50, 150, 'agent_native_session', 0.80)",
                [],
            )
            .unwrap();

        let view = load_sqlite_view(&db).unwrap();
        let tokens = view.token_summary("model");
        assert_eq!(tokens[0].group, "claude-sonnet-4");
        // Network-observed response usage is the primary fact source.
        assert_eq!(tokens[0].total_tokens, 15);
        assert_eq!(tokens[0].calls, 1);

        let calls = view.llm_call_rows(10);
        assert_eq!(calls[0].total_tokens, 15);
    }

    #[test]
    fn sqlite_summary_reports_timeline_prompt_and_access_scope() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("summary.db");
        let mut view = MaterializedView::new();
        view.add_sink(Box::new(SqliteStore::open(&db).unwrap()));

        for event in [
            Event::new_with_timestamp(
                1_000,
                "process".to_string(),
                42,
                "claude".to_string(),
                json!({"event": "EXEC", "filename": "/usr/bin/claude"}),
            ),
            Event::new_with_timestamp(
                1_200,
                "http_parser".to_string(),
                42,
                "claude".to_string(),
                json!({
                    "tid": 7,
                    "message_type": "request",
                    "method": "POST",
                    "path": "/v1/messages",
                    "headers": {"host": "api.anthropic.com"},
                    "body": "{\"model\":\"claude-sonnet-4\",\"messages\":[{\"role\":\"user\",\"content\":\"hello summary\"}]}"
                }),
            ),
            Event::new_with_timestamp(
                1_700,
                "http_parser".to_string(),
                42,
                "claude".to_string(),
                json!({
                    "tid": 7,
                    "message_type": "response",
                    "path": "/v1/messages",
                    "headers": {"host": "api.anthropic.com"},
                    "status_code": 200,
                    "body": "{\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}"
                }),
            ),
            Event::new_with_timestamp(
                1_800,
                "process".to_string(),
                42,
                "claude".to_string(),
                json!({"event": "FILE_WRITE", "path": "/tmp/agentsight-summary/a.txt"}),
            ),
            Event::new_with_timestamp(
                1_900,
                "process".to_string(),
                42,
                "claude".to_string(),
                json!({"event": "FILE_WRITE", "path": "/tmp/agentsight-summary/sub/b.txt"}),
            ),
        ] {
            view.ingest_event(&event).unwrap();
        }

        view.emit_tool_call(crate::model::ToolCallRow {
            id: "tool-1".to_string(),
            session_id: None,
            conversation_id: None,
            timestamp_ms: 1_500,
            tool_name: Some("Bash".to_string()),
            tool_call_id: None,
            start_timestamp_ms: Some(1_500),
            end_timestamp_ms: Some(1_650),
            duration_ms: Some(150),
            status: None,
            input: json!({}),
            output: json!({}),
            related_pid: None,
            related_event_id: None,
            view_source: "claude-code".to_string(),
            confidence: None,
        })
        .unwrap();

        let summary = sqlite_summary(&db);
        assert_eq!(summary.duration_s, 0.9);
        assert_eq!(summary.api_calls, 1);
        assert_eq!(summary.total_tokens, 15);
        assert_eq!(summary.first_llm_after_ms, Some(200));
        assert_eq!(summary.first_tool_after_ms, Some(500));
        assert_eq!(summary.prompt_chars.count, 1);
        assert_eq!(summary.prompt_chars.total, 13);
        assert_eq!(summary.llm_latency_ms.count, 1);
        assert_eq!(summary.llm_latency_ms.total, 500);
        assert_eq!(summary.tool_calls.get("Bash"), Some(&1));
        assert_eq!(summary.tool_duration_ms.count, 1);
        assert_eq!(summary.tool_duration_ms.total, 150);
        assert_eq!(summary.file_access.events, 2);
        assert_eq!(summary.file_access.actions.get("write"), Some(&2));
        assert_eq!(summary.files.len(), 2);
        assert_eq!(summary.network_events, 2);
        assert!(
            summary
                .endpoints
                .contains(&"api.anthropic.com/v1/messages(2)".to_string())
        );
    }

    #[test]
    fn sqlite_summary_counts_llm_calls_without_token_usage() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("summary-zero-token.db");
        SqliteStore::open(&db)
            .unwrap()
            .connection()
            .execute(
                "INSERT INTO llm_calls (id, start_timestamp_ms, status)
                 VALUES ('llm-zero-token', 1000, 'success')",
                [],
            )
            .unwrap();

        let summary = sqlite_summary(&db);
        assert_eq!(summary.api_calls, 1);
        assert_eq!(summary.total_tokens, 0);
        assert!(summary.models.is_empty());
    }

    #[test]
    fn sqlite_summary_does_not_read_touched_local_claude_log_without_projection() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("local-log.db");
        let session_path =
            agent_session::fixture_session_path(agent_session::AGENT_CLAUDE, temp.path()).unwrap();
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        std::fs::write(
            &session_path,
            concat!(
                "{\"type\":\"assistant\",\"requestId\":\"req_1\",\"message\":{\"model\":\"claude-opus-4-6\",\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\"}],\"usage\":{\"input_tokens\":3,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":7,\"output_tokens\":11}}}\n",
                "{\"type\":\"result\",\"duration_ms\":1200,\"usage\":{\"input_tokens\":3,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":7,\"output_tokens\":11},\"modelUsage\":{\"claude-opus-4-6\":{\"inputTokens\":3,\"outputTokens\":11,\"cacheCreationInputTokens\":5,\"cacheReadInputTokens\":7}}}\n",
            ),
        )
        .unwrap();

        let store = SqliteStore::open(&db).unwrap();
        let session_path_string = session_path.to_string_lossy().to_string();
        store
            .connection()
            .execute(
                "INSERT INTO audit_events (
                    id, timestamp_ms, audit_type, pid, comm, action, target, status, details_json
                 ) VALUES ('audit-1', 1000, 'file', 42, 'claude', 'write', ?1, 'observed', '{}')",
                [session_path_string.as_str()],
            )
            .unwrap();

        let summary = sqlite_summary(&db);
        assert!(summary.models.is_empty());
        assert!(summary.tool_calls.is_empty());

        let token_rows: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM token_usage", [], |row| row.get(0))
            .unwrap();
        assert_eq!(token_rows, 0);
    }

    #[test]
    fn sqlite_summary_uses_db_tokens_without_local_log_overlay() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("local-log-no-usage.db");
        let session_path =
            agent_session::fixture_session_path(agent_session::AGENT_CLAUDE, temp.path()).unwrap();
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        std::fs::write(
            &session_path,
            "{\"type\":\"user\",\"message\":{\"content\":\"local prompt only\"}}\n",
        )
        .unwrap();

        let store = SqliteStore::open(&db).unwrap();
        let session_path_string = session_path.to_string_lossy().to_string();
        store
            .connection()
            .execute(
                "INSERT INTO audit_events (
                    id, timestamp_ms, audit_type, pid, comm, action, target, status, details_json
                 ) VALUES ('audit-1', 1000, 'file', 42, 'claude', 'write', ?1, 'observed', '{}')",
                [session_path_string.as_str()],
            )
            .unwrap();
        store
            .connection()
            .execute(
                "INSERT INTO token_usage (
                    id, timestamp_ms, model, input_tokens, output_tokens, total_tokens, source
                 ) VALUES ('token-1', 1200, 'ssl-model', 8, 5, 13, 'response_usage')",
                [],
            )
            .unwrap();

        let summary = sqlite_summary(&db);
        assert_eq!(summary.models, vec![("ssl-model".to_string(), 8, 5, 13, 1)]);
        assert_eq!(summary.prompt_chars.total, 0);
    }

    #[test]
    fn local_claude_summary_reads_active_message_usage() {
        let temp = tempfile::tempdir().unwrap();
        let path =
            agent_session::fixture_session_path(agent_session::AGENT_CLAUDE, temp.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let session = agent_native_sessions::parse_content_for_test(
            "claude",
            &path,
            std::time::UNIX_EPOCH,
            concat!(
                "{\"type\":\"assistant\",\"requestId\":\"req_1\",\"message\":{\"model\":\"claude-opus-4-6\",\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\"}],\"usage\":{\"input_tokens\":3,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":7,\"output_tokens\":11}}}\n",
                "{\"type\":\"assistant\",\"requestId\":\"req_1\",\"message\":{\"model\":\"claude-opus-4-6\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}],\"usage\":{\"input_tokens\":3,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":7,\"output_tokens\":11}}}\n",
            ),
        )
        .unwrap();
        let view = agent_native_sessions::materialized_view(&[session]);
        let summary = SessionSummary::from_view(&view).unwrap();
        assert_eq!(
            summary.models,
            vec![("claude-opus-4-6".to_string(), 3, 11, 26, 1)]
        );
        assert_eq!(summary.tool_calls.get("Bash"), Some(&1));
    }

    #[test]
    fn sqlite_summary_tracks_file_actions_outcomes_and_windows_directories() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("file-outcomes.db");
        let store = SqliteStore::open(&db).unwrap();
        for (id, action, target, status) in [
            ("f1", "create", r"C:\Users\dev\repo\a.txt", "success"),
            ("f2", "delete", r"C:\Users\dev\repo\locked.txt", "failure"),
            ("f3", "write", r"C:\top.txt", "unknown"),
            ("f4", "read", r"C:\Users\dev\repo\readme.md", "success"),
        ] {
            store
                .connection()
                .execute(
                    "INSERT INTO audit_events (
                        id, timestamp_ms, audit_type, pid, comm, action, target, status, details_json
                     ) VALUES (?1, 1000, 'file', 42, 'codex.exe', ?2, ?3, ?4, '{}')",
                    [id, action, target, status],
                )
                .unwrap();
        }

        let summary = sqlite_summary(&db);
        assert_eq!(summary.file_access.events, 4);
        assert_eq!(summary.file_access.actions.get("create"), Some(&1));
        assert_eq!(summary.file_access.actions.get("delete"), Some(&1));
        assert_eq!(summary.file_access.actions.get("write"), Some(&1));
        assert_eq!(summary.file_access.actions.get("read"), Some(&1));
        assert_eq!(summary.file_access.outcomes.get("success"), Some(&2));
        assert_eq!(summary.file_access.outcomes.get("failure"), Some(&1));
        assert_eq!(summary.file_access.outcomes.get("unknown"), Some(&1));
        assert_eq!(
            file_directory(r"C:\Users\dev\repo\a.txt"),
            r"C:\Users\dev\repo"
        );
        assert_eq!(file_directory(r"C:\top.txt"), r"C:\");
    }

    #[test]
    fn sqlite_summary_aggregates_windows_etw_process_file_and_network_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("windows-etw-roundtrip.db");
        let mut view = MaterializedView::new();
        view.add_sink(Box::new(SqliteStore::open(&db).unwrap()));

        for event in [
            Event::new_with_timestamp(
                1_000,
                "process".to_string(),
                200,
                "child.exe".to_string(),
                json!({
                    "event": "EXEC",
                    "pid": 200,
                    "ppid": 100,
                    "comm": "child.exe",
                    "filename": "child.exe",
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_010,
                "process".to_string(),
                200,
                "child.exe".to_string(),
                json!({
                    "event": "FILE_READ",
                    "action": "read",
                    "mutation": false,
                    "outcome": "success",
                    "path": r"C:\repo\readonly_probe.txt",
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_020,
                "process".to_string(),
                200,
                "child.exe".to_string(),
                json!({
                    "event": "FILE_CREATE",
                    "action": "create",
                    "mutation": true,
                    "outcome": "success",
                    "path": r"C:\repo\created.txt",
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_030,
                "process".to_string(),
                200,
                "child.exe".to_string(),
                json!({
                    "event": "FILE_WRITE",
                    "action": "write",
                    "mutation": true,
                    "outcome": "success",
                    "path": r"C:\repo\created.txt",
                    "size": 24,
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_040,
                "process".to_string(),
                200,
                "child.exe".to_string(),
                json!({
                    "event": "FILE_DELETE",
                    "action": "delete",
                    "mutation": true,
                    "outcome": "failure",
                    "nt_status": "0xC0000043",
                    "path": r"C:\repo\locked.txt",
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_050,
                "process".to_string(),
                200,
                "child.exe".to_string(),
                json!({
                    "event": "FILE_RENAME",
                    "action": "rename",
                    "mutation": true,
                    "outcome": "success",
                    "path": r"C:\repo\created.txt",
                    "target_path": r"C:\repo\renamed.txt",
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_060,
                "process".to_string(),
                200,
                "child.exe".to_string(),
                json!({
                    "event": "NET_CONNECT",
                    "pid": 200,
                    "comm": "child.exe",
                    "detail": "127.0.0.1:58175",
                    "protocol": "tcp",
                    "ip_version": 4,
                    "port": 58175,
                    "local_endpoint": "127.0.0.1:58176",
                    "peer_endpoint": "127.0.0.1:58175",
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_070,
                "process".to_string(),
                200,
                "child.exe".to_string(),
                json!({
                    "event": "NET_UDP_SEND",
                    "pid": 200,
                    "comm": "child.exe",
                    "detail": "127.0.0.1:59553",
                    "protocol": "udp",
                    "ip_version": 4,
                    "port": 59553,
                    "local_endpoint": "127.0.0.1:59554",
                    "peer_endpoint": "127.0.0.1:59553",
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_200,
                "process".to_string(),
                200,
                "child.exe".to_string(),
                json!({
                    "event": "EXIT",
                    "pid": 200,
                    "ppid": 100,
                    "comm": "child.exe",
                    "exit_code": 0,
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
        ] {
            view.ingest_event(&event).unwrap();
        }
        drop(view);

        let reopened = load_agentsight_view(Some(db.to_str().unwrap())).unwrap();
        let summary = SessionSummary::from_view(&reopened).unwrap();
        assert_eq!(summary.processes.get("child.exe"), Some(&1));
        assert_eq!(summary.process_exits.get("success"), Some(&1));
        assert_eq!(summary.file_access.events, 5);
        assert_eq!(summary.file_access.actions.get("read"), Some(&1));
        assert_eq!(summary.file_access.actions.get("create"), Some(&1));
        assert_eq!(summary.file_access.actions.get("write"), Some(&1));
        assert_eq!(summary.file_access.actions.get("delete"), Some(&1));
        assert_eq!(summary.file_access.actions.get("rename"), Some(&1));
        assert_eq!(summary.file_access.outcomes.get("success"), Some(&4));
        assert_eq!(summary.file_access.outcomes.get("failure"), Some(&1));
        assert_eq!(summary.network_events, 2);
        assert!(summary.endpoints.contains(&"127.0.0.1:58175(1)".to_string()));
        assert!(summary.endpoints.contains(&"127.0.0.1:59553(1)".to_string()));

        let net_rows = reopened.audit_rows(Some("network"), 10);
        assert_eq!(net_rows.len(), 2);
        let file_rows = reopened.audit_rows(Some("file"), 10);
        assert_eq!(file_rows.len(), 5);
    }

    #[test]
    fn sqlite_summary_prefers_http_network_targets_over_socket_audits_when_both_exist() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("network-priority.db");
        let mut view = MaterializedView::new();
        view.add_sink(Box::new(SqliteStore::open(&db).unwrap()));

        for event in [
            Event::new_with_timestamp(
                1_000,
                "http_parser".to_string(),
                42,
                "claude".to_string(),
                json!({
                    "tid": 7,
                    "message_type": "request",
                    "method": "POST",
                    "path": "/v1/messages",
                    "headers": {"host": "api.anthropic.com"}
                }),
            ),
            Event::new_with_timestamp(
                1_050,
                "process".to_string(),
                42,
                "claude".to_string(),
                json!({
                    "event": "NET_CONNECT",
                    "detail": "1.2.3.4:443"
                }),
            ),
        ] {
            view.ingest_event(&event).unwrap();
        }
        drop(view);

        let summary = sqlite_summary(&db);
        assert_eq!(summary.network_events, 1);
        assert_eq!(
            summary.endpoints,
            vec!["api.anthropic.com/v1/messages(1)".to_string()]
        );
    }
}
