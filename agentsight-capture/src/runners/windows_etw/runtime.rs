// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use super::RunnerError;
use super::file_io::{
    FILEIO_PROVIDER_GUID, fileio_opcode, peek_file_irp_ptr,
    should_capture_payload_in_callback as should_capture_file_io_payload_in_callback,
};
use super::network::{
    EtwNetworkProvider, TCPIP_PROVIDER_GUID, UDPIP_PROVIDER_GUID, should_capture_in_callback,
};
use super::payload::{event_pointer_size, should_capture_process_in_callback};
use crate::runners::bounded_map::BoundedOrderMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_CANCELLED, ERROR_CTX_CLOSE_PENDING,
    ERROR_SUCCESS, GetLastError, WIN32_ERROR,
};
use windows_sys::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_RECORD, EVENT_TRACE_CONTROL_QUERY,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_FLAG_FILE_IO, EVENT_TRACE_FLAG_FILE_IO_INIT,
    EVENT_TRACE_FLAG_NETWORK_TCPIP, EVENT_TRACE_FLAG_PROCESS, EVENT_TRACE_LOGFILEW,
    EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, EVENT_TRACE_SYSTEM_LOGGER_MODE, OpenTraceW,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE,
    ProcessTrace, StartTraceW, WNODE_FLAG_TRACED_GUID,
};

const MAX_CALLBACK_FILE_IRPS: usize = 8_192;

const INVALID_PROCESSTRACE_HANDLE_VALUE: u64 = u64::MAX;
const ETW_CONSUMER_ENTER_TIMEOUT: Duration = Duration::from_secs(2);
const ETW_STARTUP_PROBE: Duration = Duration::from_millis(100);
const ETW_CONSUMER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const NATIVE_LOSS_QUERY_INTERVAL: Duration = Duration::from_secs(1);
const SESSION_NAME: &str = "AgentSight Windows Process Capture";
const RECORD_SESSION_NAME: &str = "AgentSight Windows Record Capture";
const PROCESS_PROVIDER_GUID: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x3d6fa8d0_fe05_11d0_9dda_00c04fd7ba7c);
const AGENTSIGHT_ETW_CONTROL_GUID: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x58544ab7_41b7_4aa0_9143_19abf65f7e41);
const AGENTSIGHT_ETW_RECORD_CONTROL_GUID: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x7c91e3a4_2d8f_4b51_a6e2_40c9b7f183d2);

/// Identifies the ETW session slot owned by a capture instance so `top` and
/// `record` can run concurrently without colliding on the same session name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WindowsEtwSessionKind {
    #[default]
    Live,
    Record,
}

