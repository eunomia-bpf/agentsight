// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use futures::stream::StreamExt;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::oneshot;

use crate::analyzers::{Analyzer, ContentRedactor, MaterializingAnalyzer, RedactionMode};
use crate::event::Event;
use crate::runners::common::runner_error_from_event;
use crate::runners::{EventStream, RunnerError};
use crate::sinks::sqlite::SqliteStore;
#[cfg(any(target_os = "windows", test))]
use crate::view::MaterializedView;
use crate::view::SharedMaterializedView;

#[cfg(target_os = "windows")]
use crate::cmd_exec::default_session_db_path;
#[cfg(target_os = "windows")]
use crate::cmd_trace::{
    StartedWebServer, start_web_server_if_enabled, start_web_server_silent_if_enabled,
};
#[cfg(target_os = "windows")]
use crate::model::ResourceSampleRow;
#[cfg(target_os = "windows")]
use crate::output::{
    print_record_attach_shutdown, print_record_attribution_session, print_record_header,
    print_record_web_ui, separator_line,
};
#[cfg(target_os = "windows")]
use crate::runners::Runner;
#[cfg(target_os = "windows")]
use crate::sources::proc::{self as procfs, ProcSnapshot, process_cpu_percent};
#[cfg(target_os = "windows")]
use agentsight_capture_core::runners::{
    WindowsEtwProcessRunner, WindowsEtwSessionKind, current_process_token_is_elevated,
};

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const ETW_RECORD_STOP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DECODE_ERROR_SAMPLES: usize = 8;

