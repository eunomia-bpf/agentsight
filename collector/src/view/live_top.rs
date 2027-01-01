// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use crate::model::{AuditCounters, AuditEventRow, SessionRow, Snapshot, TokenSummary};
use crate::output::{AgentProcessRow, AgentTopOutput, AgentTopRow, TopOptions};
use crate::sources::agent_native as agent_native_sessions;
use crate::sources::proc::{self as procfs, ProcSnapshot as LiveSample};
use crate::view::process_select;
use crate::view::session_process_match::{
    LiveProcessCandidate, SessionProcessMatch, SessionProcessMatcher, session_path_from_raw_path,
};
use crate::view::top::{recent_failures, sort_agent_rows, top_sections};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone)]
pub(crate) struct LiveCaptureSnapshot {
    snapshot: Snapshot,
    parse_errors: u64,
    backend_label: &'static str,
    trace_token: &'static str,
    root_pid: Option<u32>,
    root_start_identity: Option<u64>,
    root_comm: Option<String>,
    root_exited: bool,
    /// Set when the capture runs in a guest (a Lima VM): its PIDs are the
    /// guest's and never match host processes.
    guest_label: Option<String>,
}

impl Default for LiveCaptureSnapshot {
    fn default() -> Self {
        Self {
            snapshot: Snapshot::empty("live_capture"),
            parse_errors: 0,
            backend_label: default_capture_backend_label(),
            trace_token: default_capture_trace_token(),
            root_pid: None,
            root_start_identity: None,
            root_comm: None,
            root_exited: false,
            guest_label: None,
        }
    }
}

impl LiveCaptureSnapshot {
    pub(crate) fn new(snapshot: Snapshot, parse_errors: u64) -> Self {
        Self {
            snapshot,
            parse_errors,
            backend_label: default_capture_backend_label(),
            trace_token: default_capture_trace_token(),
            root_pid: None,
            root_start_identity: None,
            root_comm: None,
            root_exited: false,
            guest_label: None,
        }
    }

    pub(crate) fn with_backend(
        snapshot: Snapshot,
        parse_errors: u64,
        backend_label: &'static str,
        trace_token: &'static str,
    ) -> Self {
        Self {
            snapshot,
            parse_errors,
            backend_label,
            trace_token,
            root_pid: None,
            root_start_identity: None,
            root_comm: None,
            root_exited: false,
            guest_label: None,
        }
    }

    pub(crate) fn with_root_identity(
        mut self,
        root_pid: Option<u32>,
        root_start_identity: Option<u64>,
    ) -> Self {
        self.root_pid = root_pid;
        self.root_start_identity = root_start_identity;
        self
    }

    pub(crate) fn with_guest(mut self, guest_label: Option<String>) -> Self {
        self.guest_label = guest_label;
        self
    }

    pub(crate) fn with_root_evidence(
        mut self,
        root_comm: Option<String>,
        root_exited: bool,
    ) -> Self {
        self.root_comm = root_comm;
        self.root_exited = root_exited;
        self
    }

    fn root_identity_matches(&self, sample: &LiveSample, root_pid: u32) -> bool {
        if self.root_pid.is_some_and(|captured| captured != root_pid) {
            return false;
        }
        let Some(start_identity) = self.root_start_identity else {
            return true;
        };
        match sample.procs.get(&root_pid) {
            Some(process) => {
                process.starttime_ticks == start_identity
                    || procfs::process_start_identity(root_pid) == Some(start_identity)
            }
            // An absent root may have exited while its descendants are still
            // producing attributable lifecycle evidence.
            None => true,
        }
    }

    fn stale_root_pid(&self, sample: &LiveSample) -> Option<u32> {
        let root_pid = self.root_pid?;
        let has_root_evidence = self.root_comm.is_some()
            || self.snapshot.audit_events.iter().any(|event| {
                event
                    .details
                    .get("capture_root_pid")
                    .and_then(serde_json::Value::as_u64)
                    == Some(u64::from(root_pid))
            });
        if self.root_identity_matches(sample, root_pid) || !has_root_evidence {
            return None;
        }
        Some(root_pid)
    }
}

#[cfg(target_os = "windows")]
const fn default_capture_backend_label() -> &'static str {
    "Windows ETW"
}

#[cfg(not(target_os = "windows"))]
const fn default_capture_backend_label() -> &'static str {
    "eBPF"
}

#[cfg(target_os = "windows")]
const fn default_capture_trace_token() -> &'static str {
    "etw"
}

#[cfg(not(target_os = "windows"))]
const fn default_capture_trace_token() -> &'static str {
    "ebpf"
}

pub(crate) struct LiveView {
    previous: Option<LiveSample>,
    matcher: SessionProcessMatcher,
    session_cache: agent_native_sessions::SessionCache,
}

#[derive(Debug, Clone)]
pub(crate) struct LiveMonitorSample {
    pub(crate) at_ms: u64,
    pub(crate) current: LiveSample,
    pub(crate) previous: Option<LiveSample>,
    pub(crate) sessions: Vec<LiveMonitorSession>,
}

#[derive(Debug, Clone)]
pub(crate) struct LiveMonitorSession {
    pub(crate) session_id: String,
    pub(crate) agent_type: String,
    pub(crate) display_id: String,
    pub(crate) session_path: Option<PathBuf>,
    pub(crate) root_pid: u32,
    pub(crate) root_starttime_ticks: u64,
    pub(crate) evidence: &'static str,
    pub(crate) confidence: f32,
    pub(crate) command: String,
    pub(crate) cwd: Option<String>,
    pub(crate) family: Vec<u32>,
}

impl Default for LiveView {
    fn default() -> Self {
        Self {
            previous: None,
            matcher: SessionProcessMatcher::default(),
            session_cache: agent_native_sessions::SessionCache::new(),
        }
    }
}

impl LiveView {
    pub(crate) fn refresh(
        &mut self,
        capture: Option<&LiveCaptureSnapshot>,
        limit: usize,
        options: &TopOptions,
    ) -> io::Result<AgentTopOutput> {
        let sample = LiveSample::collect()?;
        let session_snapshot = agent_native_sessions::snapshot(
            &mut self.session_cache,
            options.pid,
            options.comm.as_deref(),
            limit,
            Duration::from_secs(2),
        );
        let top = self.build_top(&sample, capture, &session_snapshot, options);
        self.previous = Some(sample);
        Ok(top)
    }

