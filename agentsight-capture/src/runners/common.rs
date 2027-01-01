// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use super::{EventStream, Runner, RunnerError};
use crate::analyzers::Analyzer;
use crate::event::Event;
use crate::shutdown;
use async_trait::async_trait;
use futures::stream::{Stream, StreamExt};
use log::debug;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::oneshot;

const SSL_READY_MARKER: &str = "AGENTSIGHT_SSL_READY";
const STDIOCAP_READY_MARKER: &str = "AGENTSIGHT_STDIOCAP_READY";

/// Readiness marker a probe prints on stderr once its probes are attached, or
/// `None` for probes that do not report one.
fn probe_ready_marker(runner_name: Option<&str>, binary_path: &str) -> Option<&'static str> {
    let marker = match runner_name {
        Some("SSL") => SSL_READY_MARKER,
        Some("Stdio") => STDIOCAP_READY_MARKER,
        _ => return None,
    };
    // Direct `cargo build` can still embed the older vendored loader. Keep
    // its startup delay until `make build` refreshes the bundled BPF binary.
    let reported = std::fs::read(binary_path).is_ok_and(|bytes| {
        bytes
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
    });
    reported.then_some(marker)
}

/// Type alias for JSON stream
pub type JsonStream = Pin<Box<dyn Stream<Item = serde_json::Value> + Send>>;
const RUNNER_ERROR_TYPE: &str = "runner_error";

fn shutdown_json_stream() -> JsonStream {
    Box::pin(futures::stream::empty())
}