impl WindowsEtwSessionKind {
    /// Returns the Windows ETW session name for this capture mode.
    pub fn session_name(self) -> &'static str {
        match self {
            Self::Live => SESSION_NAME,
            Self::Record => RECORD_SESSION_NAME,
        }
    }

    pub(super) fn control_guid(self) -> windows_sys::core::GUID {
        match self {
            Self::Live => AGENTSIGHT_ETW_CONTROL_GUID,
            Self::Record => AGENTSIGHT_ETW_RECORD_CONTROL_GUID,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupSignal {
    CallbackActive,
    ConsumerExited(WIN32_ERROR),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EtwProviderKind {
    Process,
    TcpIp,
    UdpIp,
    FileIo,
}

#[derive(Debug, Clone)]
pub(super) struct RawEtwEvent {
    pub(super) provider: EtwProviderKind,
    pub(super) sequence: u64,
    pub(super) timestamp: i64,
    pub(super) process_id: u32,
    #[allow(dead_code)]
    pub(super) thread_id: u32,
    pub(super) event_id: u16,
    pub(super) version: u8,
    pub(super) opcode: u8,
    pub(super) flags: u16,
    pub(super) user_data: Vec<u8>,
}

#[derive(Debug)]
struct CallbackFileIrpFilter {
    tracked: BoundedOrderMap<u64, ()>,
}

impl CallbackFileIrpFilter {
    fn new(capacity: usize) -> Self {
        Self {
            tracked: BoundedOrderMap::new(capacity),
        }
    }

    fn record_active_irp(&mut self, irp_ptr: u64) {
        if irp_ptr == 0 || self.tracked.contains_key(&irp_ptr) {
            return;
        }
        self.tracked.insert_or_update(irp_ptr, ());
    }

    fn take_active_irp(&mut self, irp_ptr: u64) -> bool {
        if irp_ptr == 0 {
            return false;
        }
        self.tracked.remove(&irp_ptr).is_some()
    }
}

struct EtwCallbackState {
    sender: mpsc::Sender<RawEtwEvent>,
    network_sender: Option<mpsc::Sender<RawEtwEvent>>,
    file_sender: Option<mpsc::Sender<RawEtwEvent>>,
    active_file_irps: Mutex<CallbackFileIrpFilter>,
    ready_notified: AtomicBool,
    ready_tx: Mutex<Option<std::sync::mpsc::SyncSender<StartupSignal>>>,
    stopped: AtomicBool,
    sequence: AtomicU64,
    dropped_records: AtomicU64,
    network_dropped_records: AtomicU64,
    file_dropped_records: AtomicU64,
    callback_errors: AtomicU64,
    stop_errors: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct EtwLossSnapshot {
    pub(super) application_queue_dropped_records: u64,
    pub(super) network_queue_dropped_records: u64,
    pub(super) file_queue_dropped_records: u64,
    pub(super) callback_errors: u64,
    pub(super) stop_errors: u64,
    pub(super) native_events_lost: u64,
    pub(super) native_log_buffers_lost: u64,
    pub(super) native_realtime_buffers_lost: u64,
    pub(super) native_query_errors: u64,
}

impl EtwCallbackState {
    fn new(
        sender: mpsc::Sender<RawEtwEvent>,
        network_sender: Option<mpsc::Sender<RawEtwEvent>>,
        file_sender: Option<mpsc::Sender<RawEtwEvent>>,
        ready_tx: Option<std::sync::mpsc::SyncSender<StartupSignal>>,
    ) -> Self {
        Self {
            sender,
            network_sender,
            file_sender,
            active_file_irps: Mutex::new(CallbackFileIrpFilter::new(MAX_CALLBACK_FILE_IRPS)),
            ready_notified: AtomicBool::new(false),
            ready_tx: Mutex::new(ready_tx),
            stopped: AtomicBool::new(false),
            sequence: AtomicU64::new(0),
            dropped_records: AtomicU64::new(0),
            network_dropped_records: AtomicU64::new(0),
            file_dropped_records: AtomicU64::new(0),
            callback_errors: AtomicU64::new(0),
            stop_errors: AtomicU64::new(0),
        }
    }

    fn notify_callback_active(&self) {
        if !self.ready_notified.load(Ordering::Relaxed)
            && !self.ready_notified.swap(true, Ordering::AcqRel)
            && let Ok(mut guard) = self.ready_tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.try_send(StartupSignal::CallbackActive);
        }
    }

    fn clear_ready_signal(&self) {
        self.ready_notified.store(true, Ordering::Release);
        if let Ok(mut guard) = self.ready_tx.lock() {
            *guard = None;
        }
    }

    fn record_active_file_irp(&self, irp_ptr: u64) {
        if let Ok(mut guard) = self.active_file_irps.lock() {
            guard.record_active_irp(irp_ptr);
        }
    }

    fn take_active_file_irp(&self, irp_ptr: u64) -> bool {
        let Ok(mut guard) = self.active_file_irps.lock() else {
            return false;
        };
        guard.take_active_irp(irp_ptr)
    }

    fn enqueue(&self, event: RawEtwEvent) -> bool {
        if self.sender.try_send(event).is_ok() {
            true
        } else {
            self.dropped_records.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    fn enqueue_network(&self, event: RawEtwEvent) -> bool {
        let Some(network_sender) = &self.network_sender else {
            return false;
        };
        if network_sender.try_send(event).is_ok() {
            true
        } else {
            self.network_dropped_records.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    fn enqueue_file(&self, event: RawEtwEvent) -> bool {
        let Some(file_sender) = &self.file_sender else {
            return false;
        };
        if file_sender.try_send(event).is_ok() {
            true
        } else {
            self.file_dropped_records.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    fn loss_snapshot(&self) -> (u64, u64, u64, u64, u64) {
        (
            self.dropped_records.load(Ordering::Relaxed),
            self.network_dropped_records.load(Ordering::Relaxed),
            self.file_dropped_records.load(Ordering::Relaxed),
            self.callback_errors.load(Ordering::Relaxed),
            self.stop_errors.load(Ordering::Relaxed),
        )
    }
}

#[repr(C)]
struct EtwPropertiesBuffer {
    properties: EVENT_TRACE_PROPERTIES,
    logger_name: [u16; 128],
}

impl Default for EtwPropertiesBuffer {
    fn default() -> Self {
        Self {
            properties: EVENT_TRACE_PROPERTIES::default(),
            logger_name: [0; 128],
        }
    }
}

pub(super) struct EtwRuntime {
    state: Arc<EtwCallbackState>,
    session_name: Vec<u16>,
    properties: Box<EtwPropertiesBuffer>,
    trace_handle: PROCESSTRACE_HANDLE,
    consumer_thread: Option<std::thread::JoinHandle<()>>,
    stop_thread: Option<std::thread::JoinHandle<(WIN32_ERROR, u64, u64, u64)>>,
    consumer_status: mpsc::UnboundedReceiver<WIN32_ERROR>,
    consumer_exit_status: Option<WIN32_ERROR>,
    native_events_lost: u64,
    native_log_buffers_lost: u64,
    native_realtime_buffers_lost: u64,
    native_query_errors: u64,
    last_native_loss_query: Instant,
    cleanup_started: bool,
    trace_closed: bool,
    stopped: bool,
}

// ETW properties contain opaque Windows handles. They are used only on the
// thread that owns the runtime and are never dereferenced as Rust pointers.
unsafe impl Send for EtwRuntime {}

impl EtwRuntime {
    pub(super) fn start(
        session_kind: WindowsEtwSessionKind,
        sender: mpsc::Sender<RawEtwEvent>,
        network_sender: Option<mpsc::Sender<RawEtwEvent>>,
        file_sender: Option<mpsc::Sender<RawEtwEvent>>,
    ) -> Result<Self, RunnerError> {
        let include_network = network_sender.is_some();
        let include_file = file_sender.is_some();
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (startup_probe_tx, startup_probe_rx) = std::sync::mpsc::sync_channel::<StartupSignal>(2);
        let state = Arc::new(EtwCallbackState::new(
            sender,
            network_sender,
            file_sender,
            Some(startup_probe_tx.clone()),
        ));
        // A non-SystemTraceControlGuid with SYSTEM_LOGGER_MODE can coexist with
        // the reserved NT Kernel Logger session.
        let session_name = session_kind.session_name();
        let mut name_utf16: Vec<u16> = session_name.encode_utf16().collect();
        name_utf16.push(0);

        let mut buffer = Box::<EtwPropertiesBuffer>::default();
        buffer.properties.Wnode.BufferSize = size_of::<EtwPropertiesBuffer>() as u32;
        buffer.properties.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        buffer.properties.Wnode.ClientContext = 1;
        buffer.properties.Wnode.Guid = session_kind.control_guid();
        buffer.properties.BufferSize = 64;
        buffer.properties.MinimumBuffers = if include_file { 32 } else { 16 };
        buffer.properties.MaximumBuffers = if include_file { 128 } else { 64 };
        buffer.properties.FlushTimer = 1;
        buffer.properties.LogFileMode = EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_SYSTEM_LOGGER_MODE;
        let mut enable_flags = EVENT_TRACE_FLAG_PROCESS;
        if include_network {
            enable_flags |= EVENT_TRACE_FLAG_NETWORK_TCPIP;
        }
        if include_file {
            enable_flags |= EVENT_TRACE_FLAG_FILE_IO | EVENT_TRACE_FLAG_FILE_IO_INIT;
        }
        buffer.properties.EnableFlags = enable_flags;
        buffer.properties.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        buffer.properties.LogFileNameOffset = 0;
        buffer.logger_name[..name_utf16.len()].copy_from_slice(&name_utf16);

        let mut session_handle = CONTROLTRACE_HANDLE { Value: 0 };
        let status = unsafe {
            StartTraceW(
                &mut session_handle as *mut _,
                name_utf16.as_ptr(),
                &mut buffer.properties,
            )
        };
        if status == ERROR_ALREADY_EXISTS {
            state.clear_ready_signal();
            return Err(format!(
                "AgentSight ETW session {session_name:?} already exists; refusing to stop another controller's session"
            )
            .into());
        }
        if status == ERROR_ACCESS_DENIED {
            state.clear_ready_signal();
            return Err(
                "Windows ETW process capture requires an elevated administrator process or membership in Performance Log Users"
                    .into(),
            );
        }
        if status != ERROR_SUCCESS {
            state.clear_ready_signal();
            return Err(win32_error(
                "StartTraceW (system trace capture requires an elevated terminal)",
                status,
            ));
        }

        let context = Arc::into_raw(state.clone()) as *mut core::ffi::c_void;
        let mut logfile = EVENT_TRACE_LOGFILEW {
            LoggerName: name_utf16.as_mut_ptr(),
            Anonymous1: windows_sys::Win32::System::Diagnostics::Etw::EVENT_TRACE_LOGFILEW_0 {
                ProcessTraceMode: PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD,
            },
            Anonymous2: windows_sys::Win32::System::Diagnostics::Etw::EVENT_TRACE_LOGFILEW_1 {
                EventRecordCallback: Some(etw_event_record_callback),
            },
            Context: context,
            ..Default::default()
        };

        let trace_handle = unsafe { OpenTraceW(&mut logfile) };
        if is_invalid_trace_handle(trace_handle) {
            let error = unsafe { GetLastError() };
            state.clear_ready_signal();
            unsafe { drop(Arc::from_raw(context as *mut EtwCallbackState)) };
            record_cleanup_status(
                &state,
                "stop session after OpenTraceW failure",
                stop_session(&mut buffer, &name_utf16),
            );
            return Err(win32_error("OpenTraceW", error));
        }

        struct ConsumerContext {
            trace_handle: PROCESSTRACE_HANDLE,
            callback: usize,
        }
        // Both fields are opaque ETW values. The callback pointer is not
        // dereferenced as a Rust pointer; it is returned to the callback API.
        // Its raw integer form is sent to the dedicated consumer thread.

        let consumer_context = ConsumerContext {
            trace_handle,
            callback: context as usize,
        };
        let (consumer_status_tx, mut consumer_status) = mpsc::unbounded_channel();
        let consumer_thread = std::thread::Builder::new()
            .name("agentsight-etw-consumer".to_string())
            .spawn(move || {
                let handles = [consumer_context.trace_handle];
                let _ = entered_tx.try_send(());
                let status = unsafe {
                    ProcessTrace(handles.as_ptr(), 1, std::ptr::null(), std::ptr::null())
                };
                let _ = consumer_status_tx.send(status);
                let _ = startup_probe_tx.try_send(StartupSignal::ConsumerExited(status));
                if status != ERROR_SUCCESS
                    && status != ERROR_CANCELLED
                    && let Some(state) =
                        unsafe { (consumer_context.callback as *const EtwCallbackState).as_ref() }
                {
                    state.stop_errors.fetch_add(1, Ordering::Relaxed);
                }
                unsafe {
                    drop(Arc::from_raw(
                        consumer_context.callback as *mut EtwCallbackState,
                    ))
                };
            })
            .map_err(|e| {
                state.clear_ready_signal();
                let close_status = unsafe { CloseTrace(trace_handle) };
                record_cleanup_status(
                    &state,
                    "CloseTrace after consumer-thread spawn failure",
                    close_status,
                );
                unsafe { drop(Arc::from_raw(context as *mut EtwCallbackState)) };
                record_cleanup_status(
                    &state,
                    "stop session after consumer-thread spawn failure",
                    stop_session(&mut buffer, &name_utf16),
                );
                RunnerError::from(format!("failed to start ETW consumer thread: {e}"))
            })?;

        match entered_rx.recv_timeout(ETW_CONSUMER_ENTER_TIMEOUT) {
            Ok(()) => {}
            Err(err) => {
                state.clear_ready_signal();
                cleanup_failed_startup(
                    &state,
                    &format!("consumer-thread entry failure ({err})"),
                    trace_handle,
                    consumer_thread,
                    &mut buffer,
                    &name_utf16,
                );
                return Err(
                    format!("ETW consumer thread did not enter ProcessTrace: {err}").into(),
                );
            }
        }

        match startup_probe_rx.recv_timeout(ETW_STARTUP_PROBE) {
            Ok(StartupSignal::CallbackActive) => {
                if let Ok(status) = consumer_status.try_recv() {
                    cleanup_failed_startup(
                        &state,
                        "ProcessTrace exit immediately after callback",
                        trace_handle,
                        consumer_thread,
                        &mut buffer,
                        &name_utf16,
                    );
                    return Err(win32_error("ProcessTrace startup", status));
                }
            }
            Ok(StartupSignal::ConsumerExited(status)) => {
                state.clear_ready_signal();
                cleanup_failed_startup(
                    &state,
                    "ProcessTrace startup failure",
                    trace_handle,
                    consumer_thread,
                    &mut buffer,
                    &name_utf16,
                );
                return Err(win32_error("ProcessTrace startup", status));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                state.clear_ready_signal();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                state.clear_ready_signal();
                cleanup_failed_startup(
                    &state,
                    "consumer readiness channel closed",
                    trace_handle,
                    consumer_thread,
                    &mut buffer,
                    &name_utf16,
                );
                return Err("ETW consumer exited before ProcessTrace reported readiness".into());
            }
        }

        Ok(Self {
            state,
            session_name: name_utf16,
            properties: buffer,
            trace_handle,
            consumer_thread: Some(consumer_thread),
            stop_thread: None,
            consumer_status,
            consumer_exit_status: None,
            native_events_lost: 0,
            native_log_buffers_lost: 0,
            native_realtime_buffers_lost: 0,
            native_query_errors: 0,
            last_native_loss_query: Instant::now(),
            cleanup_started: false,
            trace_closed: false,
            stopped: false,
        })
    }

    pub(super) fn request_stop(&mut self) {
        if self.stopped || self.cleanup_started {
            return;
        }
        self.cleanup_started = true;
        let session_name = self.session_name.clone();
        match std::thread::Builder::new()
            .name("agentsight-etw-stop".to_string())
            .spawn(move || {
                let mut properties = stop_properties_for_name(&session_name);
                let stop_status = stop_session(&mut properties, &session_name);
                (
                    stop_status,
                    u64::from(properties.properties.EventsLost),
                    u64::from(properties.properties.LogBuffersLost),
                    u64::from(properties.properties.RealTimeBuffersLost),
                )
            }) {
            Ok(handle) => {
                self.stop_thread = Some(handle);
            }
            Err(err) => {
                log::warn!("failed to spawn ETW stop thread: {err}; stopping synchronously");
                let stop_status = stop_session(&mut self.properties, &self.session_name);
                self.record_stop_result(
                    stop_status,
                    u64::from(self.properties.properties.EventsLost),
                    u64::from(self.properties.properties.LogBuffersLost),
                    u64::from(self.properties.properties.RealTimeBuffersLost),
                );
            }
        }
    }

    fn record_stop_result(
        &mut self,
        stop_status: WIN32_ERROR,
        events_lost: u64,
        log_buffers_lost: u64,
        realtime_buffers_lost: u64,
    ) {
        if stop_status == ERROR_SUCCESS {
            self.native_events_lost = events_lost;
            self.native_log_buffers_lost = log_buffers_lost;
            self.native_realtime_buffers_lost = realtime_buffers_lost;
        } else if stop_status != ERROR_CANCELLED {
            self.state.stop_errors.fetch_add(1, Ordering::Relaxed);
            let display_len = self.session_name.len().saturating_sub(1);
            log::warn!(
                "failed to stop Windows ETW session {:?}: {} (0x{stop_status:08X})",
                String::from_utf16_lossy(&self.session_name[..display_len]),
                stop_status
            );
        }
    }

    pub(super) fn stop(&mut self) -> Option<WIN32_ERROR> {
        if let Some(stop_thread) = self.stop_thread.take() {
            match stop_thread.join() {
                Ok((stop_status, events_lost, log_buffers_lost, realtime_buffers_lost)) => {
                    self.record_stop_result(
                        stop_status,
                        events_lost,
                        log_buffers_lost,
                        realtime_buffers_lost,
                    );
                }
                Err(_) => {
                    self.state.stop_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if self.stopped {
            if self.consumer_exit_status.is_none()
                && let Ok(status) = self.consumer_status.try_recv()
            {
                self.consumer_exit_status = Some(status);
            }
            return self.consumer_exit_status;
        }
        if !self.cleanup_started {
            self.cleanup_started = true;
            let stop_status = stop_session(&mut self.properties, &self.session_name);
            self.record_stop_result(
                stop_status,
                u64::from(self.properties.properties.EventsLost),
                u64::from(self.properties.properties.LogBuffersLost),
                u64::from(self.properties.properties.RealTimeBuffersLost),
            );
        }

        // A successfully stopped real-time session should wake ProcessTrace.
        // If it does not, CloseTrace forces a blocked consumer to return.
        let mut consumer_joined =
            self.wait_for_consumer_without_dropping_handle(ETW_CONSUMER_JOIN_TIMEOUT);
        if !consumer_joined && !self.trace_closed {
            self.close_trace();
            consumer_joined =
                self.wait_for_consumer_without_dropping_handle(ETW_CONSUMER_JOIN_TIMEOUT);
        }
        if !consumer_joined {
            self.state.stop_errors.fetch_add(1, Ordering::Relaxed);
        }
        if !self.trace_closed {
            self.close_trace();
        }
        self.state.stopped.store(true, Ordering::Relaxed);
        self.stopped = consumer_joined;
        if let Ok(status) = self.consumer_status.try_recv() {
            self.consumer_exit_status = Some(status);
        }
        self.consumer_exit_status
    }

    fn close_trace(&mut self) {
        if self.trace_closed {
            return;
        }
        self.trace_closed = true;
        let close_status = unsafe { CloseTrace(self.trace_handle) };
        if close_status != ERROR_SUCCESS
            && close_status != ERROR_CANCELLED
            && close_status != ERROR_CTX_CLOSE_PENDING
        {
            self.state.stop_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn wait_for_consumer_without_dropping_handle(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(thread) = self.consumer_thread.as_ref() else {
                return true;
            };
            if thread.is_finished() {
                let thread = self
                    .consumer_thread
                    .take()
                    .expect("finished consumer handle is present");
                return thread.join().is_ok();
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn loss_snapshot(&mut self) -> EtwLossSnapshot {
        if !self.stopped
            && !self.cleanup_started
            && self.last_native_loss_query.elapsed() >= NATIVE_LOSS_QUERY_INTERVAL
        {
            self.last_native_loss_query = Instant::now();
            let status = unsafe {
                ControlTraceW(
                    CONTROLTRACE_HANDLE::default(),
                    self.session_name.as_ptr(),
                    &mut self.properties.properties,
                    EVENT_TRACE_CONTROL_QUERY,
                )
            };
            if status == ERROR_SUCCESS {
                self.capture_native_losses();
            } else {
                self.native_query_errors += 1;
            }
        }
        let (
            application_queue_dropped_records,
            network_queue_dropped_records,
            file_queue_dropped_records,
            callback_errors,
            stop_errors,
        ) = self.state.loss_snapshot();
        EtwLossSnapshot {
            application_queue_dropped_records,
            network_queue_dropped_records,
            file_queue_dropped_records,
            callback_errors,
            stop_errors,
            native_events_lost: self.native_events_lost,
            native_log_buffers_lost: self.native_log_buffers_lost,
            native_realtime_buffers_lost: self.native_realtime_buffers_lost,
            native_query_errors: self.native_query_errors,
        }
    }

    fn capture_native_losses(&mut self) {
        self.native_events_lost = u64::from(self.properties.properties.EventsLost);
        self.native_log_buffers_lost = u64::from(self.properties.properties.LogBuffersLost);
        self.native_realtime_buffers_lost =
            u64::from(self.properties.properties.RealTimeBuffersLost);
    }

    pub(super) fn poll_consumer_status(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<WIN32_ERROR>> {
        if let Some(status) = self.consumer_exit_status {
            return Poll::Ready(Some(status));
        }
        match self.consumer_status.poll_recv(cx) {
            Poll::Ready(Some(status)) => {
                self.consumer_exit_status = Some(status);
                Poll::Ready(Some(status))
            }
            other => other,
        }
    }

    #[cfg(test)]
    pub(super) fn dummy_for_test(
        sender: mpsc::Sender<RawEtwEvent>,
        network_sender: Option<mpsc::Sender<RawEtwEvent>>,
        file_sender: Option<mpsc::Sender<RawEtwEvent>>,
        consumer_status: mpsc::UnboundedReceiver<WIN32_ERROR>,
    ) -> Self {
        Self {
            state: Arc::new(EtwCallbackState::new(
                sender,
                network_sender,
                file_sender,
                None,
            )),
            session_name: "AgentSight Test\0".encode_utf16().collect(),
            properties: Box::<EtwPropertiesBuffer>::default(),
            trace_handle: PROCESSTRACE_HANDLE { Value: 0 },
            consumer_thread: None,
            stop_thread: None,
            consumer_status,
            consumer_exit_status: None,
            native_events_lost: 0,
            native_log_buffers_lost: 0,
            native_realtime_buffers_lost: 0,
            native_query_errors: 0,
            last_native_loss_query: Instant::now(),
            cleanup_started: true,
            trace_closed: true,
            stopped: false,
        }
    }
}

impl Drop for EtwRuntime {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn stop_properties_for_name(name_utf16: &[u16]) -> Box<EtwPropertiesBuffer> {
    let mut buffer = Box::<EtwPropertiesBuffer>::default();
    buffer.properties.Wnode.BufferSize = size_of::<EtwPropertiesBuffer>() as u32;
    buffer.properties.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    let copy_len = name_utf16.len().min(buffer.logger_name.len());
    buffer.logger_name[..copy_len].copy_from_slice(&name_utf16[..copy_len]);
    if copy_len == buffer.logger_name.len()
        && let Some(last) = buffer.logger_name.last_mut()
    {
        *last = 0;
    }
    buffer
}

fn stop_session(buffer: &mut EtwPropertiesBuffer, name: &[u16]) -> WIN32_ERROR {
    unsafe {
        ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            name.as_ptr(),
            &mut buffer.properties,
            EVENT_TRACE_CONTROL_STOP,
        )
    }
}

fn cleanup_failed_startup(
    state: &EtwCallbackState,
    reason: &str,
    trace_handle: PROCESSTRACE_HANDLE,
    consumer_thread: std::thread::JoinHandle<()>,
    buffer: &mut EtwPropertiesBuffer,
    session_name: &[u16],
) {
    record_cleanup_status(
        state,
        &format!("CloseTrace after {reason}"),
        unsafe { CloseTrace(trace_handle) },
    );
    record_consumer_join_status(state, reason, consumer_thread);
    record_cleanup_status(
        state,
        &format!("stop session after {reason}"),
        stop_session(buffer, session_name),
    );
}

fn record_cleanup_status(state: &EtwCallbackState, operation: &str, status: WIN32_ERROR) {
    if status != ERROR_SUCCESS && status != ERROR_CANCELLED {
        state.stop_errors.fetch_add(1, Ordering::Relaxed);
        log::warn!("{operation} failed with Windows error {status} (0x{status:08X})");
    }
}

fn record_consumer_join_status(
    state: &EtwCallbackState,
    operation: &str,
    thread: std::thread::JoinHandle<()>,
) {
    if thread.join().is_err() {
        state.stop_errors.fetch_add(1, Ordering::Relaxed);
        log::warn!("ETW consumer thread panicked during {operation}");
    }
}

fn is_invalid_trace_handle(handle: PROCESSTRACE_HANDLE) -> bool {
    handle.Value == INVALID_PROCESSTRACE_HANDLE_VALUE
}

pub(super) fn win32_error(operation: &str, code: WIN32_ERROR) -> RunnerError {
    RunnerError::from(format!(
        "{operation} failed with Windows error {code} (0x{code:08X})"
    ))
}

unsafe extern "system" fn etw_event_record_callback(record: *mut EVENT_RECORD) {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let Some(record) = (unsafe { (record as *const EVENT_RECORD).as_ref() }) else {
            return;
        };
        let state = unsafe { &*(record.UserContext as *const EtwCallbackState) };
        if state.stopped.load(Ordering::Relaxed) {
            return;
        }
        state.notify_callback_active();
        let provider = if guids_equal(&record.EventHeader.ProviderId, &PROCESS_PROVIDER_GUID)
            && should_capture_process_in_callback(record.EventHeader.EventDescriptor.Opcode)
        {
            EtwProviderKind::Process
        } else if state.network_sender.is_some()
            && guids_equal(&record.EventHeader.ProviderId, &TCPIP_PROVIDER_GUID)
            && should_capture_in_callback(
                EtwNetworkProvider::TcpIp,
                record.EventHeader.EventDescriptor.Opcode,
            )
        {
            EtwProviderKind::TcpIp
        } else if state.network_sender.is_some()
            && guids_equal(&record.EventHeader.ProviderId, &UDPIP_PROVIDER_GUID)
            && should_capture_in_callback(
                EtwNetworkProvider::UdpIp,
                record.EventHeader.EventDescriptor.Opcode,
            )
        {
            EtwProviderKind::UdpIp
        } else if state.file_sender.is_some()
            && guids_equal(&record.EventHeader.ProviderId, &FILEIO_PROVIDER_GUID)
        {
            EtwProviderKind::FileIo
        } else {
            return;
        };

        let raw_slice = if record.UserDataLength == 0 {
            &[][..]
        } else {
            match unsafe {
                (record.UserData as *const u8)
                    .as_ref()
                    .map(|ptr| std::slice::from_raw_parts(ptr, record.UserDataLength as usize))
            } {
                Some(slice) => slice,
                None => {
                    match provider {
                        EtwProviderKind::Process => {
                            state.dropped_records.fetch_add(1, Ordering::Relaxed);
                        }
                        EtwProviderKind::TcpIp | EtwProviderKind::UdpIp => {
                            state.network_dropped_records.fetch_add(1, Ordering::Relaxed);
                        }
                        EtwProviderKind::FileIo => {
                            state.file_dropped_records.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    return;
                }
            }
        };

        let opcode = record.EventHeader.EventDescriptor.Opcode;
        let version = record.EventHeader.EventDescriptor.Version;
        let tracked_irp = if provider == EtwProviderKind::FileIo {
            let pointer_size = event_pointer_size(record.EventHeader.Flags);
            if !should_capture_file_io_payload_in_callback(opcode, version, pointer_size, raw_slice)
            {
                return;
            }
            if opcode == fileio_opcode::OP_END {
                let Some(irp_ptr) = peek_file_irp_ptr(opcode, version, pointer_size, raw_slice)
                else {
                    return;
                };
                if !state.take_active_file_irp(irp_ptr) {
                    return;
                }
                None
            } else {
                peek_file_irp_ptr(opcode, version, pointer_size, raw_slice).filter(|&ptr| ptr != 0)
            }
        } else {
            None
        };

        let user_data = raw_slice.to_vec();
        let event = RawEtwEvent {
            provider,
            sequence: state.sequence.fetch_add(1, Ordering::Relaxed),
            timestamp: record.EventHeader.TimeStamp,
            process_id: record.EventHeader.ProcessId,
            thread_id: record.EventHeader.ThreadId,
            event_id: record.EventHeader.EventDescriptor.Id,
            version,
            opcode,
            flags: record.EventHeader.Flags,
            user_data,
        };
        match provider {
            EtwProviderKind::Process => {
                state.enqueue(event);
            }
            EtwProviderKind::TcpIp | EtwProviderKind::UdpIp => {
                state.enqueue_network(event);
            }
            EtwProviderKind::FileIo => {
                if state.enqueue_file(event)
                    && let Some(irp_ptr) = tracked_irp
                {
                    state.record_active_file_irp(irp_ptr);
                }
            }
        }
    }));

    if result.is_err()
        && let Some(record) = unsafe { (record as *const EVENT_RECORD).as_ref() }
        && let Some(state) = unsafe { (record.UserContext as *const EtwCallbackState).as_ref() }
    {
        state.callback_errors.fetch_add(1, Ordering::Relaxed);
    }
}

fn guids_equal(left: &windows_sys::core::GUID, right: &windows_sys::core::GUID) -> bool {
    left.data1 == right.data1
        && left.data2 == right.data2
        && left.data3 == right.data3
        && left.data4 == right.data4
}

#[cfg(test)]
mod tests {
    use super::super::file_io::tests::{
        build_info_v3_payload, build_name_payload, build_op_end_payload, build_rw_v3_payload,
    };
    use super::*;
    use tokio::sync::mpsc;
    use windows_sys::Win32::System::Diagnostics::Etw::EVENT_HEADER_FLAG_64_BIT_HEADER;

    fn dispatch_test_file_io_record(state: &Arc<EtwCallbackState>, opcode: u8, payload: &mut [u8]) {
        let mut record: EVENT_RECORD = unsafe { std::mem::zeroed() };
        record.EventHeader.ProviderId = FILEIO_PROVIDER_GUID;
        record.EventHeader.Flags = EVENT_HEADER_FLAG_64_BIT_HEADER as u16;
        record.EventHeader.ProcessId = 200;
        record.EventHeader.ThreadId = 1;
        record.EventHeader.EventDescriptor.Id = u16::from(opcode);
        record.EventHeader.EventDescriptor.Version = 3;
        record.EventHeader.EventDescriptor.Opcode = opcode;
        record.UserData = payload.as_mut_ptr().cast();
        record.UserDataLength = payload.len() as u16;
        record.UserContext = Arc::as_ptr(state).cast_mut().cast();
        unsafe { etw_event_record_callback(&mut record) };
    }

    #[test]
    fn invalid_trace_handle_matches_the_etw_sentinel() {
        assert!(is_invalid_trace_handle(PROCESSTRACE_HANDLE {
            Value: INVALID_PROCESSTRACE_HANDLE_VALUE
        }));
        assert!(!is_invalid_trace_handle(PROCESSTRACE_HANDLE { Value: 0 }));
        assert!(!is_invalid_trace_handle(PROCESSTRACE_HANDLE { Value: 42 }));
    }

    #[tokio::test]
    async fn bounded_queue_loss_is_explicit() {
        let (sender, mut receiver) = mpsc::channel(1);
        let state = EtwCallbackState::new(sender, None, None, None);
        let event = RawEtwEvent {
            provider: EtwProviderKind::Process,
            sequence: 0,
            timestamp: 0,
            process_id: 1,
            thread_id: 1,
            event_id: 1,
            version: 3,
            opcode: 1,
            flags: 0,
            user_data: Vec::new(),
        };
        assert!(state.enqueue(event.clone()));
        assert!(!state.enqueue(event));
        assert_eq!(state.loss_snapshot().0, 1);
        assert_eq!(state.loss_snapshot().1, 0);
        assert_eq!(state.loss_snapshot().2, 0);
        assert!(receiver.try_recv().is_ok());
    }

    #[tokio::test]
    async fn network_queue_saturation_does_not_drop_process_events() {
        let (proc_tx, mut proc_rx) = mpsc::channel(2);
        let (net_tx, mut net_rx) = mpsc::channel(1);
        let (file_tx, mut file_rx) = mpsc::channel(1);
        let state = EtwCallbackState::new(proc_tx, Some(net_tx), Some(file_tx), None);
        let proc_event = RawEtwEvent {
            provider: EtwProviderKind::Process,
            sequence: 0,
            timestamp: 0,
            process_id: 1,
            thread_id: 1,
            event_id: 1,
            version: 4,
            opcode: 1,
            flags: 0,
            user_data: Vec::new(),
        };
        let net_event = RawEtwEvent {
            provider: EtwProviderKind::TcpIp,
            sequence: 1,
            timestamp: 0,
            process_id: 1,
            thread_id: 1,
            event_id: 12,
            version: 2,
            opcode: 12,
            flags: 0,
            user_data: Vec::new(),
        };
        let file_event = RawEtwEvent {
            provider: EtwProviderKind::FileIo,
            sequence: 2,
            timestamp: 0,
            process_id: 1,
            thread_id: 1,
            event_id: 68,
            version: 3,
            opcode: 68,
            flags: 0,
            user_data: Vec::new(),
        };
        assert!(state.enqueue_network(net_event.clone()));
        assert!(!state.enqueue_network(net_event));
        assert!(state.enqueue_file(file_event.clone()));
        assert!(!state.enqueue_file(file_event));
        assert!(state.enqueue(proc_event));
        let (proc_drops, net_drops, file_drops, _, _) = state.loss_snapshot();
        assert_eq!(proc_drops, 0);
        assert_eq!(net_drops, 1);
        assert_eq!(file_drops, 1);
        assert!(proc_rx.try_recv().is_ok());
        assert!(net_rx.try_recv().is_ok());
        assert!(file_rx.try_recv().is_ok());
    }

    #[test]
    fn consumer_status_does_not_depend_on_record_queue_capacity() {
        let (record_sender, mut record_receiver) = mpsc::channel(1);
        assert!(
            record_sender
                .try_send(RawEtwEvent {
                    provider: EtwProviderKind::Process,
                    sequence: 0,
                    timestamp: 0,
                    process_id: 1,
                    thread_id: 1,
                    event_id: 1,
                    version: 3,
                    opcode: 1,
                    flags: 0,
                    user_data: Vec::new(),
                })
                .is_ok()
        );
        assert!(
            record_sender
                .try_send(RawEtwEvent {
                    provider: EtwProviderKind::Process,
                    sequence: 1,
                    timestamp: 0,
                    process_id: 1,
                    thread_id: 1,
                    event_id: 1,
                    version: 3,
                    opcode: 1,
                    flags: 0,
                    user_data: Vec::new(),
                })
                .is_err()
        );

        let (status_sender, mut status_receiver) = mpsc::unbounded_channel();
        assert!(status_sender.send(ERROR_ACCESS_DENIED).is_ok());
        assert_eq!(status_receiver.try_recv(), Ok(ERROR_ACCESS_DENIED));
        assert!(record_receiver.try_recv().is_ok());
    }

    #[test]
    fn callback_file_irp_filter_matches_recorded_irps_once_and_evicts_oldest_at_capacity() {
        let mut filter = CallbackFileIrpFilter::new(2);
        assert!(!filter.take_active_irp(0));
        assert!(!filter.take_active_irp(0x10));

        filter.record_active_irp(0);
        filter.record_active_irp(0x10);
        filter.record_active_irp(0x10); // duplicate does not consume extra slot
        filter.record_active_irp(0x20);
        assert_eq!(filter.tracked.queue_len(), 2);

        // Recording 0x30 evicts the oldest active IRP (0x10).
        filter.record_active_irp(0x30);
        assert!(!filter.take_active_irp(0x10));
        assert!(filter.take_active_irp(0x20));
        assert!(!filter.take_active_irp(0x20));
        assert!(filter.take_active_irp(0x30));

        // Reusing an IRP pointer after completion must not let a stale queue
        // entry evict the newer live IRP, and repeated cycles stay bounded.
        let mut reuse_filter = CallbackFileIrpFilter::new(2);
        reuse_filter.record_active_irp(0xA);
        assert!(reuse_filter.take_active_irp(0xA));
        reuse_filter.record_active_irp(0xB);
        reuse_filter.record_active_irp(0xA);
        reuse_filter.record_active_irp(0xC);
        assert!(!reuse_filter.take_active_irp(0xB));
        assert!(reuse_filter.take_active_irp(0xA));
        assert!(reuse_filter.take_active_irp(0xC));
    }

    #[tokio::test]
    async fn callback_drops_reads_before_file_queue_and_retains_exact_writes_and_op_ends() {
        let (proc_tx, _proc_rx) = mpsc::channel(2);
        let (file_tx, mut file_rx) = mpsc::channel(8);
        let state = Arc::new(EtwCallbackState::new(proc_tx, None, Some(file_tx), None));

        let write_irps = [0xA101_u64, 0xA102, 0xA103];
        let mut write_idx = 0usize;

        for idx in 0_u64..20 {
            let read_irp = 0x1000 + idx;
            let mut read_payload = build_rw_v3_payload(8, 0, read_irp, 0x5000, 0, 1, 4096, 0);
            dispatch_test_file_io_record(&state, fileio_opcode::READ, &mut read_payload);
            let mut read_end = build_op_end_payload(8, read_irp, 4096, 0);
            dispatch_test_file_io_record(&state, fileio_opcode::OP_END, &mut read_end);

            if matches!(idx, 2 | 10 | 17) {
                let irp_ptr = write_irps[write_idx];
                write_idx += 1;
                let mut write_payload = build_rw_v3_payload(8, 0, irp_ptr, 0x5100, 0, 1, 64, 0);
                dispatch_test_file_io_record(&state, fileio_opcode::WRITE, &mut write_payload);
                let mut write_end = build_op_end_payload(8, irp_ptr, 64, 0);
                dispatch_test_file_io_record(&state, fileio_opcode::OP_END, &mut write_end);
            }
        }
        assert_eq!(write_idx, write_irps.len());

        let mut rundown = build_name_payload(8, 0x5001, r"\Device\HarddiskVolume3\rundown.txt");
        dispatch_test_file_io_record(&state, fileio_opcode::FILE_RUNDOWN, &mut rundown);
        let mut query_info = build_info_v3_payload(8, 0xE001, 0x5000, 0, 0, 1, 5, None);
        dispatch_test_file_io_record(&state, fileio_opcode::QUERY_INFO, &mut query_info);
        let mut non_mutating_set_info =
            build_info_v3_payload(8, 0xE002, 0x5000, 0, 0, 1, 14, None);
        dispatch_test_file_io_record(&state, fileio_opcode::SET_INFO, &mut non_mutating_set_info);
        let mut unmatched_op_end = build_op_end_payload(8, 0xDEAD, 0, 0);
        dispatch_test_file_io_record(&state, fileio_opcode::OP_END, &mut unmatched_op_end);

        let (_, _, file_drops, callback_errors, _) = state.loss_snapshot();
        assert_eq!(file_drops, 0);
        assert_eq!(callback_errors, 0);

        let mut drained = Vec::new();
        while let Ok(raw) = file_rx.try_recv() {
            let ptr_size = event_pointer_size(raw.flags);
            let irp = peek_file_irp_ptr(raw.opcode, raw.version, ptr_size, &raw.user_data);
            drained.push((raw.opcode, irp));
        }

        assert_eq!(
            drained,
            vec![
                (fileio_opcode::WRITE, Some(0xA101)),
                (fileio_opcode::OP_END, Some(0xA101)),
                (fileio_opcode::WRITE, Some(0xA102)),
                (fileio_opcode::OP_END, Some(0xA102)),
                (fileio_opcode::WRITE, Some(0xA103)),
                (fileio_opcode::OP_END, Some(0xA103)),
            ]
        );
    }

    #[tokio::test]
    async fn callback_file_queue_drop_counter_tracks_write_overflow_without_leaking_op_end() {
        let (proc_tx, _proc_rx) = mpsc::channel(2);
        let (file_tx, mut file_rx) = mpsc::channel(2);
        let state = Arc::new(EtwCallbackState::new(proc_tx, None, Some(file_tx), None));

        for irp_ptr in [0xB101_u64, 0xB102, 0xB103] {
            let mut payload = build_rw_v3_payload(8, 0, irp_ptr, 0x6000, 0, 1, 128, 0);
            dispatch_test_file_io_record(&state, fileio_opcode::WRITE, &mut payload);
        }

        // Because 0xB103 overflowed the file queue, it was never recorded in active_file_irps,
        // so its trailing OpEnd must be filtered before try_send and not inflate drop counts.
        let mut overflow_op_end = build_op_end_payload(8, 0xB103, 128, 0);
        dispatch_test_file_io_record(&state, fileio_opcode::OP_END, &mut overflow_op_end);

        let (_, _, file_drops, callback_errors, _) = state.loss_snapshot();
        assert_eq!(file_drops, 1);
        assert_eq!(callback_errors, 0);

        let mut retained_irps = Vec::new();
        while let Ok(raw) = file_rx.try_recv() {
            assert_eq!(raw.opcode, fileio_opcode::WRITE);
            let ptr_size = event_pointer_size(raw.flags);
            retained_irps.push(peek_file_irp_ptr(
                raw.opcode,
                raw.version,
                ptr_size,
                &raw.user_data,
            ));
        }
        assert_eq!(retained_irps, vec![Some(0xB101), Some(0xB102)]);
    }

    #[test]
    fn session_kinds_have_distinct_names_and_guids() {
        assert_ne!(
            WindowsEtwSessionKind::Live.session_name(),
            WindowsEtwSessionKind::Record.session_name()
        );
        assert!(!guids_equal(
            &WindowsEtwSessionKind::Live.control_guid(),
            &WindowsEtwSessionKind::Record.control_guid(),
        ));
    }

    #[tokio::test]
    async fn notify_callback_active_signals_once_without_blocking() {
        let (sender, _receiver) = mpsc::channel(1);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(2);
        let state = EtwCallbackState::new(sender, None, None, Some(ready_tx));
        state.notify_callback_active();
        state.notify_callback_active();
        assert_eq!(ready_rx.try_recv(), Ok(StartupSignal::CallbackActive));
        assert!(ready_rx.try_recv().is_err());
    }

    #[test]
    fn stop_properties_for_name_sets_offsets_and_bounds_long_names() {
        let short_name: Vec<u16> = "AgentSight Test\0".encode_utf16().collect();
        let short_props = stop_properties_for_name(&short_name);
        assert_eq!(
            short_props.properties.Wnode.BufferSize,
            size_of::<EtwPropertiesBuffer>() as u32
        );
        assert_eq!(
            short_props.properties.LoggerNameOffset,
            size_of::<EVENT_TRACE_PROPERTIES>() as u32
        );
        assert_eq!(&short_props.logger_name[..short_name.len()], &short_name[..]);

        let oversized_name = vec![b'A' as u16; 200];
        let oversized_props = stop_properties_for_name(&oversized_name);
        assert_eq!(oversized_props.logger_name.last(), Some(&0));
        assert_eq!(oversized_props.logger_name[0], b'A' as u16);
    }
}