    pub(crate) fn refresh_monitor_sample(&mut self, limit: usize) -> io::Result<LiveMonitorSample> {
        let sample = LiveSample::collect()?;
        let previous = self.previous.clone();
        let session_snapshot = agent_native_sessions::snapshot(
            &mut self.session_cache,
            None,
            None,
            limit.max(1),
            Duration::from_secs(2),
        );
        let options = TopOptions {
            pid: None,
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let children = sample.children_by_ppid();
        let live_rows = live_process_rows(&sample, self.previous.as_ref(), &options, &children);
        let process_candidates = live_process_candidates(&sample, &live_rows, &children);
        let process_trees = process_candidates
            .iter()
            .map(|candidate| candidate.tree.clone())
            .collect::<Vec<_>>();
        let fd_paths_by_process = procfs::collect_fd_paths(&process_trees);
        let matches = self.matcher.match_sessions(
            &session_snapshot.sessions,
            &process_candidates,
            &fd_paths_by_process,
            &HashMap::new(),
            now_ms(),
        );
        let live_rows_by_pid = live_rows
            .iter()
            .filter_map(|row| row.pid.map(|pid| (pid, row)))
            .collect::<HashMap<_, _>>();
        let mut sessions = Vec::new();

        for session in &session_snapshot.sessions {
            let Some(matched) = matches.by_session_id.get(&session.id) else {
                continue;
            };
            let family = matched
                .matched_pids
                .iter()
                .copied()
                .filter(|pid| sample.procs.contains_key(pid))
                .collect::<Vec<_>>();
            if family.is_empty() {
                continue;
            }
            let root = sample.procs.get(&matched.root_pid);
            let row = live_rows_by_pid.get(&matched.root_pid);
            sessions.push(LiveMonitorSession {
                session_id: session.id.clone(),
                agent_type: session.agent_type.clone(),
                display_id: session_attr(session, "display_id")
                    .unwrap_or(session.id.as_str())
                    .to_string(),
                session_path: session_attr(session, "path").map(PathBuf::from),
                root_pid: matched.root_pid,
                root_starttime_ticks: matched.pid_starttime_ticks,
                evidence: matched.evidence,
                confidence: matched.confidence,
                command: row
                    .map(|row| row.command.clone())
                    .or_else(|| root.map(|proc_info| proc_info.command.clone()))
                    .unwrap_or_else(|| "unknown".to_string()),
                cwd: row.and_then(|row| row.workspace.clone()).or_else(|| {
                    root.and_then(|proc_info| proc_info.cwd.clone())
                        .map(|path| path.to_string_lossy().to_string())
                }),
                family,
            });
        }

        let at_ms = now_ms();
        self.previous = Some(sample.clone());
        Ok(LiveMonitorSample {
            at_ms,
            current: sample,
            previous,
            sessions,
        })
    }

    fn build_top(
        &mut self,
        sample: &LiveSample,
        capture: Option<&LiveCaptureSnapshot>,
        session_snapshot: &Snapshot,
        options: &TopOptions,
    ) -> AgentTopOutput {
        let children = sample.children_by_ppid();
        let mut live_rows = live_process_rows(sample, self.previous.as_ref(), options, &children);
        sort_agent_rows(&mut live_rows, "cpu");
        let process_candidates = live_process_candidates(sample, &live_rows, &children);
        let process_trees = process_candidates
            .iter()
            .map(|candidate| candidate.tree.clone())
            .collect::<Vec<_>>();
        let fd_paths_by_process = procfs::collect_fd_paths(&process_trees);
        let ebpf_path_by_process = capture
            .filter(|capture| capture.guest_label.is_none())
            .map(|capture| ebpf_paths_by_process(capture, &process_trees))
            .unwrap_or_default();
        let matches = self.matcher.match_sessions(
            &session_snapshot.sessions,
            &process_candidates,
            &fd_paths_by_process,
            &ebpf_path_by_process,
            now_ms(),
        );
        let live_rows_by_pid = live_rows
            .iter()
            .filter_map(|row| row.pid.map(|pid| (pid, row)))
            .collect::<HashMap<_, _>>();
        let mut rows = Vec::new();
        let mut matched_session_ids = HashSet::new();

        for session in &session_snapshot.sessions {
            let session_path = session_attr(session, "path").map(PathBuf::from);
            let live = matches.by_session_id.get(&session.id).and_then(|matched| {
                live_rows_by_pid
                    .get(&matched.root_pid)
                    .map(|row| ((*row).clone(), matched))
            });
            if options.pid.is_some() && live.is_none() {
                continue;
            }
            matched_session_ids.insert(session.id.clone());
            let plan = session
                .attributes
                .get("plan")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok())
                .unwrap_or_default();
            let subscription = session.attributes.get("subscription").cloned();
            let command = session_attr(session, "prompt_preview")
                .map(ToString::to_string)
                .or_else(|| live.as_ref().map(|(row, _)| row.command.clone()))
                .or_else(|| session_path.as_ref().map(|path| path.display().to_string()))
                .unwrap_or_else(|| session.id.clone());
            let trace = if let Some((_, matched)) = &live {
                session_process_trace(matched, &session.id)
            } else {
                "agent-native".to_string()
            };
            let age_s = live
                .as_ref()
                .and_then(|(row, _)| row.age_s)
                .or_else(|| session_age_s(session));
            let tools = session_snapshot
                .tool_calls
                .iter()
                .filter(|tool| tool.session_id.as_deref() == Some(session.id.as_str()))
                .count();
            let workspace = session_attr(session, "cwd")
                .map(ToString::to_string)
                .or_else(|| {
                    live.as_ref()
                        .and_then(|(row, _)| row.workspace.as_ref())
                        .cloned()
                });
            let tool_breakdown = {
                let mut counts = BTreeMap::new();
                for tool in session_snapshot
                    .tool_calls
                    .iter()
                    .filter(|t| t.session_id.as_deref() == Some(session.id.as_str()))
                {
                    if let Some(name) = &tool.tool_name {
                        *counts.entry(name.clone()).or_insert(0i64) += 1;
                    }
                }
                crate::output::sorted_top_counts(counts, 10)
            };
            let file_breakdown = session
                .attributes
                .get("files")
                .and_then(|v| v.as_object())
                .map(|m| {
                    let counts: BTreeMap<String, i64> = m
                        .iter()
                        .map(|(k, v)| (k.clone(), v.as_i64().unwrap_or(1)))
                        .collect();
                    crate::output::sorted_top_counts(counts, 10)
                })
                .unwrap_or_default();
            rows.push(AgentTopRow {
                session_id: session_attr(session, "session_id").map(ToString::to_string),
                session: session_attr(session, "display_id")
                    .unwrap_or(session.id.as_str())
                    .to_string(),
                agent: session.agent_type.clone(),
                pid: live.as_ref().and_then(|(row, _)| row.pid),
                model: session.model.clone(),
                age_s,
                cpu_percent: live
                    .as_ref()
                    .map(|(row, _)| row.cpu_percent)
                    .unwrap_or_default(),
                rss_mb: live.as_ref().map(|(row, _)| row.rss_mb).unwrap_or_default(),
                processes: live
                    .as_ref()
                    .map(|(row, _)| row.processes)
                    .unwrap_or_default(),
                tokens: (session.total_tokens > 0).then_some(session.total_tokens),
                tools,
                execs: 0,
                exits: 0,
                failures: 0,
                files: session
                    .attributes
                    .get("files")
                    .and_then(|v| v.as_object())
                    .map(|m| m.len())
                    .unwrap_or(0),
                network: 0,
                unattributed: 0,
                trace,
                command,
                workspace,
                last_message_at: session_attr(session, "last_message_at").map(ToString::to_string),
                tool_breakdown,
                file_breakdown,
                process_details: live
                    .as_ref()
                    .map(|(row, _)| row.process_details.clone())
                    .unwrap_or_default(),
                plan,
                subscription,
            });
        }

        let remaining_live: Vec<_> = live_rows
            .into_iter()
            .filter(|row| {
                row.pid
                    .map(|pid| !matches.used_root_pids.contains(&pid))
                    .unwrap_or(true)
            })
            .collect();
        rows.extend(remaining_live);

        match capture {
            Some(capture) if capture.guest_label.is_some() => {
                rows.extend(guest_capture_rows(capture));
            }
            Some(capture) => apply_live_capture(&mut rows, sample, capture, &children),
            None => {}
        }

        let scoped_session_snapshot =
            scope_session_snapshot(session_snapshot, options, &matched_session_ids);
        let local_summary = &scoped_session_snapshot.summary;
        let capture_summary = capture.map(|capture| &capture.snapshot.summary);
        let local_has_counters = local_summary.view_events > 0
            || local_summary.llm_calls > 0
            || local_summary.total_tokens > 0;
        let overview_summary = if local_has_counters {
            local_summary
        } else {
            capture_summary.unwrap_or(local_summary)
        };
        let has_agent_native = rows.iter().any(|row| row.evidence().agent_native);
        let has_proc = rows.iter().any(|row| row.evidence().proc);
        let has_live_capture = rows
            .iter()
            .any(|row| row.evidence().ebpf || row.evidence().etw);
        let has_session_file_link = rows
            .iter()
            .any(|row| row.evidence().has_session_path_link());
        let mut notes = Vec::new();
        if has_agent_native {
            notes.push("agent-native sessions are the primary token/tool source".to_string());
            if capture_summary.is_some() {
                notes.push(
                    "overview totals prefer agent-native counters and use live capture only as a fallback to avoid duplicate accounting"
                        .to_string(),
                );
            }
        }
        if has_proc {
            notes.push(
                "proc evidence uses process snapshots for CPU/RSS/process families".to_string(),
            );
        }
        if has_session_file_link {
            notes.push("agent-native sessions bind to live pids after the process touches the matching session path; binding stays until pid exits or a new session path is observed".to_string());
        }
        if has_live_capture {
            notes.push(format!(
                "{} evidence is live process capture; SSL payload details still require record",
                capture
                    .map(|capture| capture.backend_label)
                    .unwrap_or("live capture")
            ));
        }
        if let Some(capture) = capture
            && capture.parse_errors > 0
        {
            notes.push(format!(
                "{} process capture had {} parse errors",
                capture.backend_label, capture.parse_errors
            ));
        }
        if let Some(root_pid) = capture.and_then(|capture| capture.stale_root_pid(sample)) {
            notes.push(format!(
                "{} evidence for PID {root_pid} was withheld because the root PID now belongs to a different process instance",
                capture
                    .map(|capture| capture.backend_label)
                    .unwrap_or("live capture")
            ));
        } else if let Some(capture) = capture
            && let Some(root_pid) = capture.root_pid
            && !sample.procs.contains_key(&root_pid)
            && (capture.root_comm.is_some()
                || capture.snapshot.audit_events.iter().any(|event| {
                    event
                        .details
                        .get("capture_root_pid")
                        .and_then(serde_json::Value::as_u64)
                        == Some(u64::from(root_pid))
                }))
        {
            notes.push(format!(
                "{} capture root PID {root_pid} exited; capture-only descendant lifecycle evidence remains attributed",
                capture.backend_label
            ));
        }
        if rows.is_empty() {
            if options.pid.is_some() || options.comm.is_some() {
                notes.push(
                    "no active process or agent-native session matched the filter; try another -p/-c value or inspect saved sessions with report"
                        .to_string(),
                );
            } else {
                notes.push(
                    "no active known agent process or agent-native Claude/Codex/Gemini session found; use -c/-p, run an agent, or inspect saved sessions with report"
                        .to_string(),
                );
            }
        }

        let mut sections = top_sections(
            &scoped_session_snapshot,
            rows.len().max(10),
            &options.view,
        );
        if let Some(captured_sections) = capture
            .filter(|capture| capture.stale_root_pid(sample).is_none())
            .map(|capture| top_sections(&capture.snapshot, rows.len().max(10), &options.view))
        {
            for section in captured_sections {
                if section.2.is_empty() || !matches!(section.0, "Files" | "Network") {
                    continue;
                }
                if let Some(position) = sections
                    .iter()
                    .position(|(title, _, _)| *title == section.0)
                {
                    sections[position] = section;
                } else {
                    sections.push(section);
                }
            }
        }
        if !sections
            .iter()
            .any(|(t, _, items)| *t == "Processes" && !items.is_empty())
        {
            let proc_counts: Vec<_> = {
                let mut counts = BTreeMap::new();
                for row in &rows {
                    *counts.entry(row.agent.clone()).or_insert(0i64) += row.processes.max(1) as i64;
                }
                let mut sorted: Vec<_> = counts.into_iter().collect();
                sorted.sort_by_key(|b| std::cmp::Reverse(b.1));
                sorted
            };
            if !proc_counts.is_empty() {
                sections.retain(|(t, _, _)| *t != "Processes");
                sections.insert(0, ("Processes", "tree", proc_counts));
            }
        }
        let mut failures = recent_failures(&scoped_session_snapshot, 5);
        if let Some(captured_failures) = capture
            .filter(|capture| capture.stale_root_pid(sample).is_none())
            .map(|capture| recent_failures(&capture.snapshot, 5))
        {
            for failure in captured_failures {
                if !failures.contains(&failure) {
                    failures.push(failure);
                }
                if failures.len() >= 5 {
                    break;
                }
            }
        }

        AgentTopOutput {
            mode: "live sessions",
            duration_s: 0.0,
            view_events: overview_summary.view_events,
            llm_calls: overview_summary.llm_calls,
            total_tokens: overview_summary.total_tokens,
            rows,
            sections,
            failures,
            notes,
        }
    }
}

