// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

//! Linux-VM capture backend for hosts without eBPF (macOS).
//!
//! `LimaRunner` runs the existing Linux `process` probe inside an
//! already-running Lima VM through `limactl shell <vm> -- sudo -n <probe>`.
//! The probe's JSON stream is parsed exactly like a local `ProcessRunner`'s,
//! so analyzers and views are unchanged. Starting and stopping the VM is out of
//! scope: the VM must be running and the probe installed inside it.

use super::common::AnalyzerProcessor;
use super::process::ProcessRunner;
use super::{EventStream, Runner, RunnerError};
use crate::analyzers::Analyzer;
use crate::event::Event;
use async_trait::async_trait;
use futures::stream::StreamExt;

/// Environment variable naming the running Lima VM to capture in.
pub const LIMA_VM_ENV: &str = "AGENTSIGHT_LIMA_VM";
/// Environment variable with the path of the `process` probe inside the VM.
pub const LIMA_PROCESS_BIN_ENV: &str = "AGENTSIGHT_LIMA_PROCESS_BIN";

/// Where to run the probe: an already-running Lima VM and the probe's path in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimaConfig {
    pub vm: String,
    pub process_binary: String,
}

impl LimaConfig {
    /// Read the configuration from `AGENTSIGHT_LIMA_VM` and
    /// `AGENTSIGHT_LIMA_PROCESS_BIN`. `None` when no VM is named;
    /// `Some(Err(_))` when a VM is named without a probe path.
    pub fn from_env() -> Option<Result<Self, String>> {
        Self::from_values(
            std::env::var(LIMA_VM_ENV).ok(),
            std::env::var(LIMA_PROCESS_BIN_ENV).ok(),
        )
    }

    fn from_values(
        vm: Option<String>,
        process_binary: Option<String>,
    ) -> Option<Result<Self, String>> {
        let vm = vm.filter(|vm| !vm.trim().is_empty())?;
        Some(
            match process_binary.filter(|path| !path.trim().is_empty()) {
                Some(process_binary) => Ok(Self { vm, process_binary }),
                None => Err(format!(
                    "{LIMA_VM_ENV}={vm} is set but {LIMA_PROCESS_BIN_ENV} is not; set it to the path of the Linux `process` probe inside the VM"
                )),
            },
        )
    }

    /// Command prefix that runs a program as root inside the VM.
    pub fn command_prefix(&self) -> Vec<String> {
        ["limactl", "shell", self.vm.as_str(), "--", "sudo", "-n"]
            .map(String::from)
            .to_vec()
    }
}

/// Moves guest `CLOCK_MONOTONIC` timestamps onto the host's monotonic clock.
///
/// Probe timestamps count from the guest's boot, which differs from the
/// host's. The probe's `CLOCK_SYNC` record pairs a guest monotonic time with
/// the guest's wall time; with the host's own monotonic-to-wall offset that
/// gives the shift. Records before the first `CLOCK_SYNC` pass unchanged.
#[derive(Debug, Default)]
struct GuestClock {
    shift_ns: Option<i128>,
}

impl GuestClock {
    /// Learn the shift from a `CLOCK_SYNC` record. Returns whether `event`
    /// was one: `ProcessRunner` already stamps it with the host clock, so it
    /// must not be rebased.
    fn observe(&mut self, event: &Event, host_offset_ns: impl FnOnce() -> i128) -> bool {
        if event.data.get("event").and_then(|v| v.as_str()) != Some("CLOCK_SYNC") {
            return false;
        }
        if let (Some(mono), Some(wall)) = (
            event.data.get("mono_ns").and_then(|v| v.as_u64()),
            event.data.get("wall_time_ns").and_then(|v| v.as_u64()),
        ) {
            self.shift_ns = Some(i128::from(wall) - i128::from(mono) - host_offset_ns());
        }
        true
    }

    fn rebase(&self, timestamp: u64) -> u64 {
        match self.shift_ns {
            Some(shift) => (i128::from(timestamp) + shift).clamp(0, i128::from(u64::MAX)) as u64,
            None => timestamp,
        }
    }
}

pub struct LimaRunner {
    inner: ProcessRunner,
    analyzers: Vec<Box<dyn Analyzer>>,
}

impl LimaRunner {
    pub fn new(config: &LimaConfig) -> Self {
        Self::with_prefix(&config.process_binary, config.command_prefix())
    }

    fn with_prefix(process_binary: &str, prefix: Vec<String>) -> Self {
        Self {
            inner: ProcessRunner::from_binary_extractor(process_binary).with_command_prefix(prefix),
            analyzers: Vec::new(),
        }
    }

    /// Probe arguments, as for `ProcessRunner::with_args`. PIDs given here
    /// are guest PIDs.
    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.inner = self.inner.with_args(args);
        self
    }

    /// Program and arguments the runner starts on the host.
    pub fn command_argv(&self) -> Vec<String> {
        self.inner.command_argv()
    }
}