fn preview_line(line: &str, max_chars: usize) -> String {
    let mut chars = line.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

fn runner_label(runner_name: Option<&str>, binary_path: &str) -> String {
    runner_name.map(str::to_string).unwrap_or_else(|| {
        Path::new(binary_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("binary")
            .to_string()
    })
}

fn runner_startup_exit_message(
    label: &str,
    status: impl std::fmt::Display,
    needs_sudo: bool,
) -> String {
    let mut message = format!("{label} exited during startup with {status}");
    if needs_sudo {
        message.push_str(
            "; probe sudo is non-interactive, so run AgentSight with sudo or authenticate first with `sudo -v`",
        );
    }
    message
}

fn runner_error_json(runner: &str, message: String) -> serde_json::Value {
    let timestamp = current_boot_time_ns();
    serde_json::json!({
        "timestamp": timestamp,
        "timestamp_ns": timestamp,
        "pid": 0,
        "comm": runner,
        "type": RUNNER_ERROR_TYPE,
        "message": message,
    })
}

pub fn runner_error_from_event(event: &Event) -> Option<RunnerError> {
    (event.data.get("type").and_then(|v| v.as_str()) == Some(RUNNER_ERROR_TYPE)).then(|| {
        RunnerError::from(
            event
                .data
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("runner failed")
                .to_string(),
        )
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn set_parent_death_signal(_expected_parent: libc::pid_t) -> std::io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn set_parent_death_signal(expected_parent: libc::pid_t) -> std::io::Result<()> {
    // A probe runs in its own process group, so a SIGKILL of AgentSight does
    // not reach it. Ask the kernel to send SIGTERM when the parent dies.
    let rc = unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // The parent may have died between fork and prctl; in that case the
    // death signal was not delivered to this child, so check it here.
    if unsafe { libc::getppid() } != expected_parent {
        return Err(std::io::Error::other("parent exited before probe setup"));
    }
    Ok(())
}

struct ProbeProcessGuard {
    pgid: Option<u32>,
    needs_sudo: bool,
}

impl ProbeProcessGuard {
    fn new(pid: Option<u32>, needs_sudo: bool) -> Self {
        Self {
            pgid: pid,
            needs_sudo,
        }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }

    fn terminate(&mut self) {
        let Some(pgid) = self.pgid.take() else {
            return;
        };
        if self.needs_sudo {
            let _ = std::process::Command::new("sudo")
                .args(["-n", "kill", "-TERM", "--", &format!("-{pgid}")])
                .status();
        } else {
            terminate_process_group(pgid);
        }
    }
}

#[cfg(unix)]
fn terminate_process_group(pgid: u32) {
    unsafe {
        libc::killpg(pgid as libc::pid_t, libc::SIGTERM);
    }
}

#[cfg(not(unix))]
fn terminate_process_group(_pgid: u32) {}

#[cfg(unix)]
fn needs_sudo() -> bool {
    unsafe { libc::geteuid() != 0 }
}

#[cfg(not(unix))]
fn needs_sudo() -> bool {
    false
}

impl Drop for ProbeProcessGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

pub fn current_boot_time_ns() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|uptime| uptime.split_whitespace().next()?.parse::<f64>().ok())
        .map(|secs| (secs * 1_000_000_000.0) as u64)
        .unwrap_or(0)
}

pub fn parse_error_event(
    runner: &'static str,
    raw: serde_json::Value,
    reason: impl Into<String>,
    errors: &AtomicU64,
) -> Event {
    let timestamp = raw
        .get("timestamp_ns")
        .or_else(|| raw.get("timestamp"))
        .and_then(|v| v.as_u64())
        .unwrap_or_else(current_boot_time_ns);
    let pid = raw
        .get("pid")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .unwrap_or(0);
    let comm = raw
        .get("comm")
        .and_then(|v| v.as_str())
        .unwrap_or(runner)
        .to_string();
    let count = errors.fetch_add(1, Ordering::Relaxed) + 1;

    Event::new_with_timestamp(
        timestamp,
        "diagnostic".to_string(),
        pid,
        comm,
        serde_json::json!({
            "type": "runner_parse_error",
            "runner": runner,
            "reason": reason.into(),
            "parse_error_count": count,
            "raw": raw,
        }),
    )
}

pub fn parse_json_event(
    runner: &'static str,
    timestamp_field: &'static str,
    raw: serde_json::Value,
    errors: &AtomicU64,
) -> Event {
    let Some(timestamp) = raw.get(timestamp_field).and_then(|v| v.as_u64()) else {
        return parse_error_event(runner, raw, format!("missing {timestamp_field}"), errors);
    };
    let Some(pid) = raw.get("pid").and_then(|v| v.as_u64()).map(|v| v as u32) else {
        return parse_error_event(runner, raw, "missing pid", errors);
    };
    let Some(comm) = raw.get("comm").and_then(|v| v.as_str()).map(str::to_string) else {
        return parse_error_event(runner, raw, "missing comm", errors);
    };

    Event::new_with_timestamp(timestamp, runner.to_string(), pid, comm, raw)
}

/// Common binary executor for runners - now supports streaming
pub struct BinaryExecutor {
    binary_path: String,
    additional_args: Vec<String>,
    runner_name: Option<String>,
    command_prefix: Vec<String>,
}

/// Program and arguments that start a probe. A non-empty `prefix` runs the
/// probe through another command (for example `limactl shell <vm> -- sudo -n`),
/// which then owns privilege handling, so local sudo is not added.
fn probe_command_argv(
    prefix: &[String],
    needs_sudo: bool,
    binary_path: &str,
    args: &[String],
) -> Vec<String> {
    let mut argv = Vec::with_capacity(prefix.len() + args.len() + 3);
    if !prefix.is_empty() {
        argv.extend(prefix.iter().cloned());
    } else if needs_sudo {
        argv.push("sudo".to_string());
        argv.push("-n".to_string());
    }
    argv.push(binary_path.to_string());
    argv.extend(args.iter().cloned());
    argv
}

impl BinaryExecutor {
    pub fn new(binary_path: String) -> Self {
        Self {
            binary_path,
            additional_args: Vec::new(),
            runner_name: None,
            command_prefix: Vec::new(),
        }
    }

    /// Run the probe through `prefix` instead of spawning it directly. The
    /// binary path then names the probe as the prefix command sees it.
    pub fn with_command_prefix(mut self, prefix: Vec<String>) -> Self {
        self.command_prefix = prefix;
        self
    }

    /// Program and arguments this executor starts.
    pub fn command_argv(&self) -> Vec<String> {
        probe_command_argv(
            &self.command_prefix,
            self.command_prefix.is_empty() && needs_sudo(),
            &self.binary_path,
            &self.additional_args,
        )
    }

    pub fn with_args(mut self, args: &[String]) -> Self {
        self.additional_args = args.to_vec();
        self
    }

    pub fn set_args(&mut self, args: &[String]) {
        self.additional_args = args.to_vec();
    }

    pub fn with_runner_name(mut self, name: String) -> Self {
        self.runner_name = Some(name);
        self
    }

    /// Execute binary and get raw JSON stream.
    /// When not running as root, automatically wraps the command with `sudo` so
    /// eBPF programs get the privileges they need while the parent process
    /// (and the user's agent) stay unprivileged.
    pub async fn get_json_stream(&self) -> Result<JsonStream, RunnerError> {
        if shutdown::requested() {
            return Ok(shutdown_json_stream());
        }
        // With a command prefix the probe runs elsewhere (inside a VM), so
        // local sudo and process-group signalling through sudo do not apply.
        let needs_sudo = self.command_prefix.is_empty() && needs_sudo();
        let argv = probe_command_argv(
            &self.command_prefix,
            needs_sudo,
            &self.binary_path,
            &self.additional_args,
        );
        log::info!("Executing binary: {}", argv.join(" "));

        let mut cmd = TokioCommand::new(&argv[0]);
        cmd.args(&argv[1..]);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(unix)]
        {
            let expected_parent = std::process::id() as libc::pid_t;
            unsafe {
                cmd.pre_exec(move || set_parent_death_signal(expected_parent));
            }
        }

        let mut child = cmd.spawn().map_err(|e| {
            Box::new(std::io::Error::other(format!(
                "Failed to start binary: {}",
                e
            ))) as RunnerError
        })?;

        let stdout = child.stdout.take().ok_or_else(|| {
            Box::new(std::io::Error::other("Failed to get stdout")) as RunnerError
        })?;

        let stderr = child.stderr.take().ok_or_else(|| {
            Box::new(std::io::Error::other("Failed to get stderr")) as RunnerError
        })?;

        let child_pid = child.id();
        if let Some(pid) = child_pid {
            debug!("Binary started with PID: Some({})", pid);
        }

        // Clone needed data for the stream
        let runner_name = self.runner_name.clone();
        let binary_path = self.binary_path.clone();
        let label = runner_label(runner_name.as_deref(), &binary_path);

        // Wait for the probe's readiness marker before releasing a launched
        // client, or before a caller acts on a running capture. A fixed delay
        // can expire while a large static binary is still being scanned for
        // probe offsets, and an unannounced attach window loses events.
        let ready_marker = probe_ready_marker(runner_name.as_deref(), &self.binary_path);
        let wait_for_ready = ready_marker.is_some();
        let (ready_tx, ready_rx) = oneshot::channel();
        let stderr_label = label.clone();
        tokio::spawn(async move {
            let mut stderr_reader = BufReader::new(stderr);
            let mut stderr_line = String::new();
            let mut ready_tx = Some(ready_tx);

            loop {
                stderr_line.clear();
                match stderr_reader.read_line(&mut stderr_line).await {
                    Ok(0) => {
                        // EOF reached
                        break;
                    }
                    Ok(_) => {
                        let trimmed = stderr_line.trim();
                        if Some(trimmed) == ready_marker {
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(());
                            }
                            continue;
                        }

                        if !trimmed.is_empty() {
                            log::warn!("[{}] STDERR: {}", stderr_label, trimmed);
                        }
                    }
                    Err(e) => {
                        if e.kind() != std::io::ErrorKind::UnexpectedEof {
                            log::warn!("Error reading stderr: {}", e);
                        }
                        break;
                    }
                }
            }
        });

        let startup_delay_ms = if wait_for_ready {
            None
        } else if self
            .additional_args
            .iter()
            .any(|arg| arg == "--binary-path")
        {
            Some(1500)
        } else if needs_sudo {
            Some(200)
        } else {
            None
        };
        if let Some(delay_ms) = startup_delay_ms {
            tokio::select! {
                biased;
                _ = shutdown::wait() => {
                    ProbeProcessGuard::new(child.id(), needs_sudo).terminate();
                    return Ok(shutdown_json_stream());
                }
                _ = tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)) => {}
            }
            if let Some(status) = child.try_wait()? {
                let label = runner_name.as_deref().unwrap_or("binary");
                return Err(RunnerError::from(runner_startup_exit_message(
                    label, status, needs_sudo,
                )));
            }
        }

        if wait_for_ready {
            let marker_label = runner_name.as_deref().unwrap_or("binary");
            let ready = tokio::select! {
                biased;
                _ = shutdown::wait() => None,
                result = tokio::time::timeout(tokio::time::Duration::from_secs(10), ready_rx) => Some(result),
            };
            match ready {
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(_))) => {
                    let status = child.try_wait()?;
                    if status.is_none() {
                        ProbeProcessGuard::new(child.id(), needs_sudo).terminate();
                    }
                    return Err(RunnerError::from(match status {
                        Some(status) => {
                            runner_startup_exit_message(marker_label, status, needs_sudo)
                        }
                        None => format!(
                            "{marker_label} probe closed stderr before reporting readiness"
                        ),
                    }));
                }
                Some(Err(_)) => {
                    ProbeProcessGuard::new(child.id(), needs_sudo).terminate();
                    return Err(RunnerError::from(format!(
                        "{marker_label} probe did not report readiness within 10 seconds"
                    )));
                }
                None => {
                    ProbeProcessGuard::new(child.id(), needs_sudo).terminate();
                    return Ok(shutdown_json_stream());
                }
            }
        }

        let stream = async_stream::stream! {
            let mut guard = ProbeProcessGuard::new(child_pid, needs_sudo);
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            let mut line_count = 0;

            debug!("Reading from binary stdout");

            loop {
                if shutdown::requested() {
                    break;
                }
                line.clear();

                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) => {
                        debug!("Binary stdout closed (EOF)");
                        break;
                    }
                    Ok(_) => {
                        line_count += 1;
                        let decoded = String::from_utf8_lossy(&line);
                        let trimmed = decoded.trim();

                        if !trimmed.is_empty() {
                            debug!("Line {}: {}", line_count, preview_line(trimmed, 100));

                            // Try to parse as JSON
                            if trimmed.starts_with('{') && trimmed.ends_with('}') {
                                match serde_json::from_str::<serde_json::Value>(trimmed) {
                                    Ok(json_value) => {
                                        debug!("Parsed JSON value");
                                        yield json_value;
                                    }
                                    Err(e) => {
                                        log::warn!("Failed to parse JSON from line {}: {} - Line: {}",
                                            line_count, e,
                                            preview_line(trimmed, 200)
                                        );
                                    }
                                }
                            } else {
                                // Check if this might be a stderr message or debug output
                                if trimmed.contains("error") || trimmed.contains("warn") ||
                                   trimmed.contains("failed") || trimmed.contains("Error:") {
                                    log::warn!("Possible error message from binary at line {}: {}",
                                        line_count, trimmed);
                                } else {
                                    log::warn!("Skipping non-JSON line {} from binary: {}",
                                        line_count,
                                        preview_line(trimmed, 100)
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::Interrupted {
                            // Retry on interrupted system calls
                            log::debug!("Read interrupted, retrying...");
                            continue;
                        } else {
                            log::warn!("Error reading from binary: {} (kind: {:?})", e, e.kind());
                            break;
                        }
                    }
                }
            }

            log::info!("Terminating binary process");

            // Terminate the child process
            guard.terminate();
            if let Err(e) = child.kill().await {
                log::warn!("Failed to kill binary process: {}", e);
            }

            // Wait for process to finish
            match child.wait().await {
                Ok(status) => {
                    debug!("Binary process terminated with status: {}", status);
                    guard.disarm();
                    if !status.success() {
                        yield runner_error_json(&label, format!("{label} exited with {status}"));
                    }
                }
                Err(e) => {
                    yield runner_error_json(&label, format!("failed to wait for {label}: {e}"));
                }
            }
        };

        Ok(Box::pin(stream))
    }
}