fn scope_session_snapshot<'a>(
    snapshot: &'a Snapshot,
    options: &TopOptions,
    matched_session_ids: &HashSet<String>,
) -> Cow<'a, Snapshot> {
    if options.pid.is_none() {
        return Cow::Borrowed(snapshot);
    }
    if matched_session_ids.is_empty() {
        return Cow::Owned(Snapshot::empty(&snapshot.summary.source));
    }

    let sessions: Vec<_> = snapshot
        .sessions
        .iter()
        .filter(|session| matched_session_ids.contains(&session.id))
        .cloned()
        .collect();
    let tool_calls: Vec<_> = snapshot
        .tool_calls
        .iter()
        .filter(|tool| {
            tool.session_id
                .as_deref()
                .is_some_and(|id| matched_session_ids.contains(id))
        })
        .cloned()
        .collect();

    let mut by_model: BTreeMap<String, TokenSummary> = BTreeMap::new();
    let mut input_tokens = 0i64;
    let mut output_tokens = 0i64;
    let mut total_tokens = 0i64;
    for session in &sessions {
        input_tokens += session.input_tokens;
        output_tokens += session.output_tokens;
        total_tokens += session.total_tokens;
        if session.total_tokens > 0 || session.input_tokens > 0 || session.output_tokens > 0 {
            let group = session
                .model
                .as_deref()
                .filter(|model| !model.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let entry = by_model.entry(group.clone()).or_insert(TokenSummary {
                group,
                input_tokens: 0,
                output_tokens: 0,
                cache_creation_tokens: 0,
                cache_read_tokens: 0,
                total_tokens: 0,
                calls: 0,
                sessions: 0,
            });
            entry.input_tokens += session.input_tokens;
            entry.output_tokens += session.output_tokens;
            entry.total_tokens += session.total_tokens;
            entry.sessions += 1;
        }
    }

    let mut scoped = Snapshot::empty(&snapshot.summary.source);
    scoped.summary.sessions = sessions.len() as i64;
    scoped.summary.input_tokens = input_tokens;
    scoped.summary.output_tokens = output_tokens;
    scoped.summary.total_tokens = total_tokens;
    scoped.summary.view_events = sessions.len() as i64 + tool_calls.len() as i64;
    scoped.token_summary = by_model.into_values().collect();
    scoped.tool_calls = tool_calls;
    scoped.sessions = sessions;
    Cow::Owned(scoped)
}

fn session_age_s(session: &SessionRow) -> Option<f64> {
    let timestamp_ms = session
        .end_timestamp_ms
        .or(Some(session.start_timestamp_ms))?;
    now_ms()
        .checked_sub(timestamp_ms)
        .map(|age_ms| age_ms as f64 / 1000.0)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn session_attr<'a>(session: &'a SessionRow, key: &str) -> Option<&'a str> {
    session
        .attributes
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
}