#[async_trait]
impl Runner for LimaRunner {
    async fn run(&mut self) -> Result<EventStream, RunnerError> {
        let stream = self.inner.run().await?;
        let mut clock = GuestClock::default();
        let stream = stream.map(move |mut event| {
            if !clock.observe(&event, crate::time::monotonic_epoch_offset_ns) {
                event.timestamp = clock.rebase(event.timestamp);
            }
            event
        });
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

    fn config() -> LimaConfig {
        LimaConfig {
            vm: "default".to_string(),
            process_binary: "/opt/agentsight/process".to_string(),
        }
    }

    #[test]
    fn config_needs_a_vm_and_a_probe_path() {
        assert_eq!(LimaConfig::from_values(None, Some("/p".into())), None);
        assert_eq!(LimaConfig::from_values(Some(" ".into()), None), None);
        assert!(matches!(
            LimaConfig::from_values(Some("default".into()), None),
            Some(Err(message)) if message.contains(LIMA_PROCESS_BIN_ENV)
        ));
        assert_eq!(
            LimaConfig::from_values(
                Some("default".into()),
                Some("/opt/agentsight/process".into())
            ),
            Some(Ok(config()))
        );
    }

    #[test]
    fn runs_the_probe_through_limactl_shell_with_sudo() {
        let runner = LimaRunner::new(&config()).with_args(["-c", "claude", "--trace-fs"]);
        assert_eq!(
            runner.command_argv(),
            [
                "limactl",
                "shell",
                "default",
                "--",
                "sudo",
                "-n",
                "/opt/agentsight/process",
                "-c",
                "claude",
                "--trace-fs"
            ]
        );
    }

    fn event(timestamp: u64, data: serde_json::Value) -> Event {
        Event::new_with_timestamp(timestamp, "process".into(), 1, "p".into(), data)
    }

    #[test]
    fn clock_sync_moves_guest_timestamps_onto_the_host_clock() {
        let mut clock = GuestClock::default();
        // Before any CLOCK_SYNC, timestamps are left as they are.
        assert_eq!(clock.rebase(5_000), 5_000);

        // Guest: monotonic 1_000 ns is wall 1_000_000. Host: wall = mono + 900_000.
        let sync = event(
            1_000,
            serde_json::json!({"event": "CLOCK_SYNC", "mono_ns": 1_000, "wall_time_ns": 1_000_000}),
        );
        assert!(clock.observe(&sync, || 900_000));
        // Guest mono 3_000 is wall 1_002_000, which is host mono 102_000.
        assert_eq!(clock.rebase(3_000), 102_000);

        // Other records do not change the shift and are rebased by the caller.
        assert!(!clock.observe(
            &event(4_000, serde_json::json!({"event": "EXEC"})),
            || unreachable!("host offset is only sampled for CLOCK_SYNC")
        ));
        assert_eq!(clock.rebase(3_000), 102_000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parses_the_guest_stream_and_rebases_its_timestamps() {
        // Stand in for `limactl shell`: a shell that prints what the guest
        // probe would and ignores the probe path and arguments it is given.
        // The guest booted 1 s ago by its clock: sync at guest mono 1 s.
        let wall_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let guest = format!(
            "printf '%s\\n' '{{\"timestamp\":1000000000,\"event\":\"CLOCK_SYNC\",\"phase\":\"start\",\"mono_ns\":1000000000,\"wall_time_ns\":{wall_now}}}'\n\
             printf '%s\\n' '{{\"timestamp\":1000002000,\"event\":\"EXEC\",\"pid\":7,\"comm\":\"claude\",\"ppid\":1}}'\n"
        );
        let prefix = vec!["sh".into(), "-c".into(), guest, "sh".into()];
        let mut runner = LimaRunner::with_prefix("/opt/agentsight/process", prefix);
        let events: Vec<Event> = runner.run().await.unwrap().collect().await;
        // The CLOCK_SYNC diagnostic already carries a host timestamp; it is
        // not shifted again.
        let sync = events
            .iter()
            .find(|e| e.data["event"] == "CLOCK_SYNC")
            .expect("CLOCK_SYNC event");
        let host_now = i128::from(crate::runners::common::current_boot_time_ns());
        assert!(
            (host_now - i128::from(sync.timestamp)).abs() < 10_000_000_000,
            "{} {host_now}",
            sync.timestamp
        );
        let exec = events
            .iter()
            .find(|e| e.data["event"] == "EXEC")
            .expect("EXEC event");
        assert_eq!(
            (exec.source.as_str(), exec.pid, exec.comm.as_str()),
            ("process", 7, "claude")
        );
        // The EXEC record is 2 µs after the sync point on the guest clock, so
        // on the host clock it maps to (about) the wall time of the sync.
        let wall_ns = i128::from(exec.timestamp) + crate::time::monotonic_epoch_offset_ns();
        let expected = wall_now as i128 + 2_000;
        assert!(
            (wall_ns - expected).abs() < 1_000_000_000,
            "{wall_ns} {expected}"
        );
    }
}