/// Common analyzer processor for runners
pub struct AnalyzerProcessor;

impl AnalyzerProcessor {
    /// Process events through a chain of analyzers
    pub async fn process_through_analyzers(
        mut stream: EventStream,
        analyzers: &mut [Box<dyn Analyzer>],
    ) -> Result<EventStream, RunnerError> {
        for analyzer in analyzers.iter_mut() {
            stream = analyzer.process(stream).await?;
        }
        Ok(stream)
    }
}

pub struct BinaryRunner {
    analyzers: Vec<Box<dyn Analyzer>>,
    executor: BinaryExecutor,
    source: &'static str,
    timestamp_field: &'static str,
}

impl BinaryRunner {
    pub fn new(
        runner_name: &str,
        source: &'static str,
        timestamp_field: &'static str,
        binary_path: impl AsRef<Path>,
    ) -> Self {
        Self {
            analyzers: Vec::new(),
            executor: BinaryExecutor::new(binary_path.as_ref().to_string_lossy().into_owned())
                .with_runner_name(runner_name.to_string()),
            source,
            timestamp_field,
        }
    }

    pub fn ssl(binary_path: impl AsRef<Path>) -> Self {
        Self::new("SSL", "ssl", "timestamp_ns", binary_path)
    }

    pub fn stdio(binary_path: impl AsRef<Path>) -> Self {
        Self::new("Stdio", "stdio", "timestamp_ns", binary_path)
    }

    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let args: Vec<_> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
        self.executor = self.executor.with_args(&args);
        self
    }
}