#[cfg(target_os = "windows")]
const RESOURCE_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct WindowsRecordRequest {
    pub(crate) pid: Option<u32>,
    pub(crate) comm: Option<String>,
    pub(crate) binary_path: Option<String>,
    pub(crate) command: Vec<String>,
    pub(crate) db_path: Option<String>,
    pub(crate) server: bool,
    pub(crate) server_listen: String,
    pub(crate) server_port: u16,
    pub(crate) content_redaction: RedactionMode,
    pub(crate) quiet: bool,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ValidatedWindowsRecord {
    pub(crate) pid: u32,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn validate_windows_record_request(
    req: &WindowsRecordRequest,
) -> Result<ValidatedWindowsRecord, RunnerError> {
    if !req.command.is_empty() {
        if req.comm.is_some() || req.pid.is_some() {
            return Err(
                "record accepts either -- <command> or -c/--comm/-p/--pid, not both".into(),
            );
        }
        return Err(
            "Windows record is attach-only (`agentsight record -p <pid>`); launching `-- <command>` \
             from an elevated terminal is disabled so the target agent is never elevated. Start the \
             target in a normal terminal and attach with `agentsight record -p <pid>`."
                .into(),
        );
    }
    if req.comm.is_some() {
        return Err(
            "Windows ETW record requires an explicit target PID (`agentsight record -p <pid>`); \
             `-c/--comm` attach is not supported on Windows."
                .into(),
        );
    }
    if req.binary_path.is_some() {
        return Err(
            "--binary-path is only supported for Linux SSL uprobe capture; Windows ETW record \
             captures process, file, and network activity without TLS uprobes."
                .into(),
        );
    }
    match req.pid {
        None => {
            Err("Windows ETW record requires an explicit target PID (`agentsight record -p <pid>`)".into())
        }
        Some(0) => Err("Windows ETW record requires a nonzero target PID".into()),
        Some(pid) => Ok(ValidatedWindowsRecord { pid }),
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct WindowsRecordDiagnostics {
    pub(crate) decode_errors: u64,
    pub(crate) decode_error_samples: BTreeMap<String, u64>,
    pub(crate) queue_dropped_records: u64,
    pub(crate) network_queue_dropped_records: u64,
    pub(crate) file_queue_dropped_records: u64,
    pub(crate) callback_errors: u64,
    pub(crate) stop_errors: u64,
    pub(crate) etw_events_lost: u64,
    pub(crate) etw_log_buffers_lost: u64,
    pub(crate) etw_realtime_buffers_lost: u64,
    pub(crate) native_query_errors: u64,
    pub(crate) pending_evicted: u64,
    pub(crate) network_pending_evicted: u64,
    pub(crate) network_ambiguous_pid_dropped: u64,
    pub(crate) file_pending_evicted: u64,
    pub(crate) file_ambiguous_pid_dropped: u64,
    pub(crate) file_pending_irp_evicted: u64,
    pub(crate) file_path_cache_evicted: u64,
    pub(crate) provisional_terminates_capacity_dropped: u64,
    pub(crate) provisional_terminates_tracker_evicted: u64,
    pub(crate) tracker_evicted_instances: u64,
    pub(crate) tracker_evicted_ambiguous_parents: u64,
    pub(crate) tracker_evicted_members_without_exit: u64,
    pub(crate) queued_records_drained: u64,
    pub(crate) consumer_stopped: bool,
    pub(crate) consumer_stop_reason: Option<String>,
    pub(crate) unexpected_consumer_stop: bool,
    pub(crate) stop_requested: bool,
    pub(crate) drain_timed_out: bool,
}

impl WindowsRecordDiagnostics {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn observe(&mut self, event: &Event) {
        let counter = |name: &str| {
            event
                .data
                .get("capture")
                .and_then(|capture| capture.get(name))
                .or_else(|| event.data.get(name))
                .and_then(serde_json::Value::as_u64)
        };
        for (dst, name) in [
            (&mut self.queue_dropped_records, "queue_dropped_records"),
            (
                &mut self.network_queue_dropped_records,
                "network_queue_dropped_records",
            ),
            (
                &mut self.file_queue_dropped_records,
                "file_queue_dropped_records",
            ),
            (&mut self.callback_errors, "callback_errors"),
            (&mut self.stop_errors, "stop_errors"),
            (&mut self.etw_events_lost, "etw_events_lost"),
            (&mut self.etw_log_buffers_lost, "etw_log_buffers_lost"),
            (
                &mut self.etw_realtime_buffers_lost,
                "etw_realtime_buffers_lost",
            ),
            (&mut self.native_query_errors, "native_query_errors"),
            (&mut self.pending_evicted, "pending_evicted"),
            (&mut self.network_pending_evicted, "network_pending_evicted"),
            (
                &mut self.network_ambiguous_pid_dropped,
                "network_ambiguous_pid_dropped",
            ),
            (&mut self.file_pending_evicted, "file_pending_evicted"),
            (
                &mut self.file_ambiguous_pid_dropped,
                "file_ambiguous_pid_dropped",
            ),
            (
                &mut self.file_pending_irp_evicted,
                "file_pending_irp_evicted",
            ),
            (&mut self.file_path_cache_evicted, "file_path_cache_evicted"),
            (
                &mut self.provisional_terminates_capacity_dropped,
                "provisional_terminates_capacity_dropped",
            ),
            (
                &mut self.provisional_terminates_tracker_evicted,
                "provisional_terminates_tracker_evicted",
            ),
            (
                &mut self.tracker_evicted_instances,
                "tracker_evicted_instances",
            ),
            (
                &mut self.tracker_evicted_ambiguous_parents,
                "tracker_evicted_ambiguous_parents",
            ),
            (
                &mut self.tracker_evicted_members_without_exit,
                "tracker_evicted_members_without_exit",
            ),
        ] {
            if let Some(value) = counter(name) {
                *dst = (*dst).max(value);
            }
        }

        if event.source != "diagnostic" {
            return;
        }
        let diag_type = event.data.get("type").and_then(serde_json::Value::as_str);
        let diag_event = event.data.get("event").and_then(serde_json::Value::as_str);
        if diag_type == Some("runner_parse_error") || diag_event == Some("ETW_DECODE_ERROR") {
            self.decode_errors += 1;
            let key = format_decode_error_sample(&event.data);
            if self.decode_error_samples.contains_key(&key)
                || self.decode_error_samples.len() < MAX_DECODE_ERROR_SAMPLES
            {
                *self.decode_error_samples.entry(key).or_default() += 1;
            }
        }
        if diag_type == Some("runner_consumer_stopped") || diag_event == Some("ETW_CONSUMER_STOPPED")
        {
            self.consumer_stopped = true;
            let stop_requested = event
                .data
                .get("stop_requested")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            self.stop_requested |= stop_requested;
            self.queued_records_drained += event
                .data
                .get("queued_records_drained")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let reason = event
                .data
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("consumer_stopped")
                .to_string();
            if !stop_requested {
                self.unexpected_consumer_stop = true;
            }
            self.consumer_stop_reason = Some(reason);
        }
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn issue_summary(&self) -> Option<String> {
        let mut issues = Vec::new();
        if self.decode_errors > 0 {
            if self.decode_error_samples.is_empty() {
                issues.push(format!("decode errors: {}", self.decode_errors));
            } else {
                let samples = self
                    .decode_error_samples
                    .iter()
                    .map(|(key, count)| format!("{key}({count})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                issues.push(format!("decode errors: {} [{}]", self.decode_errors, samples));
            }
        }
        for (label, value) in [
            ("queue drops", self.queue_dropped_records),
            ("network queue drops", self.network_queue_dropped_records),
            ("file queue drops", self.file_queue_dropped_records),
            ("callback errors", self.callback_errors),
            ("stop errors", self.stop_errors),
            ("ETW events lost", self.etw_events_lost),
            ("ETW log buffers lost", self.etw_log_buffers_lost),
            ("ETW realtime buffers lost", self.etw_realtime_buffers_lost),
            ("native query errors", self.native_query_errors),
            ("pending records evicted", self.pending_evicted),
            ("network pending evicted", self.network_pending_evicted),
            (
                "network ambiguous PID drops",
                self.network_ambiguous_pid_dropped,
            ),
            ("file pending evicted", self.file_pending_evicted),
            ("file ambiguous PID drops", self.file_ambiguous_pid_dropped),
            ("file pending IRPs evicted", self.file_pending_irp_evicted),
            ("file path cache evicted", self.file_path_cache_evicted),
            (
                "provisional exit capacity drops",
                self.provisional_terminates_capacity_dropped,
            ),
            (
                "provisional exits tracker evicted",
                self.provisional_terminates_tracker_evicted,
            ),
            ("tracker instances evicted", self.tracker_evicted_instances),
            (
                "tracker ambiguous parents evicted",
                self.tracker_evicted_ambiguous_parents,
            ),
            (
                "tracker members evicted without exit",
                self.tracker_evicted_members_without_exit,
            ),
        ] {
            if value > 0 {
                issues.push(format!("{label}: {value}"));
            }
        }
        if self.unexpected_consumer_stop {
            let reason = self
                .consumer_stop_reason
                .as_deref()
                .unwrap_or("consumer_stopped");
            issues.push(format!("consumer stopped unexpectedly ({reason})"));
        }
        if self.drain_timed_out {
            issues.push("drain timed out".to_string());
        }
        if issues.is_empty() {
            None
        } else {
            Some(issues.join(", "))
        }
    }

    #[cfg(test)]
    pub(crate) fn has_issues(&self) -> bool {
        self.issue_summary().is_some()
    }
}

fn format_decode_error_sample(data: &serde_json::Value) -> String {
    let provider = data
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let reason = data
        .get("reason")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let opcode = data
        .get("opcode")
        .and_then(serde_json::Value::as_u64)
        .map_or_else(|| "?".to_string(), |v| v.to_string());
    let version = data
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .map_or_else(|| "?".to_string(), |v| v.to_string());
    let payload_len = data
        .get("payload_len")
        .and_then(serde_json::Value::as_u64)
        .map_or_else(|| "?".to_string(), |v| v.to_string());
    format!("{provider}:{reason}:op={opcode}:v={version}:len={payload_len}")
}

async fn wait_optional_cancel(cancel: &mut Option<oneshot::Receiver<()>>) {
    match cancel {
        Some(rx) => {
            let _ = rx.await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_optional_shutdown(
    listen_global_shutdown: bool,
    shutdown_notified: Pin<&mut tokio::sync::futures::Notified<'_>>,
) {
    if listen_global_shutdown {
        shutdown_notified.await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(target_os = "windows")]
fn emit_shutdown_drain_notice() {
    print_record_attach_shutdown();
}

#[cfg(not(target_os = "windows"))]
fn emit_shutdown_drain_notice() {}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) async fn drive_windows_record_stream(
    stream: &mut EventStream,
    stop_signal: &Arc<AtomicBool>,
    mut cancel: Option<oneshot::Receiver<()>>,
    listen_global_shutdown: bool,
    drain_timeout: Duration,
    print_shutdown_notice: bool,
) -> Result<WindowsRecordDiagnostics, RunnerError> {
    let mut diagnostics = WindowsRecordDiagnostics::default();
    let shutdown = crate::shutdown_notify();
    let mut shutdown_notified = Box::pin(shutdown.notified());
    shutdown_notified.as_mut().enable();

    let mut stop_triggered = listen_global_shutdown && crate::shutdown_requested();
    if !stop_triggered {
        loop {
            tokio::select! {
                maybe_event = stream.next() => {
                    match maybe_event {
                        Some(event) => {
                            if let Some(error) = runner_error_from_event(&event) {
                                stop_signal.store(true, Ordering::Release);
                                return Err(error);
                            }
                            diagnostics.observe(&event);
                        }
                        None => return Ok(diagnostics),
                    }
                }
                _ = wait_optional_cancel(&mut cancel) => {
                    stop_triggered = true;
                    break;
                }
                _ = wait_optional_shutdown(listen_global_shutdown, shutdown_notified.as_mut()) => {
                    stop_triggered = true;
                    break;
                }
            }
        }
    }

    if stop_triggered {
        if print_shutdown_notice {
            emit_shutdown_drain_notice();
        }
        stop_signal.store(true, Ordering::Release);
        let deadline = tokio::time::sleep(drain_timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                maybe_event = stream.next() => {
                    match maybe_event {
                        Some(event) => {
                            if let Some(error) = runner_error_from_event(&event) {
                                return Err(error);
                            }
                            diagnostics.observe(&event);
                        }
                        None => break,
                    }
                }
                _ = &mut deadline => {
                    diagnostics.drain_timed_out = true;
                    break;
                }
            }
        }
    }

    Ok(diagnostics)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) async fn build_record_processing_stream(
    source_stream: EventStream,
    redaction_mode: RedactionMode,
    view: SharedMaterializedView,
    store: SqliteStore,
) -> Result<EventStream, RunnerError> {
    let mut stream = if redaction_mode != RedactionMode::Disabled {
        let mut redactor = ContentRedactor::with_mode(redaction_mode);
        redactor
            .process(source_stream)
            .await
            .map_err(|error| RunnerError::from(format!("ContentRedactor error: {error}")))?
    } else {
        source_stream
    };
    let mut materializer =
        MaterializingAnalyzer::with_view(view).add_view_sink(Box::new(store));
    stream = materializer
        .process(stream)
        .await
        .map_err(|error| RunnerError::from(format!("MaterializingAnalyzer error: {error}")))?;
    Ok(stream)
}

#[cfg(target_os = "windows")]
struct PreparedWindowsRecord {
    pid: u32,
    start_identity: u64,
    db_path: String,
    server_url: Option<String>,
    server_handle: Option<StartedWebServer>,
    live_view: SharedMaterializedView,
    stream: EventStream,
    stop_signal: Arc<AtomicBool>,
}

#[cfg(target_os = "windows")]
fn abort_attached_capture(stop_signal: &Arc<AtomicBool>, stream: EventStream) {
    stop_signal.store(true, Ordering::Release);
    drop(stream);
}

#[cfg(target_os = "windows")]
async fn start_verified_etw_attach(
    pid: u32,
) -> Result<(EventStream, Arc<AtomicBool>, u64), RunnerError> {
    match current_process_token_is_elevated() {
        Ok(true) => {}
        Ok(false) => {
            return Err(
                "Windows ETW record requires an elevated administrator terminal; start the target \
                 agent in a normal terminal and attach with `agentsight record -p <pid>` from an \
                 elevated terminal."
                    .into(),
            );
        }
        Err(error) => {
            return Err(RunnerError::from(format!(
                "Windows ETW record could not verify the current process token elevation ({error})"
            )));
        }
    }

    let before_identity = procfs::process_start_identity(pid).ok_or_else(|| {
        RunnerError::from(format!(
            "target PID {pid} is not running or its creation identity cannot be queried"
        ))
    })?;

    let stop_signal = Arc::new(AtomicBool::new(false));
    let mut runner = WindowsEtwProcessRunner::new(pid)
        .with_session_kind(WindowsEtwSessionKind::Record)
        .with_file_io(true)
        .with_network(true)
        .with_stop_signal(Arc::clone(&stop_signal));
    let stream = runner.run().await?;

    if procfs::process_start_identity(pid) != Some(before_identity) {
        abort_attached_capture(&stop_signal, stream);
        return Err(RunnerError::from(format!(
            "target PID {pid} exited or was reused while Windows ETW capture started; aborting \
             without creating a recording"
        )));
    }

    Ok((stream, stop_signal, before_identity))
}

#[cfg(target_os = "windows")]
async fn prepare_windows_record_session(
    req: &WindowsRecordRequest,
) -> Result<PreparedWindowsRecord, RunnerError> {
    let validated = validate_windows_record_request(req)?;
    let (etw_stream, stop_signal, start_identity) = start_verified_etw_attach(validated.pid).await?;

    let db_path = match req.db_path.clone() {
        Some(path) => path,
        None => match default_session_db_path() {
            Ok(path) => path,
            Err(error) => {
                abort_attached_capture(&stop_signal, etw_stream);
                return Err(error);
            }
        },
    };
    let store = match SqliteStore::open(&db_path) {
        Ok(store) => store,
        Err(error) => {
            abort_attached_capture(&stop_signal, etw_stream);
            return Err(RunnerError::from(format!(
                "failed to open SQLite database '{db_path}': {error}"
            )));
        }
    };

    let live_view = MaterializedView::shared_bounded();
    let stream = match build_record_processing_stream(
        etw_stream,
        req.content_redaction,
        live_view.clone(),
        store,
    )
    .await
    {
        Ok(stream) => stream,
        Err(error) => {
            stop_signal.store(true, Ordering::Release);
            return Err(error);
        }
    };

    let server_handle = if req.quiet {
        start_web_server_silent_if_enabled(
            req.server,
            &req.server_listen,
            req.server_port,
            live_view.clone(),
            None,
        )
        .await
    } else {
        start_web_server_if_enabled(
            req.server,
            &req.server_listen,
            req.server_port,
            live_view.clone(),
            None,
        )
        .await
    };
    let server_handle = match server_handle {
        Ok(handle) => handle,
        Err(error) => {
            abort_attached_capture(&stop_signal, stream);
            return Err(RunnerError::from(format!("Failed to start server: {error}")));
        }
    };
    let server_url = server_handle.as_ref().map(|server| server.url.clone());

    Ok(PreparedWindowsRecord {
        pid: validated.pid,
        start_identity,
        db_path,
        server_url,
        server_handle,
        live_view,
        stream,
        stop_signal,
    })
}

#[cfg(target_os = "windows")]
fn current_unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(target_os = "windows")]
fn collect_windows_resource_sample(
    pid: u32,
    start_identity: u64,
    previous: Option<&ProcSnapshot>,
) -> Option<(ProcSnapshot, ResourceSampleRow)> {
    if procfs::process_start_identity(pid) != Some(start_identity) {
        return None;
    }
    let snapshot = ProcSnapshot::collect().ok()?;
    if procfs::process_start_identity(pid) != Some(start_identity) {
        return None;
    }
    let root = snapshot.procs.get(&pid)?;
    let family = snapshot.process_family(pid);
    if family.is_empty() {
        return None;
    }
    let mut cpu_percent = 0.0f64;
    let mut rss_mb = 0u64;
    for member_pid in family {
        let Some(info) = snapshot.procs.get(&member_pid) else {
            continue;
        };
        cpu_percent += process_cpu_percent(info, previous, &snapshot);
        rss_mb += info.rss_mb;
    }
    let sample = ResourceSampleRow {
        timestamp_ms: current_unix_millis(),
        pid: Some(pid),
        comm: Some(root.comm.clone()),
        cpu_percent: Some(cpu_percent),
        rss_mb: Some(rss_mb as i64),
    };
    Some((snapshot, sample))
}

#[cfg(target_os = "windows")]
fn spawn_windows_resource_sampler(
    pid: u32,
    start_identity: u64,
    live_view: SharedMaterializedView,
    stop_sampler: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(RESOURCE_SAMPLE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut previous: Option<ProcSnapshot> = None;

        loop {
            interval.tick().await;
            if stop_sampler.load(Ordering::Acquire) {
                break;
            }
            let prev_for_blocking = previous.take();
            let collected = tokio::task::spawn_blocking(move || {
                collect_windows_resource_sample(pid, start_identity, prev_for_blocking.as_ref())
            })
            .await;
            let Ok(Some((snapshot, sample))) = collected else {
                break;
            };
            if stop_sampler.load(Ordering::Acquire) {
                break;
            }
            if let Ok(mut guard) = live_view.lock()
                && let Err(error) = guard.emit_resource_sample(sample)
            {
                log::warn!("Windows resource sampler failed to persist sample: {error}");
            }
            previous = Some(snapshot);
        }
    })
}

#[cfg(target_os = "windows")]
async fn finish_windows_record(
    mut prepared: PreparedWindowsRecord,
    cancel: Option<oneshot::Receiver<()>>,
    listen_global_shutdown: bool,
    print_shutdown_notice: bool,
) -> Result<(String, WindowsRecordDiagnostics), RunnerError> {
    let sampler_stop = Arc::new(AtomicBool::new(false));
    let sampler_handle = spawn_windows_resource_sampler(
        prepared.pid,
        prepared.start_identity,
        prepared.live_view.clone(),
        Arc::clone(&sampler_stop),
    );

    let drive_result = drive_windows_record_stream(
        &mut prepared.stream,
        &prepared.stop_signal,
        cancel,
        listen_global_shutdown,
        ETW_RECORD_STOP_TIMEOUT,
        print_shutdown_notice,
    )
    .await;

    sampler_stop.store(true, Ordering::Release);
    sampler_handle.abort();
    let _ = sampler_handle.await;

    // Ensure ETW stops and SQLite WAL closes before callers reopen the DB read-only.
    let PreparedWindowsRecord {
        db_path,
        server_handle,
        live_view,
        stream,
        stop_signal,
        ..
    } = prepared;
    stop_signal.store(true, Ordering::Release);
    drop(stream);
    drop(server_handle);
    drop(live_view);

    let diagnostics = drive_result?;
    Ok((db_path, diagnostics))
}

#[cfg(target_os = "windows")]
pub(crate) async fn run_windows_record(
    req: WindowsRecordRequest,
) -> Result<Option<String>, RunnerError> {
    print_record_header();
    let prepared = prepare_windows_record_session(&req).await?;
    print_record_attribution_session(prepared.pid);
    if let Some(url) = prepared.server_url.as_deref() {
        print_record_web_ui(url);
    }
    println!(
        "✓ Windows ETW process, file, and network capture ready for PID {}; command lines are \
         omitted; TLS/stdio capture is not active on Windows",
        prepared.pid
    );
    println!("✓ Recording DB: {}", prepared.db_path);
    println!("Press Ctrl+C to stop\n{}", separator_line());
    let _ = std::io::Write::flush(&mut std::io::stdout());

    let (db_path, diagnostics) = finish_windows_record(prepared, None, true, true).await?;
    if let Some(summary) = diagnostics.issue_summary() {
        eprintln!("⚠ Windows ETW capture diagnostics: {summary}");
    }
    Ok(Some(db_path))
}

#[cfg(target_os = "windows")]
pub(crate) async fn run_windows_record_silent_until_cancel<F>(
    req: WindowsRecordRequest,
    cancel: oneshot::Receiver<()>,
    on_ready: F,
) -> Result<(Option<String>, WindowsRecordDiagnostics), RunnerError>
where
    F: FnOnce(Option<String>) + Send,
{
    let prepared = prepare_windows_record_session(&req).await?;
    let server_url = prepared.server_url.clone();
    on_ready(server_url.clone());

    let (_db_path, diagnostics) =
        finish_windows_record(prepared, Some(cancel), true, false).await?;
    Ok((server_url, diagnostics))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_db::load_agentsight_view;
    use crate::output::SessionSummary;
    use serde_json::json;
    use std::task::{Context, Poll};

    fn base_request() -> WindowsRecordRequest {
        WindowsRecordRequest {
            pid: Some(4242),
            comm: None,
            binary_path: None,
            command: Vec::new(),
            db_path: None,
            server: false,
            server_listen: "127.0.0.1".to_string(),
            server_port: 7395,
            content_redaction: RedactionMode::Preview,
            quiet: false,
        }
    }

    #[test]
    fn validate_windows_record_rejects_command_launch_comm_binary_path_and_zero_pid() {
        let mut launch = base_request();
        launch.pid = None;
        launch.command = vec!["claude".to_string()];
        let err = validate_windows_record_request(&launch).unwrap_err().to_string();
        assert!(err.contains("attach-only"));
        assert!(err.contains("never elevated"));

        let mut both = base_request();
        both.command = vec!["claude".to_string()];
        let err = validate_windows_record_request(&both).unwrap_err().to_string();
        assert!(err.contains("not both"));

        let mut comm = base_request();
        comm.pid = None;
        comm.comm = Some("claude".to_string());
        let err = validate_windows_record_request(&comm).unwrap_err().to_string();
        assert!(err.contains("-c/--comm"));

        let mut bin = base_request();
        bin.binary_path = Some(r"C:\bin\node.exe".to_string());
        let err = validate_windows_record_request(&bin).unwrap_err().to_string();
        assert!(err.contains("--binary-path"));

        let mut missing = base_request();
        missing.pid = None;
        let err = validate_windows_record_request(&missing).unwrap_err().to_string();
        assert!(err.contains("explicit target PID"));

        let mut zero = base_request();
        zero.pid = Some(0);
        let err = validate_windows_record_request(&zero).unwrap_err().to_string();
        assert!(err.contains("nonzero target PID"));
    }

    #[test]
    fn validate_windows_record_accepts_attach_pid() {
        let validated = validate_windows_record_request(&base_request()).unwrap();
        assert_eq!(validated.pid, 4242);
    }

    #[test]
    fn diagnostics_surface_etw_loss_and_unexpected_consumer_stop() {
        let mut diag = WindowsRecordDiagnostics::default();
        assert!(!diag.has_issues());

        diag.observe(&Event::new(
            "process".to_string(),
            42,
            "child.exe".to_string(),
            json!({
                "event": "EXEC",
                "capture": {
                    "file_queue_dropped_records": 3,
                    "etw_events_lost": 2,
                    "tracker_evicted_instances": 1
                }
            }),
        ));
        diag.observe(&Event::new(
            "diagnostic".to_string(),
            42,
            "windows_etw".to_string(),
            json!({
                "type": "runner_parse_error",
                "event": "ETW_DECODE_ERROR",
                "reason": "decode_file_payload_failed",
                "provider": "FileIo",
                "opcode": 68,
                "version": 3,
                "payload_len": 3
            }),
        ));
        diag.observe(&Event::new(
            "diagnostic".to_string(),
            42,
            "windows_etw".to_string(),
            json!({
                "type": "runner_consumer_stopped",
                "event": "ETW_CONSUMER_STOPPED",
                "reason": "process_trace_exited",
                "stop_requested": false,
                "queued_records_drained": 9
            }),
        ));

        let summary = diag.issue_summary().expect("expected diagnostics");
        assert!(summary.contains("decode errors: 1 [FileIo:decode_file_payload_failed:op=68:v=3:len=3(1)]"));
        assert!(summary.contains("file queue drops: 3"));
        assert!(summary.contains("ETW events lost: 2"));
        assert!(summary.contains("tracker instances evicted: 1"));
        assert!(summary.contains("consumer stopped unexpectedly (process_trace_exited)"));
        assert_eq!(diag.queued_records_drained, 9);
        assert!(diag.consumer_stopped);
        assert!(!diag.stop_requested);
    }

    struct StopAwareMockStream {
        initial: Vec<Event>,
        tail: Vec<Event>,
        stop_signal: Arc<AtomicBool>,
        phase: usize,
    }

    impl futures::Stream for StopAwareMockStream {
        type Item = Event;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if self.phase == 0 {
                if !self.initial.is_empty() {
                    return Poll::Ready(Some(self.initial.remove(0)));
                }
                self.phase = 1;
            }
            if !self.stop_signal.load(Ordering::Acquire) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if !self.tail.is_empty() {
                return Poll::Ready(Some(self.tail.remove(0)));
            }
            Poll::Ready(None)
        }
    }

    #[tokio::test]
    async fn drive_stream_cancel_sets_stop_signal_drains_tail_events_and_persists_to_sqlite() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("windows-cancel-drain.db");
        let stop_signal = Arc::new(AtomicBool::new(false));

        let initial = vec![
            Event::new_with_timestamp(
                1_000,
                "process".to_string(),
                200,
                "worker.exe".to_string(),
                json!({
                    "event": "EXEC",
                    "pid": 200,
                    "ppid": 100,
                    "comm": "worker.exe",
                    "filename": "worker.exe",
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_050,
                "process".to_string(),
                200,
                "worker.exe".to_string(),
                json!({
                    "event": "NET_CONNECT",
                    "pid": 200,
                    "comm": "worker.exe",
                    "detail": "127.0.0.1:4444",
                    "protocol": "tcp",
                    "ip_version": 4,
                    "port": 4444,
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
        ];
        let tail = vec![
            Event::new_with_timestamp(
                1_100,
                "process".to_string(),
                200,
                "worker.exe".to_string(),
                json!({
                    "event": "FILE_WRITE",
                    "action": "write",
                    "mutation": true,
                    "outcome": "unknown",
                    "path": r"C:\repo\flushed.txt",
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_200,
                "process".to_string(),
                200,
                "worker.exe".to_string(),
                json!({
                    "event": "EXIT",
                    "pid": 200,
                    "ppid": 100,
                    "comm": "worker.exe",
                    "exit_code": 0,
                    "process_instance_id": 1,
                    "capture_root_pid": 100
                }),
            ),
            Event::new_with_timestamp(
                1_210,
                "diagnostic".to_string(),
                100,
                "windows_etw".to_string(),
                json!({
                    "type": "runner_consumer_stopped",
                    "event": "ETW_CONSUMER_STOPPED",
                    "reason": "stop_requested",
                    "stop_requested": true,
                    "queued_records_drained": 2
                }),
            ),
        ];

        let mock_stream: EventStream = Box::pin(StopAwareMockStream {
            initial,
            tail,
            stop_signal: Arc::clone(&stop_signal),
            phase: 0,
        });
        let live_view = MaterializedView::shared_bounded();
        let store = SqliteStore::open(&db_path).unwrap();
        let mut processing = build_record_processing_stream(
            mock_stream,
            RedactionMode::Preview,
            live_view.clone(),
            store,
        )
        .await
        .unwrap();

        let (cancel_tx, cancel_rx) = oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = cancel_tx.send(());
        });

        let diagnostics = drive_windows_record_stream(
            &mut processing,
            &stop_signal,
            Some(cancel_rx),
            false,
            Duration::from_secs(2),
            false,
        )
        .await
        .unwrap();

        drop(processing);
        drop(live_view);

        assert!(stop_signal.load(Ordering::Acquire));
        assert!(diagnostics.consumer_stopped);
        assert!(diagnostics.stop_requested);
        assert!(!diagnostics.drain_timed_out);
        assert!(!diagnostics.has_issues());
        assert_eq!(diagnostics.queued_records_drained, 2);

        let reopened = load_agentsight_view(Some(db_path.to_str().unwrap())).unwrap();
        let summary = SessionSummary::from_view(&reopened).unwrap();
        assert_eq!(summary.processes.get("worker.exe"), Some(&1));
        assert_eq!(summary.process_exits.get("success"), Some(&1));
        assert_eq!(summary.file_access.events, 1);
        assert_eq!(summary.file_access.outcomes.get("unknown"), Some(&1));
        assert_eq!(summary.network_events, 1);
        assert_eq!(summary.endpoints, vec!["127.0.0.1:4444(1)".to_string()]);
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "helper entry invoked by windows_etw_record_round_trip_smoke"]
    fn windows_record_smoke_helper() {
        use std::fs::{self, File, OpenOptions};
        use std::io::Write;
        use std::net::{TcpListener, TcpStream, UdpSocket};
        use std::os::windows::fs::OpenOptionsExt;

        let Ok(role) = std::env::var("AGENTSIGHT_WINDOWS_RECORD_SMOKE_ROLE") else {
            return;
        };
        let work_dir = std::path::PathBuf::from(
            std::env::var("AGENTSIGHT_WINDOWS_RECORD_SMOKE_DIR").expect("work dir"),
        );

        match role.as_str() {
            "root" => {
                let ready_file = std::path::PathBuf::from(
                    std::env::var("AGENTSIGHT_WINDOWS_RECORD_SMOKE_READY").expect("ready file"),
                );
                let done_file = std::path::PathBuf::from(
                    std::env::var("AGENTSIGHT_WINDOWS_RECORD_SMOKE_DONE").expect("done file"),
                );
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !ready_file.exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                assert!(ready_file.exists(), "timed out waiting for recorder ready");

                let exe = std::env::current_exe().expect("current_exe");
                let mut child = std::process::Command::new(exe)
                    .args([
                        "--exact",
                        "cmd_record_windows::tests::windows_record_smoke_helper",
                        "--ignored",
                    ])
                    .env("AGENTSIGHT_WINDOWS_RECORD_SMOKE_ROLE", "child")
                    .env("AGENTSIGHT_WINDOWS_RECORD_SMOKE_DIR", &work_dir)
                    .spawn()
                    .expect("spawn child workload");
                let status = child.wait().expect("wait child workload");
                assert!(status.success(), "child workload failed: {status}");

                std::thread::sleep(Duration::from_millis(600));
                fs::write(&done_file, b"done").expect("write done marker");
                std::thread::sleep(Duration::from_millis(400));
            }
            "child" => {
                let listener = TcpListener::bind("127.0.0.1:0").expect("tcp bind");
                let addr = listener.local_addr().expect("tcp addr");
                let accept_thread = std::thread::spawn(move || {
                    let _ = listener.accept();
                });
                let stream = TcpStream::connect(addr).expect("tcp connect");
                drop(stream);
                let _ = accept_thread.join();

                let udp_sink = UdpSocket::bind("127.0.0.1:0").expect("udp sink");
                let udp_sender = UdpSocket::bind("127.0.0.1:0").expect("udp sender");
                let _ = udp_sender
                    .send_to(b"agentsight-record-smoke", udp_sink.local_addr().unwrap())
                    .expect("udp send");

                let probe = work_dir.join("readonly_probe.txt");
                let _ = fs::read(&probe).expect("read readonly_probe.txt");

                let created = work_dir.join("created.txt");
                {
                    let mut file = File::create(&created).expect("create file");
                    file.write_all(b"agentsight-record-smoke\n").expect("write");
                    file.flush().expect("flush");
                }

                let locked = work_dir.join("locked.txt");
                fs::write(&locked, b"locked").expect("write locked");
                let lock_handle = OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(&locked)
                    .expect("open exclusive");
                assert!(fs::remove_file(&locked).is_err());
                drop(lock_handle);
                let _ = fs::remove_file(&locked);

                let renamed = work_dir.join("renamed.txt");
                fs::rename(&created, &renamed).expect("rename file");
                fs::remove_file(&renamed).expect("delete renamed file");
                std::thread::sleep(Duration::from_millis(300));
            }
            other => panic!("unknown smoke role: {other}"),
        }
    }

    #[cfg(target_os = "windows")]
    static ELEVATED_ETW_TEST_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
        std::sync::OnceLock::new();

    #[cfg(target_os = "windows")]
    async fn lock_elevated_etw_test() -> tokio::sync::MutexGuard<'static, ()> {
        ELEVATED_ETW_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    }

    #[cfg(target_os = "windows")]
    fn is_etw_session_active(session_kind: WindowsEtwSessionKind) -> bool {
        std::process::Command::new("logman")
            .args(["query", session_kind.session_name(), "-ets"])
            .output()
            .expect("invoke logman query -ets")
            .status
            .success()
    }

    #[cfg(target_os = "windows")]
    fn assert_etw_session_stopped(session_kind: WindowsEtwSessionKind) {
        let output = std::process::Command::new("logman")
            .args(["query", session_kind.session_name(), "-ets"])
            .output()
            .expect("invoke logman query -ets");
        assert!(
            !output.status.success(),
            "ETW session {:?} remained active after stop: {}",
            session_kind.session_name(),
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[cfg(target_os = "windows")]
    fn spawn_smoke_helper_and_watcher(
        work_dir: &std::path::Path,
        ready_file: &std::path::Path,
        done_file: &std::path::Path,
    ) -> (
        std::process::Child,
        oneshot::Receiver<()>,
        tokio::task::JoinHandle<()>,
    ) {
        std::fs::write(
            work_dir.join("readonly_probe.txt"),
            b"agentsight-record-readonly",
        )
        .expect("seed readonly probe");

        let exe = std::env::current_exe().expect("current_exe");
        let target = std::process::Command::new(exe)
            .args([
                "--exact",
                "cmd_record_windows::tests::windows_record_smoke_helper",
                "--ignored",
            ])
            .env("AGENTSIGHT_WINDOWS_RECORD_SMOKE_ROLE", "root")
            .env("AGENTSIGHT_WINDOWS_RECORD_SMOKE_DIR", work_dir)
            .env("AGENTSIGHT_WINDOWS_RECORD_SMOKE_READY", ready_file)
            .env("AGENTSIGHT_WINDOWS_RECORD_SMOKE_DONE", done_file)
            .spawn()
            .expect("spawn root target");

        let (cancel_tx, cancel_rx) = oneshot::channel();
        let done_watch = done_file.to_path_buf();
        let watcher = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            while !done_watch.exists() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let _ = cancel_tx.send(());
        });
        (target, cancel_rx, watcher)
    }

    #[cfg(target_os = "windows")]
    fn verify_recorded_smoke_db(
        db_path: &std::path::Path,
        diagnostics: &WindowsRecordDiagnostics,
        label: &str,
    ) {
        let reopened = load_agentsight_view(Some(db_path.to_str().unwrap())).unwrap();
        let summary = SessionSummary::from_view(&reopened).unwrap();
        println!(
            "{label} processes={:?} exits={:?} file_events={} file_actions={:?} file_outcomes={:?} net_events={} endpoints={:?} issues={:?}",
            summary.processes,
            summary.process_exits,
            summary.file_access.events,
            summary.file_access.actions,
            summary.file_access.outcomes,
            summary.network_events,
            summary.endpoints,
            diagnostics.issue_summary()
        );
        assert!(
            !diagnostics.has_issues(),
            "unexpected capture diagnostics: {:?}",
            diagnostics.issue_summary()
        );
        assert!(diagnostics.consumer_stopped);
        assert!(!diagnostics.drain_timed_out);
        assert!(
            !summary.processes.is_empty(),
            "expected recorded child EXECs, got {:?}",
            summary.processes
        );
        assert!(summary.process_exits.get("success").copied().unwrap_or(0) >= 1);
        assert!(summary.file_access.events >= 4);
        assert!(summary.file_access.actions.contains_key("create"));
        assert!(summary.file_access.actions.contains_key("write"));
        assert!(summary.file_access.actions.contains_key("rename"));
        assert!(summary.file_access.actions.contains_key("delete"));
        assert_eq!(
            summary.file_access.actions.get("supersede").copied().unwrap_or(0),
            0,
            "unexpected false supersede actions in {:?}",
            summary.file_access.actions
        );
        assert!(summary.file_access.outcomes.get("failure").copied().unwrap_or(0) >= 1);
        assert!(summary.network_events >= 2);

        let file_audits = reopened.audit_rows(Some("file"), 500);
        assert!(
            file_audits.iter().any(|row| {
                row.action.as_deref() == Some("rename")
                    && row.summary.as_deref().is_some_and(|summary| {
                        summary.contains(" -> ") && summary.contains("renamed.txt (success)")
                    })
            }),
            "expected canonical rename audit summary with -> target_path in {:?}",
            file_audits
                .iter()
                .filter(|row| row.action.as_deref() == Some("rename"))
                .map(|row| row.summary.as_deref())
                .collect::<Vec<_>>()
        );
        assert!(
            !file_audits.iter().any(|row| {
                row.target
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().ends_with("readonly_probe.txt"))
                    && row.details.get("mutation").and_then(serde_json::Value::as_bool)
                        == Some(true)
            }),
            "readonly_probe.txt must never be marked as a mutation"
        );
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[ignore = "requires an elevated Windows terminal for ETW capture"]
    async fn windows_etw_record_round_trip_smoke() {
        let _guard = lock_elevated_etw_test().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let ready_file = temp.path().join("ready.flag");
        let done_file = temp.path().join("done.flag");
        let db_path = temp.path().join("smoke-record.db");

        let (mut target, cancel_rx, watcher) =
            spawn_smoke_helper_and_watcher(temp.path(), &ready_file, &done_file);
        let root_pid = target.id();

        let ready_for_cb = ready_file.clone();
        let req = WindowsRecordRequest {
            pid: Some(root_pid),
            comm: None,
            binary_path: None,
            command: Vec::new(),
            db_path: Some(db_path.to_string_lossy().to_string()),
            server: false,
            server_listen: "127.0.0.1".to_string(),
            server_port: 7395,
            content_redaction: RedactionMode::Preview,
            quiet: true,
        };
        let result = run_windows_record_silent_until_cancel(req, cancel_rx, move |_| {
            std::fs::write(&ready_for_cb, b"ready").expect("write ready marker");
        })
        .await;
        let _ = target.wait();
        let _ = watcher.await;

        assert_etw_session_stopped(WindowsEtwSessionKind::Record);
        let (_, diagnostics) = result.expect("elevated Windows ETW record smoke failed");
        verify_recorded_smoke_db(&db_path, &diagnostics, "SMOKE RECORD");
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[ignore = "requires an elevated Windows terminal for ETW capture"]
    async fn windows_etw_live_and_record_coexist_smoke() {
        let _guard = lock_elevated_etw_test().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let ready_file = temp.path().join("ready.flag");
        let done_file = temp.path().join("done.flag");
        let db_path = temp.path().join("coexist-record.db");

        let (mut target, cancel_rx, watcher) =
            spawn_smoke_helper_and_watcher(temp.path(), &ready_file, &done_file);
        let root_pid = target.id();

        let live_stop = Arc::new(AtomicBool::new(false));
        let mut live_runner = WindowsEtwProcessRunner::new(root_pid)
            .with_session_kind(WindowsEtwSessionKind::Live)
            .with_network(true)
            .with_file_io(true)
            .with_stop_signal(Arc::clone(&live_stop));
        let mut live_stream = live_runner.run().await.expect("start Live ETW runner");
        let live_task = tokio::spawn(async move {
            let mut live_diag = WindowsRecordDiagnostics::default();
            let mut non_diag_events = 0_u64;
            while let Some(event) = live_stream.next().await {
                if let Some(error) = runner_error_from_event(&event) {
                    return Err::<(u64, WindowsRecordDiagnostics), RunnerError>(error);
                }
                if event.source != "diagnostic" {
                    non_diag_events += 1;
                }
                live_diag.observe(&event);
            }
            Ok((non_diag_events, live_diag))
        });

        let ready_for_cb = ready_file.clone();
        let req = WindowsRecordRequest {
            pid: Some(root_pid),
            comm: None,
            binary_path: None,
            command: Vec::new(),
            db_path: Some(db_path.to_string_lossy().to_string()),
            server: false,
            server_listen: "127.0.0.1".to_string(),
            server_port: 7395,
            content_redaction: RedactionMode::Preview,
            quiet: true,
        };
        let record_result = run_windows_record_silent_until_cancel(req, cancel_rx, move |_| {
            std::fs::write(&ready_for_cb, b"ready").expect("write ready marker");
        })
        .await;
        let _ = target.wait();
        let _ = watcher.await;

        let record_stopped_first = !is_etw_session_active(WindowsEtwSessionKind::Record);
        let live_stayed_active = is_etw_session_active(WindowsEtwSessionKind::Live);

        live_stop.store(true, Ordering::Release);
        let live_result = tokio::time::timeout(ETW_RECORD_STOP_TIMEOUT, live_task)
            .await
            .expect("timed out waiting for Live ETW stop")
            .expect("join Live ETW task");

        assert_etw_session_stopped(WindowsEtwSessionKind::Record);
        assert_etw_session_stopped(WindowsEtwSessionKind::Live);
        assert!(record_stopped_first, "Record ETW session stayed active after stop");
        assert!(
            live_stayed_active,
            "Live ETW session stopped unexpectedly when Record stopped"
        );

        let (live_events, live_diag) = live_result.expect("Live ETW runner failed");
        assert!(live_events >= 1, "expected Live ETW to observe workload events");
        assert!(
            !live_diag.has_issues(),
            "unexpected Live ETW diagnostics: {:?}",
            live_diag.issue_summary()
        );
        assert!(live_diag.consumer_stopped);

        let (_, record_diag) = record_result.expect("concurrent Record ETW smoke failed");
        verify_recorded_smoke_db(&db_path, &record_diag, "SMOKE COEXIST");
    }
}