fn apply_live_capture(
    rows: &mut Vec<AgentTopRow>,
    sample: &LiveSample,
    capture: &LiveCaptureSnapshot,
    children: &HashMap<u32, Vec<u32>>,
) {
    let mut explicit_by_root: HashMap<u32, AuditCounters> = HashMap::new();
    let mut by_pid = std::collections::BTreeMap::new();
    for event in &capture.snapshot.audit_events {
        if let Some(root_pid) = event
            .details
            .get("capture_root_pid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
        {
            observe_audit_counters(explicit_by_root.entry(root_pid).or_default(), event);
        } else if let Some(pid) = event.pid {
            observe_audit_counters(by_pid.entry(pid).or_default(), event);
        }
    }
    let has_root_evidence = capture.root_pid.is_some_and(|root_pid| {
        explicit_by_root.contains_key(&root_pid) || capture.root_comm.is_some()
    });
    if explicit_by_root.is_empty() && by_pid.is_empty() && !has_root_evidence {
        return;
    }

    if let Some(root_pid) = capture.root_pid
        && !rows.iter().any(|row| row.pid == Some(root_pid))
        && capture.root_identity_matches(sample, root_pid)
        && (explicit_by_root.contains_key(&root_pid) || capture.root_comm.is_some())
    {
        rows.push(capture_only_root_row(capture, root_pid));
    }

    let row_roots: HashSet<u32> = rows.iter().filter_map(|row| row.pid).collect();
    let mut attributed = HashSet::new();
    for row in rows.iter_mut() {
        let Some(root_pid) = row.pid else {
            continue;
        };
        let mut counters = if capture.root_identity_matches(sample, root_pid) {
            explicit_by_root.get(&root_pid).cloned().unwrap_or_default()
        } else {
            AuditCounters::default()
        };
        let family =
            procfs::process_family_excluding(root_pid, children, &sample.procs, &row_roots);
        for pid in family {
            if let Some(pid_counters) = by_pid.get(&pid) {
                merge_audit_counters(&mut counters, pid_counters);
                attributed.insert(pid);
            }
        }
        if !has_audit_activity(&counters) {
            continue;
        }
        apply_audit_counters_to_row(row, &counters, capture.trace_token);
    }

    let unattributed = by_pid
        .iter()
        .filter(|(pid, counters)| !attributed.contains(pid) && has_audit_activity(counters))
        .count();
    if unattributed == 0 {
        return;
    }
    if let Some(row) = rows
        .iter_mut()
        .find(|row| row.evidence().ebpf || row.evidence().etw)
    {
        row.unattributed += unattributed;
    }
}

/// Rows for a capture whose PIDs belong to a guest. Guest PIDs share no
/// number space with host processes, so events are grouped by guest process
/// tree (the top-most ancestor the capture saw) and shown as rows of their own
/// instead of being joined to host rows.
fn guest_capture_rows(capture: &LiveCaptureSnapshot) -> Vec<AgentTopRow> {
    let label = capture.guest_label.as_deref().unwrap_or("guest");
    let nodes = capture
        .snapshot
        .process_nodes
        .iter()
        .map(|node| (node.pid, node))
        .collect::<HashMap<_, _>>();
    let guest_root = |pid: u32| {
        let mut root = pid;
        let mut seen = HashSet::from([pid]);
        while let Some(parent) = nodes.get(&root).and_then(|node| node.ppid)
            && nodes.contains_key(&parent)
            && seen.insert(parent)
        {
            root = parent;
        }
        root
    };
    let mut by_root: std::collections::BTreeMap<u32, (AuditCounters, HashSet<u32>)> =
        std::collections::BTreeMap::new();
    for event in &capture.snapshot.audit_events {
        let Some(pid) = event.pid else {
            continue;
        };
        let entry = by_root.entry(guest_root(pid)).or_default();
        observe_audit_counters(&mut entry.0, event);
        entry.1.insert(pid);
    }
    by_root
        .into_iter()
        .filter(|(_, (counters, _))| has_audit_activity(counters))
        .map(|(root, (counters, pids))| {
            let comm = nodes
                .get(&root)
                .and_then(|node| node.comm.as_deref())
                .or_else(|| {
                    capture
                        .snapshot
                        .audit_events
                        .iter()
                        .find(|event| event.pid == Some(root))
                        .and_then(|event| event.comm.as_deref())
                })
                .unwrap_or("process");
            let command = format!("{comm} ({label})");
            let mut row = AgentTopRow {
                session_id: None,
                session: format!("guest:{root}"),
                agent: process_select::agent_label_from_command(comm, &command),
                pid: None,
                model: None,
                age_s: None,
                cpu_percent: 0.0,
                rss_mb: 0,
                processes: pids.len(),
                tokens: None,
                tools: 0,
                execs: 0,
                exits: 0,
                failures: 0,
                files: 0,
                network: 0,
                unattributed: 0,
                trace: String::new(),
                command,
                workspace: None,
                last_message_at: None,
                tool_breakdown: Vec::new(),
                file_breakdown: Vec::new(),
                process_details: Vec::new(),
                plan: Vec::new(),
                subscription: None,
            };
            apply_audit_counters_to_row(&mut row, &counters, capture.trace_token);
            row
        })
        .collect()
}

fn capture_only_root_row(capture: &LiveCaptureSnapshot, root_pid: u32) -> AgentTopRow {
    let root_events = capture
        .snapshot
        .audit_events
        .iter()
        .filter(|event| {
            event.pid == Some(root_pid)
                && event
                    .details
                    .get("capture_root_pid")
                    .and_then(serde_json::Value::as_u64)
                    == Some(u64::from(root_pid))
        })
        .collect::<Vec<_>>();
    let root_event = root_events
        .iter()
        .rev()
        .find(|event| event.action.as_deref() == Some("exec"))
        .or_else(|| root_events.last())
        .copied();
    let root_comm = capture
        .root_comm
        .as_deref()
        .or_else(|| root_event.and_then(|event| event.comm.as_deref()))
        .unwrap_or("process");
    let root_exited = capture.root_exited
        || root_events
            .iter()
            .any(|event| event.action.as_deref() == Some("exit"));
    let process_count = capture
        .snapshot
        .audit_events
        .iter()
        .filter(|event| {
            event.audit_type == "process"
                && event
                    .details
                    .get("capture_root_pid")
                    .and_then(serde_json::Value::as_u64)
                    == Some(u64::from(root_pid))
        })
        .filter_map(|event| event.pid)
        .collect::<HashSet<_>>()
        .len()
        .max(1);
    let command = if root_exited {
        format!("{root_comm} (captured root exited)")
    } else {
        root_comm.to_string()
    };

    AgentTopRow {
        session_id: None,
        session: format!("proc:{root_pid}"),
        agent: process_select::agent_label_from_command(root_comm, &command),
        pid: Some(root_pid),
        model: None,
        age_s: None,
        cpu_percent: 0.0,
        rss_mb: 0,
        processes: process_count,
        tokens: None,
        tools: 0,
        execs: 0,
        exits: 0,
        failures: 0,
        files: 0,
        network: 0,
        unattributed: 0,
        trace: "etw".to_string(),
        command,
        workspace: None,
        last_message_at: None,
        tool_breakdown: Vec::new(),
        file_breakdown: Vec::new(),
        process_details: Vec::new(),
        plan: Vec::new(),
        subscription: None,
    }
}

fn has_audit_activity(counters: &AuditCounters) -> bool {
    counters.process_execs > 0
        || counters.process_exits > 0
        || counters.process_exit_failure > 0
        || counters.file_events > 0
        || counters.file_failures > 0
        || counters.network_events > 0
}

fn merge_audit_counters(dst: &mut AuditCounters, src: &AuditCounters) {
    dst.process_execs += src.process_execs;
    dst.process_exits += src.process_exits;
    dst.process_exit_success += src.process_exit_success;
    dst.process_exit_failure += src.process_exit_failure;
    dst.file_events += src.file_events;
    dst.file_failures += src.file_failures;
    dst.network_events += src.network_events;
}

fn apply_audit_counters_to_row(
    row: &mut AgentTopRow,
    counters: &AuditCounters,
    trace_token: &'static str,
) {
    row.execs += counters.process_execs;
    row.exits += counters.process_exits;
    row.failures += counters.process_exit_failure + counters.file_failures;
    row.files += counters.file_events;
    row.network += counters.network_events;
    row.add_trace(trace_token);
}

fn observe_audit_counters(counters: &mut AuditCounters, row: &AuditEventRow) {
    match row.audit_type.as_str() {
        "process" if row.action.as_deref() == Some("exec") => counters.process_execs += 1,
        "process" if row.action.as_deref() == Some("exit") => {
            counters.process_exits += 1;
            match row.status.as_deref() {
                Some("success") => counters.process_exit_success += 1,
                Some("failure") => counters.process_exit_failure += 1,
                _ => {}
            }
        }
        "file" => {
            counters.file_events += 1;
            if row.status.as_deref() == Some("failure") && row.action.as_deref() != Some("open") {
                counters.file_failures += 1;
            }
            if let Some(target) = &row.target {
                counters.unique_files.insert(target.clone());
            }
        }
        "network" => counters.network_events += 1,
        _ => {}
    }
}

fn ebpf_paths_by_process(
    capture: &LiveCaptureSnapshot,
    process_trees: &[procfs::ProcessTree],
) -> HashMap<procfs::ProcessKey, PathBuf> {
    let mut keys_by_pid = HashMap::new();
    for tree in process_trees {
        for key in &tree.members {
            if let Some(start_ms) = procfs::process_start_timestamp_ms(key.starttime_ticks) {
                keys_by_pid.insert(key.pid, (*key, start_ms));
            }
        }
    }

    let mut latest = HashMap::new();
    for row in capture
        .snapshot
        .audit_events
        .iter()
        .filter(|row| row.audit_type == "file")
    {
        let Some(pid) = row.pid else { continue };
        let Some((key, start_ms)) = keys_by_pid.get(&pid) else {
            continue;
        };
        if row.timestamp_ms < *start_ms {
            continue;
        }
        let Some(target) = row.target.as_ref().filter(|target| !target.is_empty()) else {
            continue;
        };
        let Some(session_path) = session_path_from_raw_path(Path::new(target)) else {
            continue;
        };
        let entry = latest
            .entry(*key)
            .or_insert_with(|| (row.timestamp_ms, session_path.clone()));
        if row.timestamp_ms >= entry.0 {
            *entry = (row.timestamp_ms, session_path);
        }
    }

    latest
        .into_iter()
        .map(|(key, (_, path))| (key, path))
        .collect()
}

fn live_process_candidates(
    sample: &LiveSample,
    live_rows: &[AgentTopRow],
    children: &HashMap<u32, Vec<u32>>,
) -> Vec<LiveProcessCandidate> {
    let roots = live_rows
        .iter()
        .filter_map(|row| row.pid)
        .collect::<HashSet<_>>();
    live_rows
        .iter()
        .filter_map(|row| {
            let root_pid = row.pid?;
            let root = sample.procs.get(&root_pid)?.process_key();
            let members =
                procfs::process_family_excluding(root_pid, children, &sample.procs, &roots)
                    .into_iter()
                    .filter_map(|pid| sample.procs.get(&pid).map(procfs::ProcInfo::process_key))
                    .collect();
            Some(LiveProcessCandidate {
                tree: procfs::ProcessTree { root, members },
                agent: row.agent.clone(),
                age_s: row.age_s,
                cwd: row.workspace.clone(),
            })
        })
        .collect()
}

fn session_process_trace(matched: &SessionProcessMatch, session_id: &str) -> String {
    debug_assert_eq!(matched.session_id, session_id);
    debug_assert!(matched.pid_starttime_ticks > 0);
    debug_assert_eq!(matched.source, agent_session::SOURCE_SESSION_PROCESS_MATCH);
    debug_assert!(matched.confidence > 0.0);
    format!("agent-native+proc+{}", matched.evidence)
}

fn live_process_rows(
    sample: &LiveSample,
    previous: Option<&LiveSample>,
    options: &TopOptions,
    children: &HashMap<u32, Vec<u32>>,
) -> Vec<AgentTopRow> {
    let roots = process_select::live_root_pids(sample, options.pid, options.comm.as_deref());
    let root_set = roots.iter().copied().collect::<HashSet<_>>();
    let mut rows = Vec::new();

    for root_pid in roots {
        let family = procfs::process_family_excluding(root_pid, children, &sample.procs, &root_set);
        if family.is_empty() {
            continue;
        }
        let root = sample.procs.get(&root_pid);
        let cpu_percent = family
            .iter()
            .filter_map(|pid| sample.procs.get(pid))
            .map(|proc_info| procfs::process_cpu_percent(proc_info, previous, sample))
            .sum();
        let rss_mb = family
            .iter()
            .filter_map(|pid| sample.procs.get(pid).map(|proc_info| proc_info.rss_mb))
            .sum();
        let agent = root
            .map(|proc_info| {
                process_select::agent_label_from_command(&proc_info.comm, &proc_info.command)
            })
            .unwrap_or_else(|| "agent".to_string());

        rows.push(AgentTopRow {
            session_id: None,
            session: format!("proc:{root_pid}"),
            agent,
            pid: Some(root_pid),
            model: None,
            age_s: root.map(|proc_info| procfs::process_age_s(proc_info, sample)),
            cpu_percent,
            rss_mb,
            processes: family.len(),
            tokens: None,
            tools: 0,
            execs: 0,
            exits: 0,
            failures: 0,
            files: 0,
            network: 0,
            unattributed: 0,
            trace: "proc".to_string(),
            command: root
                .map(|proc_info| proc_info.command.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            workspace: root
                .and_then(|proc_info| proc_info.cwd.as_ref())
                .map(|path| path.to_string_lossy().to_string()),
            last_message_at: None,
            tool_breakdown: Vec::new(),
            file_breakdown: Vec::new(),
            process_details: family
                .iter()
                .filter_map(|pid| sample.procs.get(pid))
                .map(|proc_info| AgentProcessRow {
                    pid: proc_info.pid,
                    ppid: proc_info.ppid,
                    start_timestamp_ms: procfs::process_start_timestamp_ms(
                        proc_info.starttime_ticks,
                    ),
                    comm: proc_info.comm.clone(),
                    command: proc_info.command.clone(),
                    cwd: proc_info
                        .cwd
                        .as_ref()
                        .map(|path| path.to_string_lossy().to_string()),
                    cpu_percent: procfs::process_cpu_percent(proc_info, previous, sample),
                    rss_mb: proc_info.rss_mb,
                })
                .collect(),
            plan: Vec::new(),
            subscription: None,
        });
    }

    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SnapshotOptions;
    use crate::sources::proc::ProcInfo;
    use serde_json::json;

    #[test]
    fn pid_filter_does_not_show_unbound_agent_native_sessions() {
        let (_temp, path) = agent_native_sessions::create_temp_session_path("claude");
        let session = agent_native_sessions::parse_content_for_test(
            "claude",
            &path,
            std::time::UNIX_EPOCH,
            "{\"type\":\"result\",\"modelUsage\":{\"claude-opus\":{\"inputTokens\":3,\"outputTokens\":4}}}\n",
        )
        .unwrap();
        let agent_native_sessions = vec![session];
        let session_snapshot = agent_native_sessions::materialized_view(&agent_native_sessions)
            .export_snapshot(SnapshotOptions { audit_limit: 10 });
        let options = TopOptions {
            pid: Some(1),
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };

        let mut live_view = LiveView::default();
        let sample = LiveSample {
            procs: BTreeMap::from([(
                1,
                ProcInfo {
                    pid: 1,
                    comm: "claude".to_string(),
                    starttime_ticks: 10,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let top = live_view.build_top(&sample, None, &session_snapshot, &options);

        assert_eq!(top.rows.len(), 1);
        assert_eq!(top.rows[0].pid, Some(1));
        assert_eq!(top.rows[0].trace, "proc");
        assert_eq!(top.total_tokens, 0);
        assert!(
            top.sections
                .iter()
                .find(|(title, _, _)| *title == "Models")
                .is_none_or(|(_, _, items)| items.is_empty())
        );
        assert!(
            top.sections
                .iter()
                .find(|(title, _, _)| *title == "Tools")
                .is_none_or(|(_, _, items)| items.is_empty())
        );
    }

    #[test]
    fn pid_filter_retains_bound_session_tokens_models_and_tools_while_excluding_unbound_ones() {
        let (_temp_bound, bound_path) = agent_native_sessions::create_temp_session_path("codex");
        let (_temp_other, other_path) = agent_native_sessions::create_temp_session_path("claude");
        std::fs::create_dir_all(bound_path.parent().unwrap()).unwrap();
        std::fs::write(&bound_path, "").unwrap();
        let now_rfc3339 = chrono::Utc::now().to_rfc3339();
        let content = format!(
            "{{\"timestamp\":\"{now_rfc3339}\",\"type\":\"turn_context\",\"payload\":{{\"cwd\":\"/bound-work\",\"model\":\"gpt-bound\"}}}}\n\
             {{\"timestamp\":\"{now_rfc3339}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":10,\"output_tokens\":20,\"total_tokens\":30}}}}}}}}\n\
             {{\"timestamp\":\"{now_rfc3339}\",\"type\":\"response_item\",\"payload\":{{\"type\":\"function_call\",\"name\":\"BoundTool\",\"call_id\":\"call_1\",\"arguments\":\"{{}}\"}}}}\n"
        );
        let bound_session = agent_native_sessions::parse_content_for_test(
            "codex",
            &bound_path,
            std::time::SystemTime::now(),
            &content,
        )
        .unwrap();
        let other_session = agent_native_sessions::parse_content_for_test(
            "claude",
            &other_path,
            std::time::SystemTime::now(),
            "{\"type\":\"result\",\"modelUsage\":{\"foreign-model\":{\"inputTokens\":1000,\"outputTokens\":2000}}}\n",
        )
        .unwrap();
        let session_snapshot =
            agent_native_sessions::materialized_view(&[bound_session, other_session])
                .export_snapshot(SnapshotOptions { audit_limit: 10 });

        let pid = std::process::id();
        let options = TopOptions {
            pid: Some(pid),
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let mut live_view = LiveView::default();
        let bound_norm = agent_session::normalize_session_log_path(&bound_path);
        let starttime_ticks = procfs::process_start_identity(pid).unwrap();
        let start_ms = procfs::process_start_timestamp_ms(starttime_ticks).unwrap();
        let capture = LiveCaptureSnapshot::new(
            Snapshot {
                audit_events: vec![audit_file(pid, start_ms + 1, &bound_norm)],
                ..Snapshot::empty("capture")
            },
            0,
        );
        let sample = LiveSample {
            procs: BTreeMap::from([(
                pid,
                ProcInfo {
                    pid,
                    comm: "codex".to_string(),
                    command: "codex".to_string(),
                    starttime_ticks,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };

        let top = live_view.build_top(&sample, Some(&capture), &session_snapshot, &options);
        assert_eq!(top.rows.len(), 1);
        assert_eq!(top.total_tokens, 30);
        let models = top
            .sections
            .iter()
            .find(|(title, _, _)| *title == "Models")
            .unwrap();
        assert_eq!(models.2, vec![("gpt-bound".to_string(), 30)]);
        let tools = top
            .sections
            .iter()
            .find(|(title, _, _)| *title == "Tools")
            .unwrap();
        assert_eq!(tools.2, vec![("BoundTool".to_string(), 1)]);
    }

    #[test]
    fn live_view_merges_recent_same_cwd_session_without_path_evidence() {
        let (_temp, path) = agent_native_sessions::create_temp_session_path("claude");
        let session = SessionRow {
            id: "local:claude:cwd".to_string(),
            agent_type: "claude".to_string(),
            start_timestamp_ms: now_ms().saturating_sub(10_000),
            end_timestamp_ms: Some(now_ms().saturating_sub(5_000)),
            total_tokens: 42,
            attributes: json!({
                "path": path.to_string_lossy(),
                "display_id": "claude:cwd",
                "cwd": "/work",
                "last_message_at": "2026-07-12T10:00:00Z",
                "subscription": {
                    "provider": "claude",
                    "observed_at": "2026-07-12T10:00:00Z",
                    "primary": { "used_percent": 25 }
                },
            }),
            ..Default::default()
        };
        let session_snapshot = Snapshot {
            sessions: vec![session],
            ..Snapshot::empty("test")
        };
        let options = TopOptions {
            pid: None,
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };

        let mut live_view = LiveView::default();
        let sample = LiveSample {
            procs: BTreeMap::from([(
                42,
                ProcInfo {
                    pid: 42,
                    comm: "claude".to_string(),
                    cwd: Some(PathBuf::from("/work")),
                    starttime_ticks: u64::MAX,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let top = live_view.build_top(&sample, None, &session_snapshot, &options);

        assert_eq!(top.rows.len(), 1);
        assert_eq!(top.rows[0].session, "claude:cwd");
        assert_eq!(top.rows[0].pid, Some(42));
        assert_eq!(top.rows[0].trace, "agent-native+proc+cwd_recent");
        assert_eq!(top.rows[0].tokens, Some(42));
        assert_eq!(
            top.rows[0]
                .subscription
                .as_ref()
                .and_then(|value| value.pointer("/primary/used_percent"))
                .and_then(serde_json::Value::as_i64),
            Some(25)
        );
        assert_eq!(
            top.rows[0].last_message_at.as_deref(),
            Some("2026-07-12T10:00:00Z")
        );
    }

    #[test]
    fn live_process_rows_split_nested_codex_exec_from_app_server() {
        let options = TopOptions {
            pid: None,
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let sample = LiveSample {
            procs: BTreeMap::from([
                (
                    1,
                    ProcInfo {
                        pid: 1,
                        comm: "node".to_string(),
                        command: "node /opt/node/bin/codex app-server --listen sock".to_string(),
                        ..Default::default()
                    },
                ),
                (
                    2,
                    ProcInfo {
                        pid: 2,
                        ppid: 1,
                        comm: "node".to_string(),
                        command: "node /opt/node/bin/codex exec -C /work hello".to_string(),
                        cwd: Some(PathBuf::from("/work")),
                        ..Default::default()
                    },
                ),
                (
                    3,
                    ProcInfo {
                        pid: 3,
                        ppid: 2,
                        comm: "codex".to_string(),
                        command: "/opt/node_modules/@openai/codex-linux-x64/bin/codex exec -C /work hello".to_string(),
                        cwd: Some(PathBuf::from("/work")),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };
        let children = sample.children_by_ppid();
        let rows = live_process_rows(&sample, None, &options, &children);
        let candidates = live_process_candidates(&sample, &rows, &children);

        assert_eq!(
            rows.iter()
                .filter_map(|row| row.pid.map(|pid| (pid, row.processes)))
                .collect::<Vec<_>>(),
            vec![(1, 1), (2, 2)]
        );
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| {
                    (
                        candidate.tree.root.pid,
                        candidate
                            .tree
                            .members
                            .iter()
                            .map(|key| key.pid)
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>(),
            vec![(1, vec![1]), (2, vec![2, 3])]
        );
    }

    #[test]
    fn guest_capture_gets_its_own_rows_and_never_joins_host_pids() {
        let event =
            |id: &str, pid: u32, audit_type: &str, action: &str| crate::model::AuditEventRow {
                sandbox_id: None,
                id: id.to_string(),
                timestamp_ms: 1,
                audit_type: audit_type.to_string(),
                pid: Some(pid),
                comm: Some("node".to_string()),
                subject: Some("/work/a".to_string()),
                action: Some(action.to_string()),
                target: None,
                status: Some("ok".to_string()),
                summary: None,
                details: json!({}),
                view_source: "view".to_string(),
                confidence: Some(0.75),
            };
        let node = |pid: u32, ppid: u32, comm: &str| crate::model::ProcessNodeRow {
            sandbox_id: None,
            id: format!("p{pid}"),
            pid,
            ppid: Some(ppid),
            root_pid: None,
            start_timestamp_ms: Some(1),
            end_timestamp_ms: None,
            comm: Some(comm.to_string()),
            command: None,
            argv: Vec::new(),
            cwd: None,
            exit_code: None,
            exit_signal: None,
            status: None,
            view_source: "view".to_string(),
            confidence: None,
        };
        // Guest: claude (40) spawned node (42), which opened a file twice.
        // Host: an unrelated claude whose child also has PID 42.
        let snapshot = Snapshot {
            process_nodes: vec![node(40, 1, "claude"), node(42, 40, "node")],
            audit_events: vec![
                event("e", 42, "process", "exec"),
                event("f1", 42, "file", "open"),
                event("f2", 42, "file", "open"),
            ],
            ..Snapshot::empty("capture")
        };
        let capture = LiveCaptureSnapshot::with_backend(snapshot, 0, "eBPF", "ebpf")
            .with_guest(Some("Lima VM default".to_string()));
        let sample = LiveSample {
            procs: BTreeMap::from([
                (
                    41,
                    ProcInfo {
                        pid: 41,
                        comm: "claude".to_string(),
                        starttime_ticks: 10,
                        ..Default::default()
                    },
                ),
                (
                    42,
                    ProcInfo {
                        pid: 42,
                        ppid: 41,
                        comm: "node".to_string(),
                        starttime_ticks: 11,
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };
        let options = TopOptions {
            pid: None,
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };

        let top = LiveView::default().build_top(
            &sample,
            Some(&capture),
            &Snapshot::empty("sessions"),
            &options,
        );

        let host = top.rows.iter().find(|row| row.pid == Some(41)).unwrap();
        assert_eq!((host.execs, host.files), (0, 0));
        assert!(!host.evidence().ebpf);
        let guest = top
            .rows
            .iter()
            .find(|row| row.session == "guest:40")
            .unwrap();
        assert_eq!(guest.pid, None);
        assert_eq!((guest.execs, guest.files, guest.processes), (1, 2, 1));
        assert_eq!(guest.command, "claude (Lima VM default)");
        assert!(guest.evidence().ebpf);
        assert_eq!(
            top.rows.iter().map(|row| row.unattributed).sum::<usize>(),
            0
        );
    }

    #[test]
    fn live_capture_snapshot_counts_events_by_pid() {
        let snapshot = Snapshot {
            audit_events: vec![crate::model::AuditEventRow {
                sandbox_id: None,
                id: "a".to_string(),
                timestamp_ms: 1,
                audit_type: "file".to_string(),
                pid: Some(42),
                comm: Some("codex".to_string()),
                subject: Some("/tmp/x".to_string()),
                action: Some("open".to_string()),
                target: None,
                status: Some("ok".to_string()),
                summary: None,
                details: json!({}),
                view_source: "view".to_string(),
                confidence: Some(0.75),
            }],
            ..Snapshot::empty("test")
        };

        let capture = LiveCaptureSnapshot::new(snapshot, 0);

        let by_pid = AuditCounters::by_pid(&capture.snapshot.audit_events);
        assert_eq!(by_pid.get(&42).unwrap().file_events, 1);
    }

    #[test]
    fn live_capture_attributes_exited_descendants_to_the_explicit_root() {
        // Above Linux's `pid_max` ceiling (4194304) and outside any Windows pid
        // space, so the live `/proc` re-read in `root_identity_matches` cannot
        // find a real process and the sample's own identity decides the answer.
        // A low pid such as 42 is not safe here: on a runner an early kernel
        // thread owns it, and when its starttime happens to equal the identity
        // this test asserts is stale, the live read overrides the sample.
        let root_pid = u32::MAX - 1;
        let child_pid = 100;
        let sample = LiveSample {
            procs: BTreeMap::from([(
                root_pid,
                ProcInfo {
                    pid: root_pid,
                    comm: "codex".to_string(),
                    starttime_ticks: 10,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let capture = LiveCaptureSnapshot::with_backend(
            Snapshot {
                audit_events: vec![
                    crate::model::AuditEventRow {
                        sandbox_id: None,
                        id: "exec-child".to_string(),
                        timestamp_ms: 2,
                        audit_type: "process".to_string(),
                        pid: Some(child_pid),
                        comm: Some("cmd.exe".to_string()),
                        subject: Some("cmd.exe".to_string()),
                        action: Some("exec".to_string()),
                        target: Some("cmd.exe".to_string()),
                        status: Some("observed".to_string()),
                        summary: None,
                        details: json!({"capture_root_pid": root_pid}),
                        view_source: "view".to_string(),
                        confidence: Some(0.75),
                    },
                    crate::model::AuditEventRow {
                        sandbox_id: None,
                        id: "exit-child".to_string(),
                        timestamp_ms: 3,
                        audit_type: "process".to_string(),
                        pid: Some(child_pid),
                        comm: Some("cmd.exe".to_string()),
                        subject: Some("cmd.exe".to_string()),
                        action: Some("exit".to_string()),
                        target: None,
                        status: Some("failure".to_string()),
                        summary: None,
                        details: json!({"capture_root_pid": root_pid}),
                        view_source: "view".to_string(),
                        confidence: Some(0.75),
                    },
                ],
                ..Snapshot::empty("capture")
            },
            0,
            "Windows ETW",
            "etw",
        )
        .with_root_identity(Some(root_pid), Some(10));
        let children = sample.children_by_ppid();
        let options = TopOptions {
            pid: Some(root_pid),
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let mut rows = live_process_rows(&sample, None, &options, &children);

        apply_live_capture(&mut rows, &sample, &capture, &children);

        assert_eq!(rows[0].execs, 1);
        assert_eq!(rows[0].exits, 1);
        assert_eq!(rows[0].failures, 1);
        assert!(rows[0].trace.split('+').any(|token| token == "etw"));
        assert_eq!(capture.stale_root_pid(&sample), None);

        let reused_root = capture.with_root_identity(Some(root_pid), Some(11));
        assert_eq!(reused_root.stale_root_pid(&sample), Some(root_pid));
        let mut reused_rows = live_process_rows(&sample, None, &options, &children);
        apply_live_capture(&mut reused_rows, &sample, &reused_root, &children);
        assert_eq!(reused_rows[0].execs, 0);
        assert_eq!(reused_rows[0].exits, 0);
        assert_eq!(reused_rows[0].failures, 0);
        assert!(!reused_rows[0].trace.split('+').any(|token| token == "etw"));
    }

    #[test]
    fn live_capture_keeps_a_root_row_after_the_root_exits() {
        let root_pid = 42;
        let child_pid = 100;
        let capture = LiveCaptureSnapshot::with_backend(
            Snapshot {
                audit_events: vec![
                    crate::model::AuditEventRow {
                        sandbox_id: None,
                        id: "present-root".to_string(),
                        timestamp_ms: 1,
                        audit_type: "process".to_string(),
                        pid: Some(root_pid),
                        comm: Some("codex.exe".to_string()),
                        subject: Some("codex.exe".to_string()),
                        action: Some("exec".to_string()),
                        target: Some("codex.exe".to_string()),
                        status: Some("observed".to_string()),
                        summary: None,
                        details: json!({"capture_root_pid": root_pid}),
                        view_source: "view".to_string(),
                        confidence: Some(0.75),
                    },
                    crate::model::AuditEventRow {
                        sandbox_id: None,
                        id: "exit-root".to_string(),
                        timestamp_ms: 2,
                        audit_type: "process".to_string(),
                        pid: Some(root_pid),
                        comm: Some("codex.exe".to_string()),
                        subject: Some("codex.exe".to_string()),
                        action: Some("exit".to_string()),
                        target: None,
                        status: Some("success".to_string()),
                        summary: None,
                        details: json!({"capture_root_pid": root_pid, "exit_code": 0}),
                        view_source: "view".to_string(),
                        confidence: Some(0.75),
                    },
                    crate::model::AuditEventRow {
                        sandbox_id: None,
                        id: "exec-child".to_string(),
                        timestamp_ms: 3,
                        audit_type: "process".to_string(),
                        pid: Some(child_pid),
                        comm: Some("cmd.exe".to_string()),
                        subject: Some("cmd.exe".to_string()),
                        action: Some("exec".to_string()),
                        target: Some("cmd.exe".to_string()),
                        status: Some("observed".to_string()),
                        summary: None,
                        details: json!({"capture_root_pid": root_pid}),
                        view_source: "view".to_string(),
                        confidence: Some(0.75),
                    },
                ],
                ..Snapshot::empty("capture")
            },
            0,
            "Windows ETW",
            "etw",
        )
        .with_root_identity(Some(root_pid), Some(10));
        let sample = LiveSample::default();
        let options = TopOptions {
            pid: Some(root_pid),
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let children = sample.children_by_ppid();
        let mut rows = live_process_rows(&sample, None, &options, &children);

        apply_live_capture(&mut rows, &sample, &capture, &children);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid, Some(root_pid));
        assert_eq!(rows[0].processes, 2);
        assert_eq!(rows[0].execs, 2);
        assert_eq!(rows[0].exits, 1);
        assert!(rows[0].command.contains("captured root exited"));
        assert_eq!(rows[0].state_label(), "history");
        assert!(rows[0].trace.split('+').any(|token| token == "etw"));
        assert_eq!(capture.stale_root_pid(&sample), None);
    }

    #[test]
    fn live_capture_keeps_root_evidence_ignored_by_the_projection() {
        let root_pid = 42;
        let capture =
            LiveCaptureSnapshot::with_backend(Snapshot::empty("capture"), 0, "Windows ETW", "etw")
                .with_root_identity(Some(root_pid), Some(10))
                .with_root_evidence(Some("codex.exe".to_string()), true);
        let sample = LiveSample::default();
        let options = TopOptions {
            pid: Some(root_pid),
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let children = sample.children_by_ppid();
        let mut rows = live_process_rows(&sample, None, &options, &children);

        apply_live_capture(&mut rows, &sample, &capture, &children);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid, Some(root_pid));
        assert_eq!(rows[0].execs, 0);
        assert_eq!(rows[0].state_label(), "history");
        assert!(rows[0].command.contains("codex.exe (captured root exited)"));
    }

    #[test]
    fn successful_child_exit_is_visible_etw_evidence() {
        let root_pid = 42;
        let child_pid = 100;
        let capture = LiveCaptureSnapshot::with_backend(
            Snapshot {
                audit_events: vec![crate::model::AuditEventRow {
                    sandbox_id: None,
                    id: "exit-child".to_string(),
                    timestamp_ms: 3,
                    audit_type: "process".to_string(),
                    pid: Some(child_pid),
                    comm: Some("cmd.exe".to_string()),
                    subject: Some("cmd.exe".to_string()),
                    action: Some("exit".to_string()),
                    target: None,
                    status: Some("success".to_string()),
                    summary: None,
                    details: json!({"capture_root_pid": root_pid, "exit_code": 0}),
                    view_source: "view".to_string(),
                    confidence: Some(0.75),
                }],
                ..Snapshot::empty("capture")
            },
            0,
            "Windows ETW",
            "etw",
        )
        .with_root_identity(Some(root_pid), Some(10));
        let sample = LiveSample {
            procs: BTreeMap::from([(
                root_pid,
                ProcInfo {
                    pid: root_pid,
                    comm: "codex".to_string(),
                    starttime_ticks: 10,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let options = TopOptions {
            pid: Some(root_pid),
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let children = sample.children_by_ppid();
        let mut rows = live_process_rows(&sample, None, &options, &children);

        apply_live_capture(&mut rows, &sample, &capture, &children);

        assert_eq!(rows[0].exits, 1);
        assert_eq!(rows[0].failures, 0);
        assert!(rows[0].trace.split('+').any(|token| token == "etw"));
    }

    #[test]
    fn live_view_includes_capture_network_section() {
        let options = TopOptions {
            pid: None,
            comm: None,
            sort: "cpu".to_string(),
            view: "network".to_string(),
        };
        let sample = LiveSample {
            procs: BTreeMap::from([(
                42,
                ProcInfo {
                    pid: 42,
                    comm: "codex".to_string(),
                    starttime_ticks: 10,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let capture = LiveCaptureSnapshot::new(
            Snapshot {
                audit_events: vec![crate::model::AuditEventRow {
                    sandbox_id: None,
                    id: "net-1".to_string(),
                    timestamp_ms: 1,
                    audit_type: "network".to_string(),
                    pid: Some(42),
                    comm: Some("codex".to_string()),
                    subject: Some("codex".to_string()),
                    action: Some("NET_CONNECT".to_string()),
                    target: Some("api.example.test:443".to_string()),
                    status: Some("observed".to_string()),
                    summary: None,
                    details: json!({}),
                    view_source: "view".to_string(),
                    confidence: Some(0.75),
                }],
                ..Snapshot::empty("capture")
            },
            0,
        );

        let mut live_view = LiveView::default();
        let top = live_view.build_top(&sample, Some(&capture), &Snapshot::empty("local"), &options);

        assert_eq!(top.rows[0].network, 1);
        let network = top
            .sections
            .iter()
            .find(|(title, _, _)| *title == "Network")
            .unwrap();
        assert_eq!(network.2, vec![("api.example.test:443".to_string(), 1)]);
    }

    #[test]
    fn live_overview_does_not_add_capture_totals_to_agent_native_totals() {
        let options = TopOptions {
            pid: None,
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let sample = LiveSample::default();
        let mut local = Snapshot::empty("agent-native");
        local.summary.view_events = 12;
        local.summary.llm_calls = 4;
        local.summary.total_tokens = 100;
        let mut captured = Snapshot::empty("capture");
        captured.summary.view_events = 5;
        captured.summary.llm_calls = 2;
        captured.summary.total_tokens = 40;
        let capture = LiveCaptureSnapshot::new(captured, 0);

        let mut live_view = LiveView::default();
        let top = live_view.build_top(&sample, Some(&capture), &local, &options);

        assert_eq!(top.view_events, 12);
        assert_eq!(top.llm_calls, 4);
        assert_eq!(top.total_tokens, 100);
    }

    #[test]
    fn live_overview_uses_capture_totals_when_native_counters_are_empty() {
        let options = TopOptions {
            pid: None,
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let sample = LiveSample::default();
        let mut captured = Snapshot::empty("capture");
        captured.summary.view_events = 5;
        captured.summary.llm_calls = 2;
        captured.summary.total_tokens = 40;
        let capture = LiveCaptureSnapshot::new(captured, 0);

        let mut live_view = LiveView::default();
        let top = live_view.build_top(
            &sample,
            Some(&capture),
            &Snapshot::empty("agent-native"),
            &options,
        );

        assert_eq!(top.view_events, 5);
        assert_eq!(top.llm_calls, 2);
        assert_eq!(top.total_tokens, 40);
    }

    #[test]
    fn live_overview_does_not_mix_native_and_capture_counter_sources() {
        let options = TopOptions {
            pid: None,
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let sample = LiveSample::default();
        let mut local = Snapshot::empty("agent-native");
        local.summary.view_events = 12;
        local.summary.llm_calls = 4;
        let mut captured = Snapshot::empty("capture");
        captured.summary.view_events = 5;
        captured.summary.llm_calls = 2;
        captured.summary.total_tokens = 40;
        let capture = LiveCaptureSnapshot::new(captured, 0);

        let mut live_view = LiveView::default();
        let top = live_view.build_top(&sample, Some(&capture), &local, &options);

        assert_eq!(top.view_events, 12);
        assert_eq!(top.llm_calls, 4);
        assert_eq!(top.total_tokens, 0);
    }

    #[test]
    fn ebpf_paths_use_latest_current_process_session_file_audit() {
        let pid = std::process::id();
        let starttime_ticks = procfs::process_starttime_ticks(pid).unwrap();
        let key = procfs::ProcessKey {
            pid,
            starttime_ticks,
        };
        let start_ms = procfs::process_start_timestamp_ms(starttime_ticks).unwrap();
        let (_temp_first, first_path) = agent_native_sessions::create_temp_session_path("codex");
        let (_temp_latest, latest_path) = agent_native_sessions::create_temp_session_path("codex");
        let first_path = agent_session::normalize_session_log_path(&first_path);
        let latest_path = agent_session::normalize_session_log_path(&latest_path);
        let capture = LiveCaptureSnapshot::new(
            Snapshot {
                audit_events: vec![
                    audit_file(pid, start_ms.saturating_sub(1), &latest_path),
                    audit_file(pid, start_ms, &first_path),
                    audit_file(pid, start_ms + 1, "/tmp/project.rs"),
                    audit_file(pid, start_ms + 2, &latest_path),
                    audit_file(pid, start_ms + 3, "/tmp/project-later.rs"),
                ],
                ..Snapshot::empty("test")
            },
            0,
        );
        let tree = procfs::ProcessTree {
            root: key,
            members: vec![key],
        };

        let paths = ebpf_paths_by_process(&capture, &[tree]);

        assert_eq!(paths.get(&key).unwrap(), &latest_path);
    }

    fn audit_file(
        pid: u32,
        timestamp_ms: u64,
        target: impl AsRef<std::path::Path>,
    ) -> crate::model::AuditEventRow {
        crate::model::AuditEventRow {
            sandbox_id: None,
            id: format!("audit-{timestamp_ms}"),
            timestamp_ms,
            audit_type: "file".to_string(),
            pid: Some(pid),
            comm: Some("codex".to_string()),
            subject: Some("codex".to_string()),
            action: Some("write".to_string()),
            target: Some(target.as_ref().to_string_lossy().to_string()),
            status: Some("observed".to_string()),
            summary: None,
            details: json!({}),
            view_source: "view".to_string(),
            confidence: Some(0.75),
        }
    }

    #[test]
    fn windows_etw_network_events_populate_row_and_section_and_respect_stale_root_pid() {
        let root_pid = 42;
        let child_pid = 100;
        let snapshot = Snapshot {
            audit_events: vec![
                crate::model::AuditEventRow {
                    sandbox_id: None,
                    id: "net-connect".to_string(),
                    timestamp_ms: 2,
                    audit_type: "network".to_string(),
                    pid: Some(child_pid),
                    comm: Some("curl.exe".to_string()),
                    subject: Some("curl.exe".to_string()),
                    action: Some("NET_CONNECT".to_string()),
                    target: Some("93.184.216.34:443".to_string()),
                    status: Some("observed".to_string()),
                    summary: None,
                    details: json!({
                        "capture_root_pid": root_pid,
                        "process_instance_id": 2
                    }),
                    view_source: "view".to_string(),
                    confidence: Some(0.75),
                },
                crate::model::AuditEventRow {
                    sandbox_id: None,
                    id: "net-udp".to_string(),
                    timestamp_ms: 3,
                    audit_type: "network".to_string(),
                    pid: Some(child_pid),
                    comm: Some("curl.exe".to_string()),
                    subject: Some("curl.exe".to_string()),
                    action: Some("NET_UDP_SEND".to_string()),
                    target: Some("8.8.8.8:53".to_string()),
                    status: Some("observed".to_string()),
                    summary: None,
                    details: json!({
                        "capture_root_pid": root_pid,
                        "process_instance_id": 2
                    }),
                    view_source: "view".to_string(),
                    confidence: Some(0.75),
                },
            ],
            ..Snapshot::empty("capture")
        };
        let capture =
            LiveCaptureSnapshot::with_backend(snapshot.clone(), 0, "Windows ETW", "etw")
                .with_root_identity(Some(root_pid), Some(10))
                .with_root_evidence(Some("codex.exe".to_string()), false);
        let sample = LiveSample {
            procs: BTreeMap::from([(
                root_pid,
                ProcInfo {
                    pid: root_pid,
                    comm: "codex.exe".to_string(),
                    starttime_ticks: 10,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let options = TopOptions {
            pid: Some(root_pid),
            comm: None,
            sort: "cpu".to_string(),
            view: "network".to_string(),
        };

        let mut live_view = LiveView::default();
        let top = live_view.build_top(&sample, Some(&capture), &Snapshot::empty("local"), &options);
        assert_eq!(top.rows[0].network, 2);
        assert!(top.rows[0].trace.split('+').any(|token| token == "etw"));
        let network_section = top
            .sections
            .iter()
            .find(|(title, _, _)| *title == "Network")
            .unwrap();
        assert_eq!(network_section.2.len(), 2);

        // Exited root still retains attributed descendant network evidence.
        let exited_top = live_view.build_top(
            &LiveSample::default(),
            Some(&capture),
            &Snapshot::empty("local"),
            &options,
        );
        assert_eq!(exited_top.rows.len(), 1);
        assert_eq!(exited_top.rows[0].network, 2);
        assert!(exited_top
            .sections
            .iter()
            .any(|(title, _, items)| *title == "Network" && items.len() == 2));

        // Reused root PID must withhold both row network counts and captured Network section.
        let stale_capture =
            LiveCaptureSnapshot::with_backend(snapshot, 0, "Windows ETW", "etw")
                .with_root_identity(Some(root_pid), Some(99))
                .with_root_evidence(Some("old.exe".to_string()), false);
        let stale_top = live_view.build_top(
            &sample,
            Some(&stale_capture),
            &Snapshot::empty("local"),
            &options,
        );
        assert_eq!(stale_top.rows[0].network, 0);
        assert!(!stale_top.rows[0].trace.split('+').any(|token| token == "etw"));
        assert!(
            stale_top
                .sections
                .iter()
                .find(|(title, _, _)| *title == "Network")
                .is_none_or(|(_, _, items)| items.is_empty())
        );
    }

    #[test]
    fn windows_etw_file_events_populate_row_section_failures_and_respect_stale_root_pid() {
        let root_pid = 42;
        let child_pid = 100;
        let snapshot = Snapshot {
            audit_events: vec![
                crate::model::AuditEventRow {
                    sandbox_id: None,
                    id: "file-create".to_string(),
                    timestamp_ms: 2,
                    audit_type: "file".to_string(),
                    pid: Some(child_pid),
                    comm: Some("codex.exe".to_string()),
                    subject: Some("codex.exe".to_string()),
                    action: Some("create".to_string()),
                    target: Some(r"C:\repo\a.txt".to_string()),
                    status: Some("success".to_string()),
                    summary: Some(r"file create C:\repo\a.txt (success)".to_string()),
                    details: json!({
                        "capture_root_pid": root_pid,
                        "process_instance_id": 2
                    }),
                    view_source: "view".to_string(),
                    confidence: Some(0.75),
                },
                crate::model::AuditEventRow {
                    sandbox_id: None,
                    id: "file-fail".to_string(),
                    timestamp_ms: 3,
                    audit_type: "file".to_string(),
                    pid: Some(child_pid),
                    comm: Some("codex.exe".to_string()),
                    subject: Some("codex.exe".to_string()),
                    action: Some("delete".to_string()),
                    target: Some(r"C:\repo\locked.txt".to_string()),
                    status: Some("failure".to_string()),
                    summary: Some(r"file delete C:\repo\locked.txt (failure: 0xC0000121)".to_string()),
                    details: json!({
                        "capture_root_pid": root_pid,
                        "process_instance_id": 2
                    }),
                    view_source: "view".to_string(),
                    confidence: Some(0.75),
                },
            ],
            ..Snapshot::empty("capture")
        };
        let capture =
            LiveCaptureSnapshot::with_backend(snapshot.clone(), 0, "Windows ETW", "etw")
                .with_root_identity(Some(root_pid), Some(10))
                .with_root_evidence(Some("codex.exe".to_string()), false);
        let sample = LiveSample {
            procs: BTreeMap::from([(
                root_pid,
                ProcInfo {
                    pid: root_pid,
                    comm: "codex.exe".to_string(),
                    starttime_ticks: 10,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let options = TopOptions {
            pid: Some(root_pid),
            comm: None,
            sort: "cpu".to_string(),
            view: "files".to_string(),
        };

        let mut live_view = LiveView::default();
        let top = live_view.build_top(&sample, Some(&capture), &Snapshot::empty("local"), &options);
        assert_eq!(top.rows[0].files, 2);
        assert_eq!(top.rows[0].failures, 1);
        assert_eq!(
            top.failures,
            vec![r"file delete C:\repo\locked.txt (failure: 0xC0000121)".to_string()]
        );
        let file_section = top
            .sections
            .iter()
            .find(|(title, _, _)| *title == "Files")
            .unwrap();
        assert_eq!(file_section.2.len(), 2);

        let stale_capture =
            LiveCaptureSnapshot::with_backend(snapshot, 0, "Windows ETW", "etw")
                .with_root_identity(Some(root_pid), Some(99))
                .with_root_evidence(Some("old.exe".to_string()), false);
        let stale_top = live_view.build_top(
            &sample,
            Some(&stale_capture),
            &Snapshot::empty("local"),
            &options,
        );
        assert_eq!(stale_top.rows[0].files, 0);
        assert_eq!(stale_top.rows[0].failures, 0);
        assert!(stale_top.failures.is_empty());
        assert!(
            stale_top
                .sections
                .iter()
                .find(|(title, _, _)| *title == "Files")
                .is_none_or(|(_, _, items)| items.is_empty())
        );
    }

    #[test]
    fn family_aggregation_preserves_process_exits_and_guest_counts_file_failures() {
        let mut exit_ev = crate::model::AuditEventRow {
            sandbox_id: None,
            id: "exit-1".to_string(),
            timestamp_ms: 10,
            audit_type: "process".to_string(),
            pid: Some(42),
            comm: Some("node".to_string()),
            subject: Some("node".to_string()),
            action: Some("exit".to_string()),
            target: None,
            status: Some("success".to_string()),
            summary: None,
            details: serde_json::json!({}),
            view_source: "view".to_string(),
            confidence: Some(0.9),
        };
        let local_snap = Snapshot {
            audit_events: vec![exit_ev.clone()],
            ..Snapshot::empty("capture")
        };
        let capture = LiveCaptureSnapshot::with_backend(local_snap, 0, "eBPF", "ebpf");
        let sample = LiveSample {
            procs: BTreeMap::from([
                (
                    41,
                    ProcInfo {
                        pid: 41,
                        comm: "claude".to_string(),
                        starttime_ticks: 10,
                        ..Default::default()
                    },
                ),
                (
                    42,
                    ProcInfo {
                        pid: 42,
                        ppid: 41,
                        comm: "node".to_string(),
                        starttime_ticks: 11,
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };
        let options = TopOptions {
            pid: None,
            comm: None,
            sort: "cpu".to_string(),
            view: "all".to_string(),
        };
        let top = LiveView::default().build_top(
            &sample,
            Some(&capture),
            &Snapshot::empty("sessions"),
            &options,
        );
        let row = top.rows.iter().find(|r| r.pid == Some(41)).unwrap();
        assert_eq!(row.exits, 1, "successful child exit must appear on parent family row");
        assert_eq!(row.failures, 0);

        exit_ev.audit_type = "file".to_string();
        exit_ev.action = Some("write".to_string());
        exit_ev.status = Some("failure".to_string());
        exit_ev.target = Some("/workspace/out.txt".to_string());
        let guest_snap = Snapshot {
            audit_events: vec![exit_ev],
            ..Snapshot::empty("capture")
        };
        let guest_cap = LiveCaptureSnapshot::with_backend(guest_snap, 0, "eBPF", "ebpf")
            .with_guest(Some("Lima VM default".to_string()));
        let top_guest = LiveView::default().build_top(
            &sample,
            Some(&guest_cap),
            &Snapshot::empty("sessions"),
            &options,
        );
        let guest = top_guest
            .rows
            .iter()
            .find(|r| r.session == "guest:42")
            .unwrap();
        assert_eq!(guest.files, 1);
        assert_eq!(guest.failures, 1);
    }
}