#[async_trait]
impl Runner for BinaryRunner {
    async fn run(&mut self) -> Result<EventStream, RunnerError> {
        let json_stream = self.executor.get_json_stream().await?;
        let errors = Arc::new(AtomicU64::new(0));
        let source = self.source;
        let ts_field = self.timestamp_field;
        let stream = json_stream.map(move |v| parse_json_event(source, ts_field, v, &errors));
        AnalyzerProcessor::process_through_analyzers(Box::pin(stream), &mut self.analyzers).await
    }

    fn add_analyzer(mut self, analyzer: Box<dyn Analyzer>) -> Self {
        self.analyzers.push(analyzer);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_argv_adds_sudo_only_without_a_prefix() {
        let args = vec!["-m".to_string(), "1".to_string()];
        assert_eq!(
            probe_command_argv(&[], false, "/p", &args),
            ["/p", "-m", "1"]
        );
        assert_eq!(
            probe_command_argv(&[], true, "/p", &args),
            ["sudo", "-n", "/p", "-m", "1"]
        );
        let prefix: Vec<String> = ["limactl", "shell", "vm", "--", "sudo", "-n"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            probe_command_argv(&prefix, true, "/opt/process", &args),
            [
                "limactl",
                "shell",
                "vm",
                "--",
                "sudo",
                "-n",
                "/opt/process",
                "-m",
                "1"
            ]
        );
    }

    #[test]
    fn sudo_startup_exit_message_names_noninteractive_sudo() {
        let message = runner_startup_exit_message("Process", "exit status: 1", true);
        assert!(message.contains("Process exited during startup with exit status: 1"));
        assert!(message.contains("sudo -v"));
        assert!(message.contains("non-interactive"));
    }

    #[test]
    fn non_sudo_startup_exit_message_stays_short() {
        let message = runner_startup_exit_message("Process", "exit status: 1", false);
        assert_eq!(message, "Process exited during startup with exit status: 1");
    }

    #[test]
    fn stdio_without_marker_keeps_startup_delay() {
        // A binary that predates the marker must keep the old fixed delay
        // instead of waiting out the 10s readiness timeout on every start.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stdiocap");
        std::fs::write(&path, b"no marker here").expect("write");
        assert_eq!(
            probe_ready_marker(Some("Stdio"), path.to_str().expect("utf8")),
            None
        );
    }

    #[test]
    fn stdio_with_marker_reports_its_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stdiocap");
        std::fs::write(&path, STDIOCAP_READY_MARKER.as_bytes()).expect("write");
        assert_eq!(
            probe_ready_marker(Some("Stdio"), path.to_str().expect("utf8")),
            Some(STDIOCAP_READY_MARKER)
        );
    }

    #[cfg(unix)]
    #[test]
    fn parent_death_setup_passes_for_a_live_parent() {
        use std::os::unix::process::CommandExt;
        let parent = std::process::id() as libc::pid_t;
        let mut cmd = std::process::Command::new("true");
        unsafe {
            cmd.pre_exec(move || set_parent_death_signal(parent));
        }
        assert!(cmd.status().expect("spawn").success());
    }

    #[test]
    fn unannounced_runners_wait_on_no_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("process");
        std::fs::write(&path, STDIOCAP_READY_MARKER.as_bytes()).expect("write");
        assert_eq!(
            probe_ready_marker(Some("Process"), path.to_str().expect("utf8")),
            None
        );
    }
}
