// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Session initialization for headless mode.
//!
//! This module provides the `SessionInitializer` which handles the DAP
//! initialization sequence for headless operation.
//!
//! See <https://microsoft.github.io/debug-adapter-protocol/overview> for the DAP spec.

mod breakpoints;
mod requests;

use std::collections::BTreeMap;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use dapper_access::OverrideToken;
use dapper_access::Policy;
use dapper_access::PolicyReport;
use dapper_dap_protocol::capabilities::Capabilities;
use dapper_dap_protocol::capabilities::apply_capabilities_event;
use dapper_dap_protocol::data_types::ExceptionBreakpointsFilter;
use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::events::EventKind;
use dapper_dap_protocol::events::UnknownEvent;
use dapper_dap_protocol::protocol as dap;
use dapper_dap_protocol::protocol::ProtocolError;
use dapper_dap_protocol::requests::DisconnectArguments;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_dap_protocol::requests::StartDebuggingRequestArguments;
use dapper_dap_protocol::responses::ResponseBody;
use dapper_dap_protocol::responses::RunInTerminalResponseBody;
use dapper_dap_protocol::responses::UnknownResponseBody;
use dapper_session::ExceptionFilterEntry;
use dapper_session::Port;
use dapper_session::SessionId;
use dapper_session::config::ChildSessionConfig;
use dapper_session::config::DebugSessionConfig;
use dapper_session::config::can_resolve_for_parent_backend;
use dapper_session::config::resolve_child_session;
use dapper_tracing::events::TelemetryEvent;
// Re-exported for `ProxyClient::set_exception_breakpoints` in `client.rs`, so it
// builds the same capability-gated request as the headless install path.
pub(crate) use requests::build_set_exception_breakpoints_request;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::trace;
use tracing::warn;

use self::breakpoints::BreakpointGroups;
pub(crate) use self::breakpoints::validate_exception_filter_ids;
use crate::dapper_event::ControlPlaneStatus;
use crate::dapper_event::DapperEvent;
use crate::debug_session_tracker::SessionDisconnect;
use crate::proxy::BackendActivity;
use crate::transport::DuplexChannel;

/// Default timeout for each wait in the DAP initialization handshake;
/// `initTimeoutSecs` in the session config overrides it.
const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Idle timeout for the post-initialization receive loop. If the debug adapter
/// sends no DAP message within this window, the session is treated as hung and
/// fails with an error instead of blocking forever (the loop otherwise only
/// exits on an `Exited`/`Terminated` event or the channel closing).
///
/// This bounds *silence*, not total session length: it is reset on every
/// received message. It is deliberately far more generous than the init
/// handshake timeout — a healthy long-running debuggee, or a session parked at
/// a breakpoint while the client reasons about its next step, can legitimately
/// stay quiet for a long time — so it only trips on a genuinely wedged adapter.
const DEFAULT_RECEIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// How long a session whose debuggee ended waits, after `disconnect`, for the
/// adapter to answer it or exit.
const DEFAULT_SESSION_END_TIMEOUT: Duration = Duration::from_secs(30);

/// The adapter finished the handshake but then sent no DAP message within the
/// receive idle timeout. A distinct type so callers can tell a wedged session
/// from a failed handshake without parsing the message.
#[derive(Debug, thiserror::Error)]
#[error("Timed out after {timeout:?} waiting for a DAP message; the debug session appears hung")]
pub struct SessionHungError {
    pub timeout: Duration,
}

/// How long to wait for what can land after the adapter answered
/// `disconnect`, exited or closed the channel: its last messages, the proxy's
/// answers to its clients, or its exit status.
const ADAPTER_EXIT_GRACE: Duration = Duration::from_millis(500);

/// Status of an initialization stage.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Started,
    Completed,
    Failed,
}

/// Progress events emitted during session initialization.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ProgressEvent {
    /// Dapper spawned the debug adapter process
    AdapterStarted {
        pid: u32,
        #[serde(rename = "elapsed_ms", with = "duration_ms")]
        elapsed: Duration,
    },
    /// The debug adapter process dapper spawned exited before the session was
    /// ready
    AdapterExited {
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        #[serde(rename = "elapsed_ms", with = "duration_ms")]
        elapsed: Duration,
    },
    /// DAP initialization sequence progress
    SessionInit {
        status: Status,
        message: String,
        #[serde(rename = "elapsed_ms", with = "duration_ms")]
        elapsed: Duration,
    },
    /// Session is fully ready for debugging
    SessionReady {
        #[serde(rename = "elapsed_ms", with = "duration_ms")]
        elapsed: Duration,
    },
    /// Dapper control plane is ready
    DapperReady {
        session_id: SessionId,
        control_port: Port,
        /// The access policy the control plane enforces. A dapper that
        /// predates access policies reports none and enforces none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access: Option<PolicyReport>,
        /// The token that lets a control-plane call skip `access`. Only the
        /// launcher reads this event; it must not hand the token to an agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        override_token: Option<OverrideToken>,
        #[serde(rename = "elapsed_ms", with = "duration_ms")]
        elapsed: Duration,
    },
    /// Debug adapter reported the debuggee process
    ProcessStarted {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        system_process_id: Option<i64>,
        #[serde(rename = "elapsed_ms", with = "duration_ms")]
        elapsed: Duration,
    },
    /// Program has stopped (breakpoint, step, exception, exit, etc.)
    ProgramStopped {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
        #[serde(rename = "elapsed_ms", with = "duration_ms")]
        elapsed: Duration,
    },
}

mod duration_ms {
    use std::time::Duration;

    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serializer;

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(d.as_millis() as u64)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let ms = u64::deserialize(d)?;
        Ok(Duration::from_millis(ms))
    }
}

pub enum EventWriter {
    Stdout,
    Writer(Box<dyn Write + Send>),
}

impl EventWriter {
    pub fn stdout() -> Self {
        EventWriter::Stdout
    }

    fn from_writer(writer: impl Write + Send + 'static) -> Self {
        EventWriter::Writer(Box::new(writer))
    }

    #[cfg(unix)]
    pub fn from_raw_fd(fd: i32) -> anyhow::Result<Self> {
        use std::os::unix::io::FromRawFd;

        if fd < 0 {
            anyhow::bail!("--events-fd must be a non-negative file descriptor, got {fd}");
        }
        if fd <= 2 {
            anyhow::bail!("--events-fd must not be stdin (0), stdout (1), or stderr (2), got {fd}");
        }
        // SAFETY: fcntl(F_GETFD) is safe for any fd value — it either
        // returns flags or -1 with errno set, with no side effects.
        let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if fd_flags == -1 {
            anyhow::bail!(
                "--events-fd {fd}: not a valid file descriptor ({})",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: fcntl(F_GETFL) is safe — fd was validated above via
        // F_GETFD, and F_GETFL only reads status flags with no side effects.
        let status_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if status_flags == -1 {
            anyhow::bail!(
                "--events-fd {fd}: failed to get file status ({})",
                std::io::Error::last_os_error()
            );
        }
        let access_mode = status_flags & libc::O_ACCMODE;
        if access_mode != libc::O_WRONLY && access_mode != libc::O_RDWR {
            anyhow::bail!("--events-fd {fd}: file descriptor is not writable");
        }
        // SAFETY: fd has been validated as a valid, writable file descriptor.
        // The caller is responsible for ensuring exclusive ownership (standard
        // Unix fd-passing pattern, see gpg --status-fd).
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        // Set FD_CLOEXEC so this events fd is not inherited by any processes this
        // proxy itself spawns (e.g. grandchildren via its own child sessions).
        // Without this the supervisor's read end would not observe EOF until the
        // entire descendant subtree exits, not just its direct child.
        // SAFETY: fcntl(F_GETFD/F_SETFD) only reads/sets this fd's flags; `file`
        // now owns the fd for the rest of its lifetime.
        let cloexec_set = unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            flags != -1 && libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) != -1
        };
        if !cloexec_set {
            // Essentially impossible for a fd already validated above, but log it
            // rather than silently re-introduce the grandchild-leak this guards.
            warn!(
                "--events-fd {fd}: failed to set FD_CLOEXEC ({}); it may leak into grandchild processes",
                std::io::Error::last_os_error()
            );
        }
        Ok(Self::from_writer(file))
    }

    fn emit(&mut self, event: &ProgressEvent) {
        let Ok(json) = serde_json::to_string(event) else {
            return;
        };
        match self {
            EventWriter::Stdout => {
                if let Err(e) = writeln!(std::io::stdout(), "[DAPPER_SESSION] {}", json) {
                    warn!("Failed to write progress event to stdout: {}", e);
                }
            }
            EventWriter::Writer(writer) => {
                if let Err(e) = writeln!(writer, "{}", json) {
                    warn!("Failed to write progress event to events fd: {}", e);
                } else {
                    let _ = writer.flush();
                }
            }
        }
    }
}

/// Bounded time to wait for the child supervisor to confirm a child session
/// spawned, before failing the `startDebugging` reverse request. The supervisor
/// confirms right after `Command::spawn`, so this only needs to absorb brief
/// scheduling/IO latency.
const CHILD_SPAWN_TIMEOUT: Duration = Duration::from_secs(30);

/// A request from a headless `SessionInitializer` to the child supervisor to
/// spawn a peer `dapper proxy from-config` process for a resolved child session.
///
/// Defined here (rather than in the CLI) so `SessionInitializer`'s spawn channel
/// has no upward dependency on the supervisor implementation.
pub struct ChildSpawnRequest {
    /// The fully-resolved child session configuration.
    pub config: DebugSessionConfig,
    /// Reply channel: the supervisor sends `Ok(())` once the child process has
    /// been spawned (and its temp config written), or `Err` with a reason.
    pub reply: oneshot::Sender<anyhow::Result<()>>,
}

pub struct SessionInitializer {
    config: DebugSessionConfig,
    next_seq: Seq,
    /// Sequence number of the launch/attach request, for matching its response.
    debug_request_seq: Option<Seq>,
    /// Whether the `initialized` event arrived before `wait_for_initialized_event`.
    initialized_received: bool,
    /// Whether the launch/attach response arrived before `wait_for_debug_response`.
    debug_response_received: bool,
    timeout: Duration,
    /// Idle timeout for the post-init receive loop; see
    /// `DEFAULT_RECEIVE_IDLE_TIMEOUT`.
    receive_idle_timeout: Duration,
    /// See `DEFAULT_SESSION_END_TIMEOUT`.
    session_end_timeout: Duration,
    /// Whether the adapter has been sent `disconnect` and has answered it.
    session_disconnect: watch::Receiver<SessionDisconnect>,
    /// Time when initialization started, for progress reporting.
    start_time: Option<Instant>,
    event_writer: EventWriter,
    adapter_pid: Option<u32>,
    adapter_exit: Option<oneshot::Receiver<ExitStatus>>,
    /// The access policy this proxy's control plane enforces, reported in
    /// that control plane's `DAPPER_READY`.
    policy: Option<OwnPolicy>,
    /// The token that lets a control-plane call skip `policy`, reported with
    /// it in this proxy's control plane's `DAPPER_READY`.
    override_token: Option<OverrideToken>,
    /// Set to `true` only when `handshake()` itself returns `Err`, never for
    /// post-handshake receive-loop errors.
    handshake_failed: Option<Arc<AtomicBool>>,
    /// Capabilities reported by the adapter in the `initialize` response.
    /// Captured eagerly so later steps (e.g. `set_exception_breakpoints`)
    /// can consult `exceptionBreakpointFilters` without re-issuing the
    /// request.
    adapter_capabilities: Option<Capabilities>,
    /// Channel to the child supervisor for spawning child sessions in response
    /// to `startDebugging` reverse requests. `None` disables child spawning, so
    /// the reverse request fails closed.
    child_spawn_tx: Option<mpsc::Sender<ChildSpawnRequest>>,
    /// Set by `recv_message`, so an `exited`/`terminated` event that arrives
    /// during the handshake also ends the post-init receive loop.
    debuggee_ended: bool,
    channel_closed: bool,
    /// When set, tracks any message received from the backend adapter (including
    /// secondary-client responses not forwarded to this channel) so the idle
    /// timer reflects actual adapter silence.
    backend_activity: Option<BackendActivity>,
}

/// The access policy this proxy's control plane enforces, and that control
/// plane's session id.
struct OwnPolicy {
    session_id: SessionId,
    policy: Policy,
}

impl SessionInitializer {
    /// `session_disconnect` is the proxy's
    /// [`DebugSessionTracker::session_disconnect`](crate::DebugSessionTracker::session_disconnect).
    pub fn new(
        config: DebugSessionConfig,
        session_disconnect: watch::Receiver<SessionDisconnect>,
    ) -> Self {
        let timeout = config
            .init_timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_INIT_TIMEOUT);
        Self {
            config,
            next_seq: Seq(1),
            debug_request_seq: None,
            initialized_received: false,
            debug_response_received: false,
            timeout,
            receive_idle_timeout: DEFAULT_RECEIVE_IDLE_TIMEOUT,
            session_end_timeout: DEFAULT_SESSION_END_TIMEOUT,
            session_disconnect,
            start_time: None,
            event_writer: EventWriter::stdout(),
            adapter_pid: None,
            adapter_exit: None,
            policy: None,
            override_token: None,
            handshake_failed: None,
            adapter_capabilities: None,
            child_spawn_tx: None,
            debuggee_ended: false,
            channel_closed: false,
            backend_activity: None,
        }
    }

    #[cfg(test)]
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[cfg(test)]
    fn with_receive_idle_timeout(mut self, timeout: Duration) -> Self {
        self.receive_idle_timeout = timeout;
        self
    }

    #[cfg(test)]
    fn with_session_end_timeout(mut self, timeout: Duration) -> Self {
        self.session_end_timeout = timeout;
        self
    }

    pub fn with_event_writer(mut self, event_writer: EventWriter) -> Self {
        self.event_writer = event_writer;
        self
    }

    /// Flag set to `true` only if the DAP initialization handshake fails.
    pub fn with_handshake_failed(mut self, failed: Arc<AtomicBool>) -> Self {
        self.handshake_failed = Some(failed);
        self
    }

    /// The pid of the debug adapter process dapper spawned. `run` reports it
    /// first, as `ADAPTER_STARTED`.
    pub fn with_adapter_pid(mut self, pid: u32) -> Self {
        self.adapter_pid = Some(pid);
        self
    }

    /// The access policy `session_id`'s control plane, this proxy's own,
    /// enforces. `run` reports it in that control plane's `DAPPER_READY`, so a
    /// launcher can tell its policy is in force. A backend that is itself a
    /// dapper proxy relays its own control plane's status too, and the
    /// `DAPPER_READY` for that one reports no policy: it enforces its own.
    pub fn with_policy(mut self, session_id: SessionId, policy: Policy) -> Self {
        self.policy = Some(OwnPolicy { session_id, policy });
        self
    }

    /// The token that lets a control-plane call skip the policy. `run`
    /// reports it with the policy in this proxy's control plane's
    /// `DAPPER_READY`, which only the launcher reads.
    pub fn with_override_token(mut self, token: OverrideToken) -> Self {
        self.override_token = Some(token);
        self
    }

    /// The exit status of the debug adapter process dapper spawned. When the
    /// handshake fails on a closed channel and that adapter exited, `run`
    /// reports `ADAPTER_EXITED` after the failure.
    pub fn with_adapter_exit(mut self, exit_status: oneshot::Receiver<ExitStatus>) -> Self {
        self.adapter_exit = Some(exit_status);
        self
    }

    /// Install the channel to the child supervisor, enabling this headless
    /// session to spawn child sessions in response to `startDebugging` reverse
    /// requests (subject to the `childSessions` config gates).
    pub fn with_child_spawn_tx(mut self, tx: mpsc::Sender<ChildSpawnRequest>) -> Self {
        self.child_spawn_tx = Some(tx);
        self
    }

    /// Supply the proxy's backend activity tracker so secondary-client traffic
    /// resets the post-handshake idle timeout even when nothing is forwarded to
    /// this initializer's channel.
    pub fn with_backend_activity(mut self, backend_activity: BackendActivity) -> Self {
        self.backend_activity = Some(backend_activity);
        self
    }

    fn elapsed(&self) -> Duration {
        self.start_time.map(|t| t.elapsed()).unwrap_or_default()
    }

    /// Whether to advertise the `supportsStartDebuggingRequest` capability. Only
    /// when we can honor it: a supervisor channel is installed (`current_exe`
    /// can fail, leaving none) and, on Unix, spawning is enabled with positive
    /// budgets and at least one rule whose action fits the parent backend. The
    /// per-rule `when` clauses are request-dependent, so they're not checked here
    /// — `resolve_child_session` still fails closed if none match.
    fn supports_start_debugging(&self) -> bool {
        if !cfg!(unix) {
            return false;
        }
        if self.child_spawn_tx.is_none() {
            return false;
        }
        self.config.child_sessions.as_ref().is_some_and(|c| {
            c.spawning_enabled()
                && c.profile
                    .rules
                    .iter()
                    .any(|rule| can_resolve_for_parent_backend(rule, &self.config.spawn_config))
        })
    }

    fn supports_configuration_done(&self) -> bool {
        self.adapter_capabilities
            .as_ref()
            .and_then(|c| c.supports_configuration_done_request)
            .unwrap_or(false)
    }

    /// Receive the next message, processing any that need special handling.
    /// Records the launch/attach response, handles dapper events, then returns the message.
    async fn recv_message(
        &mut self,
        channel: &mut DuplexChannel,
    ) -> anyhow::Result<Option<dap::Message>> {
        let received = loop {
            match channel.recv().await {
                // The stream is still at a message boundary. A dropped response
                // fails its request at once, as the proxy does for its clients.
                Err(ProtocolError::MessageTooLarge(dropped)) => match dropped.failed_response() {
                    Some(response) => break Ok(Some(response.into())),
                    None => warn!("Skipping {dropped}: it was over the size limit"),
                },
                received => break received,
            }
        };
        let msg = match received {
            Ok(Some(msg)) => msg,
            Ok(None) => {
                self.channel_closed = true;
                return Ok(None);
            }
            Err(e) => {
                if matches!(e, ProtocolError::IoError(_)) {
                    self.channel_closed = true;
                }
                return Err(e).context("Failed to receive message");
            }
        };

        match &msg {
            // This arm only matches the launch/attach response (keyed by
            // debug_request_seq).  If it failed, bail immediately so
            // wait_for_initialized_event doesn't block forever waiting for an
            // `initialized` event that will never arrive.
            dap::Message::Response(response)
                if self.debug_request_seq == Some(response.request_seq) =>
            {
                debug!("Received debug response (seq={})", response.request_seq);
                if !response.success {
                    let err_msg = response.error_message();
                    error!("Launch/attach request failed: {}", err_msg);
                    anyhow::bail!(
                        "Debug adapter returned error for launch/attach request: {}",
                        err_msg
                    );
                }
                self.debug_response_received = true;
            }
            dap::Message::Event(event) => match &event.event {
                // Handle dapper control plane event
                EventKind::Unknown(unknown) if unknown.event == "dapper" => {
                    if let Err(e) = self.handle_dapper_event(unknown) {
                        error!("Failed to handle dapper event: {:#}", e);
                    }
                }
                // Handle process event (reports debuggee PID)
                EventKind::Process(process) => {
                    self.event_writer.emit(&ProgressEvent::ProcessStarted {
                        name: process.name.clone(),
                        system_process_id: process.system_process_id,
                        elapsed: self.elapsed(),
                    });
                }
                // Handle program stopped/exited/terminated events
                EventKind::Stopped(_) => self.handle_program_stopped_event(event),
                EventKind::Exited(_) | EventKind::Terminated(_) => {
                    self.debuggee_ended = true;
                    self.handle_program_stopped_event(event);
                }
                // Absorb post-initialize capability updates so later init steps see them.
                EventKind::Capabilities(caps_event) => {
                    apply_capabilities_event(
                        &mut self.adapter_capabilities,
                        caps_event.capabilities.clone(),
                    );
                }
                EventKind::Initialized(_) => {
                    self.initialized_received = true;
                }
                _ => {}
            },
            // Headless mode has no DAP client; route the adapter's reverse
            // requests (`startDebugging` → spawn a child; else → fail closed).
            dap::Message::Request(request) => {
                self.handle_reverse_request(channel, request).await?;
            }
            _ => {}
        }

        Ok(Some(msg))
    }

    /// Route an adapter-originated reverse request. `startDebugging` is handled
    /// by spawning a child session when configured; everything else (and any
    /// `startDebugging` that isn't spawnable) fails closed with a proper
    /// response so the adapter never hangs.
    async fn handle_reverse_request(
        &mut self,
        channel: &mut DuplexChannel,
        request: &dap::Request,
    ) -> anyhow::Result<()> {
        if let RequestCommand::StartDebugging(args) = &request.command {
            return self.handle_start_debugging(channel, request, args).await;
        }
        self.decline_reverse_request(channel, request).await
    }

    /// Handle a `startDebugging` reverse request by resolving and spawning a
    /// child session via the supervisor, replying success only once the child
    /// process is confirmed spawned. Fails closed (a proper failure response —
    /// never a panic, drop, or hang) on any gate: child sessions not configured,
    /// autoSpawn off, depth exhausted, no supervisor channel installed, an
    /// unresolvable request, or a spawn error/timeout.
    async fn handle_start_debugging(
        &mut self,
        channel: &mut DuplexChannel,
        request: &dap::Request,
        args: &StartDebuggingRequestArguments,
    ) -> anyhow::Result<()> {
        // Gate in the handler too — a non-compliant adapter can send this even
        // unadvertised. The gate covers `max_children > 0`, so a deliberate
        // `maxChildren: 0` declines here rather than hitting the no-channel
        // branch below (no channel is installed for a zero cap).
        let enabled = self
            .config
            .child_sessions
            .as_ref()
            .is_some_and(ChildSessionConfig::spawning_enabled);
        if !enabled {
            return self.decline_reverse_request(channel, request).await;
        }

        // autoSpawn is on but no supervisor channel is installed — either
        // `setup_child_supervisor` returned `None` (e.g. `current_exe()` failed,
        // so the capability was never advertised) or a non-compliant adapter
        // sent this unprompted. Fail closed rather than panic, drop, or hang.
        let Some(spawn_tx) = self.child_spawn_tx.clone() else {
            warn!("startDebugging requested but no child-spawn channel is installed; declining");
            return self
                .fail_reverse_request(
                    channel,
                    request,
                    "child-session spawning is not available (no supervisor)",
                )
                .await;
        };

        let child_config = match resolve_child_session(&self.config, args) {
            Ok(config) => config,
            Err(e) => {
                warn!("startDebugging could not be resolved into a child session: {e}");
                return self
                    .fail_reverse_request(
                        channel,
                        request,
                        &format!("startDebugging could not be resolved: {e}"),
                    )
                    .await;
            }
        };

        // Send to the supervisor and await spawn confirmation (bounded) so the
        // ack is sent only after the child process actually spawned.
        let (reply_tx, reply_rx) = oneshot::channel();
        let spawn_request = ChildSpawnRequest {
            config: child_config,
            reply: reply_tx,
        };
        if spawn_tx.send(spawn_request).await.is_err() {
            return self
                .fail_reverse_request(channel, request, "child supervisor is unavailable")
                .await;
        }

        match tokio::time::timeout(CHILD_SPAWN_TIMEOUT, reply_rx).await {
            Ok(Ok(Ok(()))) => {
                info!("Spawned child debug session for startDebugging reverse request");
                self.send_reverse_response(channel, request, true, None)
                    .await
            }
            Ok(Ok(Err(e))) => {
                self.fail_reverse_request(
                    channel,
                    request,
                    &format!("failed to spawn child session: {e}"),
                )
                .await
            }
            Ok(Err(_)) => {
                self.fail_reverse_request(
                    channel,
                    request,
                    "child supervisor dropped the spawn request",
                )
                .await
            }
            Err(_) => {
                self.fail_reverse_request(
                    channel,
                    request,
                    "timed out waiting for child session to spawn",
                )
                .await
            }
        }
    }

    /// Send a failure `Response` to an adapter reverse request with a custom
    /// message.
    async fn fail_reverse_request(
        &mut self,
        channel: &mut DuplexChannel,
        request: &dap::Request,
        message: &str,
    ) -> anyhow::Result<()> {
        self.send_reverse_response(channel, request, false, Some(message.to_string()))
            .await
    }

    /// Decline an unsupported adapter reverse request with a generic failure
    /// `Response` so the adapter never hangs.
    async fn decline_reverse_request(
        &mut self,
        channel: &mut DuplexChannel,
        request: &dap::Request,
    ) -> anyhow::Result<()> {
        let command = request.command_name();
        warn!("Declining unsupported reverse request '{command}' in headless mode");
        let message =
            format!("dapper headless session does not support the '{command}' reverse request");
        self.send_reverse_response(channel, request, false, Some(message))
            .await
    }

    /// Build and send a `Response` for an adapter-originated reverse request,
    /// echoing the inbound `request_seq` so the adapter can correlate it. The
    /// body matches the request command where a dedicated `ResponseBody` variant
    /// exists, falling back to a protocol-`Unknown` body keyed by the command
    /// name (keeping the match total).
    async fn send_reverse_response(
        &mut self,
        channel: &mut DuplexChannel,
        request: &dap::Request,
        success: bool,
        message: Option<String>,
    ) -> anyhow::Result<()> {
        let body = match &request.command {
            RequestCommand::StartDebugging(_) => ResponseBody::StartDebugging,
            RequestCommand::RunInTerminal(_) => {
                ResponseBody::RunInTerminal(RunInTerminalResponseBody::default())
            }
            _ => ResponseBody::Unknown(UnknownResponseBody {
                command: request.command_name().to_string(),
                body: None,
                extra: Default::default(),
            }),
        };

        let seq = self.next_seq;
        self.next_seq = self.next_seq.next();
        let response = dap::Response {
            seq,
            request_seq: request.seq,
            success,
            message,
            body,
        };
        let sent = channel.send(response.into()).await;
        self.channel_closed |= sent.is_err();
        sent.context("Failed to send reverse-request response")?;
        Ok(())
    }

    fn handle_dapper_event(&mut self, event: &UnknownEvent) -> anyhow::Result<()> {
        let body = event.body.as_ref().context("dapper event missing body")?;

        let dapper_event: DapperEvent =
            serde_json::from_value(body.clone()).context("failed to parse dapper event")?;

        match dapper_event {
            DapperEvent::ControlPlaneStatus(status) => self.handle_control_plane_status(status),
            DapperEvent::Unknown => {
                debug!("Ignoring unknown dapper event");
                Ok(())
            }
        }
    }

    fn handle_control_plane_status(&mut self, status: ControlPlaneStatus) -> anyhow::Result<()> {
        if !status.success {
            let msg = status.message.as_deref().unwrap_or("unknown error");
            anyhow::bail!("control plane status failed: {}", msg);
        }

        let port = status.port.context("control plane status missing port")?;
        let own = self
            .policy
            .as_ref()
            .filter(|own| own.session_id == status.session_id);
        let access = own.map(|own| PolicyReport::from(own.policy));
        let override_token = own.and(self.override_token.clone());
        self.event_writer.emit(&ProgressEvent::DapperReady {
            session_id: status.session_id,
            control_port: port,
            access,
            override_token,
            elapsed: self.elapsed(),
        });
        Ok(())
    }

    fn handle_program_stopped_event(&mut self, event: &dap::Event) {
        match &event.event {
            EventKind::Stopped(stopped) => {
                let reason = stopped.reason.to_string();
                self.event_writer.emit(&ProgressEvent::ProgramStopped {
                    reason,
                    exit_code: None,
                    elapsed: self.elapsed(),
                });
            }
            EventKind::Exited(exited) => {
                self.event_writer.emit(&ProgressEvent::ProgramStopped {
                    reason: "exited".to_owned(),
                    exit_code: Some(exited.exit_code),
                    elapsed: self.elapsed(),
                });
            }
            EventKind::Terminated(_) => {
                self.event_writer.emit(&ProgressEvent::ProgramStopped {
                    reason: "terminated".to_owned(),
                    exit_code: None,
                    elapsed: self.elapsed(),
                });
            }
            _ => {}
        }
    }

    /// Run the DAP handshake, then receive messages until the debuggee exits or
    /// terminates or the channel closes. A session whose debuggee ended then
    /// makes sure the adapter was sent `disconnect` and waits for the adapter
    /// to finish. Fails if the handshake fails, or if the adapter then stays
    /// silent for the receive idle timeout.
    ///
    /// Per DAP spec, the handshake is:
    /// 1. Send initialize request, wait for response
    /// 2. Send launch/attach request (don't block for response)
    /// 3. Wait for initialized event
    /// 4. Send configuration (breakpoints, etc.)
    /// 5. Send configurationDone if the adapter supports it, wait for response
    /// 6. Wait for launch/attach response (may come after configurationDone)
    pub async fn run(mut self, mut channel: DuplexChannel) -> anyhow::Result<()> {
        self.start_time = Some(Instant::now());
        if let Some(pid) = self.adapter_pid {
            self.event_writer.emit(&ProgressEvent::AdapterStarted {
                pid,
                elapsed: Duration::ZERO,
            });
        }
        self.event_writer.emit(&ProgressEvent::SessionInit {
            status: Status::Started,
            message: "Starting DAP initialization".into(),
            elapsed: Duration::ZERO,
        });
        info!("Starting DAP initialization sequence");

        if let Err(e) = self.handshake(&mut channel).await {
            if let Some(failed) = &self.handshake_failed {
                failed.store(true, Ordering::SeqCst);
            }
            self.event_writer.emit(&ProgressEvent::SessionInit {
                status: Status::Failed,
                message: format!("{e:#}"),
                elapsed: self.elapsed(),
            });
            // After the failure event: a shutdown can exit the process during this wait.
            self.report_adapter_exit().await;
            return Err(e);
        }

        let elapsed = self.elapsed();
        self.event_writer.emit(&ProgressEvent::SessionInit {
            status: Status::Completed,
            message: "DAP initialization complete".into(),
            elapsed,
        });
        self.event_writer
            .emit(&ProgressEvent::SessionReady { elapsed });
        let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        info!(
            dapper_event = %TelemetryEvent::DapInitSuccess,
            duration_ms, "DAP initialization complete, continuing to receive messages"
        );

        self.receive_messages_until_closed(&mut channel).await?;

        Ok(())
    }

    async fn report_adapter_exit(&mut self) {
        if !self.channel_closed {
            return;
        }
        let Some(exit_status) = self.adapter_exit.take() else {
            return;
        };
        let Ok(Ok(status)) = tokio::time::timeout(ADAPTER_EXIT_GRACE, exit_status).await else {
            return;
        };
        #[cfg(unix)]
        let signal = status.signal();
        #[cfg(not(unix))]
        let signal = None;
        self.event_writer.emit(&ProgressEvent::AdapterExited {
            exit_code: status.code(),
            signal,
            elapsed: self.elapsed(),
        });
    }

    async fn handshake(&mut self, channel: &mut DuplexChannel) -> anyhow::Result<()> {
        self.initialize(channel).await?;
        self.send_debug_request(channel).await?;
        self.wait_for_initialized_event(channel).await?;
        // Build the breakpoint groups once and thread them into both
        // install steps; otherwise each step re-iterates the config and
        // they could drift if grouping ever gains validation/dedup logic.
        let groups = BreakpointGroups::from_breakpoints(&self.config.breakpoints);
        self.set_breakpoints(channel, &groups).await?;
        self.set_exception_breakpoints(channel, &groups).await?;
        self.configuration_done(channel).await?;
        self.wait_for_debug_response(channel).await
    }

    async fn initialize(&mut self, channel: &mut DuplexChannel) -> anyhow::Result<()> {
        debug!("Sending initialize request");
        let request = requests::initialize(
            self.config.initialize_args.as_ref(),
            self.supports_start_debugging(),
        )?;
        let response = self.request(channel, request).await?;
        response.check_success()?;
        // Capture capabilities only on success — DAP doesn't define the
        // body shape for failed initialize responses, so storing whatever
        // happens to be there could mislead later steps that consult
        // `adapter_capabilities` (e.g. `set_exception_breakpoints`).
        if let ResponseBody::Initialize(Some(caps)) = &response.body {
            self.adapter_capabilities = Some(caps.clone());
        }
        Ok(())
    }

    /// Send the launch/attach request but don't wait for its response.
    /// Per DAP spec, the response may not come until after configurationDone.
    async fn send_debug_request(&mut self, channel: &mut DuplexChannel) -> anyhow::Result<()> {
        let debug_request = self
            .config
            .debug_request
            .as_ref()
            .context("No debug_request in config")?;

        debug!("Sending debug request (launch/attach)");
        let request = requests::debug_request(debug_request);
        let seq = self.send(channel, request).await?;
        self.debug_request_seq = Some(seq);

        debug!(
            "Debug request sent (seq={}), will wait for response later",
            seq
        );
        Ok(())
    }

    /// Wait for the initialized event from the debug adapter.
    /// Per DAP spec, this event signals that the DA is ready to receive configuration.
    async fn wait_for_initialized_event_no_timeout(
        &mut self,
        channel: &mut DuplexChannel,
    ) -> anyhow::Result<()> {
        if self.initialized_received {
            debug!("Using previously received initialized event");
            return Ok(());
        }
        debug!("Waiting for initialized event");
        loop {
            let Some(msg) = self.recv_message(channel).await? else {
                anyhow::bail!("Channel closed while waiting for initialized event");
            };

            if self.initialized_received {
                debug!("Received initialized event");
                return Ok(());
            }
            trace!(
                "Received message while waiting for initialized: {:?}",
                msg.message_type()
            );
        }
    }

    async fn wait_for_initialized_event(
        &mut self,
        channel: &mut DuplexChannel,
    ) -> anyhow::Result<()> {
        tokio::time::timeout(
            self.timeout,
            self.wait_for_initialized_event_no_timeout(channel),
        )
        .await
        .context("Timed out waiting for initialized event")?
    }

    /// Wait for the launch/attach response.
    /// It may have already arrived (see `debug_response_received`) or may come now.
    async fn wait_for_debug_response(&mut self, channel: &mut DuplexChannel) -> anyhow::Result<()> {
        if self.debug_response_received {
            debug!("Using previously received debug response");
            return Ok(());
        }

        let debug_seq = self
            .debug_request_seq
            .context("No debug request was sent")?;

        debug!("Waiting for debug response (seq={})", debug_seq);
        let response = self
            .wait_for_response(channel, debug_seq, "launch/attach")
            .await?;
        response.check_success()
    }

    async fn set_breakpoints(
        &mut self,
        channel: &mut DuplexChannel,
        groups: &BreakpointGroups,
    ) -> anyhow::Result<()> {
        // `groups` carries source, function, and exception buckets; this
        // step issues only the source and function setBreakpoints requests.
        // Exception filters are sent separately by
        // `set_exception_breakpoints` after this returns.
        let has_source_or_function =
            groups.source_breakpoints().count() > 0 || !groups.function_breakpoints().is_empty();
        if !has_source_or_function {
            debug!("No source or function breakpoints to set");
            return Ok(());
        }

        for (path, lines) in groups.source_breakpoints() {
            debug!("Setting breakpoints in {} at lines {:?}", path, lines);
            let request = requests::set_breakpoints(path, lines);
            let response = self.request(channel, request).await?;

            if !response.success {
                warn!(
                    "setBreakpoints for {} failed: {}",
                    path,
                    response.message.as_deref().unwrap_or_default()
                );
            }
        }

        let function_bps = groups.function_breakpoints();
        if function_bps.is_empty() {
            return Ok(());
        }
        let supports_function_breakpoints = self
            .adapter_capabilities
            .as_ref()
            .and_then(|c| c.supports_function_breakpoints)
            .unwrap_or(false);
        if !supports_function_breakpoints {
            warn!(
                skipped = ?function_bps,
                "adapter does not advertise supportsFunctionBreakpoints; skipping {} function breakpoint(s)",
                function_bps.len(),
            );
            return Ok(());
        }

        debug!("Setting function breakpoints: {:?}", function_bps);
        let request = requests::set_function_breakpoints(function_bps);
        let response = self.request(channel, request).await?;
        if !response.success {
            warn!(
                "setFunctionBreakpoints failed: {}",
                response.message.as_deref().unwrap_or_default()
            );
        }

        Ok(())
    }

    /// Send the `setExceptionBreakpoints` request between `setBreakpoints`
    /// and `configurationDone`, per the DAP spec ordering.
    ///
    /// Validation (per design):
    /// 1. If the adapter advertises no exception filters at all, install
    ///    nothing, with a debug log when no explicit `Exception` entries are in
    ///    config (avoids spamming startup), or a warn log listing the
    ///    skipped filter ids when there are explicit entries (so users
    ///    don't lose their config silently). Init succeeds either way.
    /// 2. If the adapter advertises filters and the config references an
    ///    unknown filter id, bail with the valid ids — the config is wrong
    ///    and silent skipping would mask a typo.
    /// 3. Adapter-rejected response is logged at warn (not bailed) so the
    ///    rest of init can complete; matches the function-bp pattern.
    /// 4. With nothing to install, an adapter that does not advertise
    ///    `supportsConfigurationDoneRequest` still gets an empty request: per
    ///    the spec's `initialized` sequence it is the end-of-configuration signal.
    async fn set_exception_breakpoints(
        &mut self,
        channel: &mut DuplexChannel,
        groups: &BreakpointGroups,
    ) -> anyhow::Result<()> {
        let explicit = groups.exception_filters();

        let advertised: &[ExceptionBreakpointsFilter] = self
            .adapter_capabilities
            .as_ref()
            .and_then(|c| c.exception_breakpoint_filters.as_deref())
            .unwrap_or(&[]);

        if advertised.is_empty() {
            if explicit.is_empty() {
                debug!("Adapter advertises no exception breakpoint filters; nothing to install");
            } else {
                let skipped: Vec<&str> = explicit.iter().map(|e| e.filter.as_str()).collect();
                warn!(
                    skipped = ?skipped,
                    "adapter advertises no exception breakpoint filters; skipping {} config-requested filter(s)",
                    skipped.len(),
                );
            }
            return self.send_legacy_end_of_configuration(channel).await;
        }

        // Validate explicit filter ids against the advertised set — this is
        // initialization-fatal because a typo in the config would
        // otherwise silently fall through.
        validate_exception_filter_ids(advertised, explicit.iter().map(|e| e.filter.as_str()))
            .context("in launch config")?;

        // Merge: defaults (if opted in) first, then explicit list overrides
        // by filter id. Use BTreeMap so iteration is deterministic by id.
        let mut merged: BTreeMap<String, ExceptionFilterEntry> = BTreeMap::new();
        if self.config.install_default_exception_breakpoints {
            for f in advertised.iter().filter(|f| f.default == Some(true)) {
                merged.insert(
                    f.filter.clone(),
                    ExceptionFilterEntry {
                        filter: f.filter.clone(),
                        condition: None,
                    },
                );
            }
        }
        for entry in explicit {
            merged.insert(entry.filter.clone(), entry.clone());
        }

        if merged.is_empty() {
            debug!("No exception breakpoints to install");
            return self.send_legacy_end_of_configuration(channel).await;
        }

        // `merged.into_values()` already iterates in BTreeMap key order, so
        // `merged_vec` is sorted by filter id. The builder also sorts
        // defensively, which is redundant on this path but keeps the
        // builder safe for any other caller.
        let merged_vec: Vec<ExceptionFilterEntry> = merged.into_values().collect();
        let (request, effective) = build_set_exception_breakpoints_request(
            &merged_vec,
            self.adapter_capabilities.as_ref(),
        );

        // The builder logs each condition drop at warn level individually,
        // so we don't need an aggregate count here — log just the sent count.
        debug!(
            count = effective.len(),
            "Sending setExceptionBreakpoints request"
        );
        let response = self.request(channel, request).await?;
        if !response.success {
            warn!(
                "setExceptionBreakpoints failed: {}",
                response.message.as_deref().unwrap_or_default()
            );
        }
        Ok(())
    }

    async fn send_legacy_end_of_configuration(
        &mut self,
        channel: &mut DuplexChannel,
    ) -> anyhow::Result<()> {
        if self.supports_configuration_done() {
            return Ok(());
        }
        debug!(
            "Sending empty setExceptionBreakpoints: adapter does not advertise supportsConfigurationDoneRequest"
        );
        let (request, _) =
            build_set_exception_breakpoints_request(&[], self.adapter_capabilities.as_ref());
        let response = self.request(channel, request).await?;
        if !response.success {
            warn!(
                "setExceptionBreakpoints failed: {}",
                response.message.as_deref().unwrap_or_default()
            );
        }
        Ok(())
    }

    async fn configuration_done(&mut self, channel: &mut DuplexChannel) -> anyhow::Result<()> {
        if !self.supports_configuration_done() {
            debug!(
                "Skipping configurationDone request: adapter does not advertise supportsConfigurationDoneRequest"
            );
            return Ok(());
        }
        debug!("Sending configurationDone request");
        let request = requests::configuration_done();
        let response = self.request(channel, request).await?;
        response.check_success()
    }

    async fn send(
        &mut self,
        channel: &mut DuplexChannel,
        mut request: dap::Request,
    ) -> anyhow::Result<Seq> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.next();
        request.seq = seq;

        let sent = channel.send(request.into()).await;
        self.channel_closed |= sent.is_err();
        sent.context("Failed to send request")?;

        Ok(seq)
    }

    /// Send a request and wait for its response (with timeout).
    async fn request(
        &mut self,
        channel: &mut DuplexChannel,
        request: dap::Request,
    ) -> anyhow::Result<dap::Response> {
        let command = request.command_name().to_owned();
        let seq = self.send(channel, request).await?;
        self.wait_for_response(channel, seq, &command).await
    }

    async fn wait_for_response_no_timeout(
        &mut self,
        channel: &mut DuplexChannel,
        seq: Seq,
        command: &str,
    ) -> anyhow::Result<dap::Response> {
        loop {
            let Some(msg) = self.recv_message(channel).await? else {
                anyhow::bail!("Channel closed while waiting for `{command}` response");
            };

            match msg {
                dap::Message::Response(response) if response.request_seq == seq => {
                    return Ok(response);
                }
                other => {
                    trace!(
                        "Received message while waiting for response: {:?}",
                        other.message_type()
                    );
                }
            }
        }
    }

    async fn wait_for_response(
        &mut self,
        channel: &mut DuplexChannel,
        seq: Seq,
        command: &str,
    ) -> anyhow::Result<dap::Response> {
        let timeout = self.timeout;
        tokio::time::timeout(
            timeout,
            self.wait_for_response_no_timeout(channel, seq, command),
        )
        .await
        .with_context(|| format!("Timed out after {timeout:?} waiting for `{command}` response"))?
    }

    async fn receive_messages_until_closed(
        &mut self,
        channel: &mut DuplexChannel,
    ) -> anyhow::Result<()> {
        let idle_timeout = self.receive_idle_timeout;
        let backend_activity = self.backend_activity.clone();
        while !self.debuggee_ended {
            let mut deadline = tokio::time::Instant::now() + idle_timeout;
            // Pin one receive future across deadline extensions: `Message::read`
            // is not cancel-safe, so dropping it mid-frame would corrupt the stream.
            let received = {
                let recv = self.recv_message(channel);
                tokio::pin!(recv);
                loop {
                    tokio::select! {
                        received = &mut recv => break received,
                        () = tokio::time::sleep_until(deadline) => {
                            if let Some(next_deadline) = backend_activity
                                .as_ref()
                                .map(|activity| activity.last_activity() + idle_timeout)
                                .filter(|&next| next > deadline)
                            {
                                deadline = next_deadline;
                                continue;
                            }
                            error!(
                                "No DAP message received in {:?}; treating the session as hung",
                                idle_timeout
                            );
                            return Err(SessionHungError {
                                timeout: idle_timeout,
                            }
                            .into());
                        }
                    }
                }
            };

            match received {
                Ok(Some(msg)) => trace!("Received message: {:?}", msg.message_type()),
                Ok(None) => {
                    debug!("Channel closed, init client exiting");
                    return Ok(());
                }
                Err(e) => {
                    error!("Error receiving message: {:#}", e);
                    return Err(e);
                }
            }
        }
        debug!("Debuggee ended, ending the session");
        self.end_session(channel).await;
        Ok(())
    }

    /// End the session the way a DAP client does once the debuggee is gone:
    /// within `session_end_timeout`, send `disconnect` unless a client already
    /// has and wait for the adapter to answer the first one or to exit, then
    /// keep reading for `ADAPTER_EXIT_GRACE`, even once the channel
    /// closes. Either the answer or the exit ends the wait, since an adapter
    /// may exit only once its client closes, or leave the channel open after
    /// it exits. What is read meanwhile is dropped unhandled: a reverse
    /// request gets no answer and an event is not reported.
    async fn end_session(&mut self, channel: &mut DuplexChannel) {
        let timeout = self.session_end_timeout;
        let wait_deadline = tokio::time::Instant::now() + timeout;
        if *self.session_disconnect.borrow() == SessionDisconnect::NotSent {
            let disconnect = dap::Request::new(RequestCommand::Disconnect(Some(
                DisconnectArguments::default(),
            )));
            let sent = tokio::time::timeout_at(wait_deadline, self.send(channel, disconnect)).await;
            if !matches!(sent, Ok(Ok(_))) {
                debug!("Not disconnecting: {sent:?}");
            }
        }
        let mut session_disconnect = self.session_disconnect.clone();
        let answered = async move {
            let answer = session_disconnect
                .wait_for(|disconnect| *disconnect == SessionDisconnect::Answered)
                .await;
            if answer.is_err() {
                debug!("The proxy is gone, so no answer to `disconnect` is coming");
            }
        };
        let adapter_exit = self.adapter_exit.take();
        let exited = async move {
            match adapter_exit {
                Some(exit_status) => {
                    let _ = exit_status.await;
                }
                None => std::future::pending().await,
            }
        };
        // One read for the whole wait: `Message::read` is not cancel-safe.
        let drained = read_until_closed(channel);
        tokio::pin!(drained);
        let waited = tokio::time::timeout_at(wait_deadline, async {
            tokio::select! {
                () = answered => true,
                () = exited => true,
                () = &mut drained => false,
            }
        })
        .await;
        let channel_open = waited.unwrap_or_else(|_| {
            warn!("The debug adapter neither answered `disconnect` nor exited within {timeout:?}");
            true
        });

        // The control plane may still be giving a client the adapter's answer.
        let grace_deadline = tokio::time::Instant::now() + ADAPTER_EXIT_GRACE;
        if channel_open {
            let _ = tokio::time::timeout_at(grace_deadline, &mut drained).await;
        }
        tokio::time::sleep_until(grace_deadline).await;
    }
}

async fn read_until_closed(channel: &mut DuplexChannel) {
    while let Ok(Some(_)) = channel.recv().await {}
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use dapper_config::DapperConfig;
    use dapper_dap_protocol::capabilities::Capabilities;
    use dapper_dap_protocol::data_types::Thread;
    use dapper_dap_protocol::data_types::ThreadId;
    use dapper_dap_protocol::enums::StoppedReason;
    use dapper_dap_protocol::events::CapabilitiesEventBody;
    use dapper_dap_protocol::events::EventKind;
    use dapper_dap_protocol::events::ExitedEventBody;
    use dapper_dap_protocol::events::OutputEventBody;
    use dapper_dap_protocol::events::StoppedEventBody;
    use dapper_dap_protocol::protocol::MAX_DAP_MESSAGE_SIZE;
    use dapper_dap_protocol::requests::RequestCommand;
    use dapper_dap_protocol::requests::SetExceptionBreakpointsArguments;
    use dapper_dap_protocol::responses::ResponseBody;
    use dapper_dap_protocol::responses::ThreadsResponseBody;
    use dapper_session::Expansion;
    use dapper_session::config::BreakpointSpec;
    use dapper_session::config::DebugRequest;
    use dapper_session::config::SpawnConfig;
    use dapper_session::config::StdioSpawnConfig;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::backend::Backend;
    use crate::client::ClientId;
    use crate::client::ProxyClient;
    use crate::proxy::ProxyServer;

    /// Protocol state for the mock backend
    #[derive(Debug, Clone, Copy, PartialEq)]
    #[expect(
        clippy::enum_variant_names,
        reason = "test mock states read clearly with the shared protocol-phase prefix"
    )]
    enum MockState {
        /// Waiting for initialize request
        WaitingForInitialize,
        /// Waiting for launch/attach request
        WaitingForDebugRequest,
        /// Waiting for configurationDone (initialized event sent)
        WaitingForConfigurationDone,
    }

    /// DAP spec-compliant mock backend with strict protocol enforcement.
    /// Returns error when messages arrive out of order.
    ///
    /// Expected sequence:
    /// 1. initialize request → initialize response
    /// 2. launch/attach request → initialized EVENT (response deferred)
    /// 3. configurationDone request → configurationDone response + deferred launch/attach response
    async fn mock_backend(mut channel: DuplexChannel) -> anyhow::Result<()> {
        let mut state = MockState::WaitingForInitialize;
        let mut pending_debug_request: Option<dap::Request> = None;
        let mut seq: Seq = 1.into();

        while let Ok(Some(msg)) = channel.recv().await {
            if let dap::Message::Request(req) = msg {
                match (&state, &req.command) {
                    (MockState::WaitingForInitialize, RequestCommand::Initialize(_)) => {
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::Initialize(Some(Capabilities {
                                supports_configuration_done_request: Some(true),
                                ..Default::default()
                            })),
                        };
                        seq = seq.next();
                        channel
                            .send(response.into())
                            .await
                            .context("Failed to send initialize response")?;
                        state = MockState::WaitingForDebugRequest;
                    }

                    (
                        MockState::WaitingForDebugRequest,
                        RequestCommand::Launch(_) | RequestCommand::Attach(_),
                    ) => {
                        pending_debug_request = Some(req);
                        let initialized_event = dap::Event {
                            seq,
                            event: EventKind::Initialized(Default::default()),
                        };
                        seq = seq.next();
                        channel
                            .send(initialized_event.into())
                            .await
                            .context("Failed to send initialized event")?;
                        state = MockState::WaitingForConfigurationDone;
                    }

                    (
                        MockState::WaitingForConfigurationDone,
                        RequestCommand::ConfigurationDone(_),
                    ) => {
                        let config_response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::ConfigurationDone,
                        };
                        seq = seq.next();
                        channel
                            .send(config_response.into())
                            .await
                            .context("Failed to send configurationDone response")?;

                        // Send deferred launch/attach response
                        if let Some(debug_req) = pending_debug_request.take() {
                            let debug_response_body = match &debug_req.command {
                                RequestCommand::Launch(_) => ResponseBody::Launch,
                                RequestCommand::Attach(_) => ResponseBody::Attach,
                                _ => unreachable!(),
                            };
                            let debug_response = dap::Response {
                                seq,
                                request_seq: debug_req.seq,
                                success: true,
                                message: None,
                                body: debug_response_body,
                            };
                            channel
                                .send(debug_response.into())
                                .await
                                .context("Failed to send debug response")?;
                        }
                        return Ok(());
                    }

                    // Invalid: out-of-order request
                    (current_state, cmd) => {
                        anyhow::bail!(
                            "Protocol violation: received '{}' in state {:?}",
                            cmd.command_name(),
                            current_state
                        );
                    }
                }
            }
        }

        anyhow::bail!("Channel closed before completion, state: {:?}", state)
    }

    #[tokio::test]
    async fn test_initialization_sequence() {
        let config = DebugSessionConfig::builder()
            .spawn_config(SpawnConfig::Stdio(StdioSpawnConfig {
                cmd: "test".to_owned(),
                args: vec![],
                new_session: false,
            }))
            .debug_request(DebugRequest::Launch(
                serde_json::from_value(serde_json::json!({
                    "program": "/path/to/program"
                }))
                .unwrap(),
            ))
            .install_default_exception_breakpoints(false)
            .build();

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend(server));

        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(1));
        let result = initializer.run(client).await;

        // Check that both the client and mock succeeded
        let backend_result = backend_handle.await.expect("backend task panicked");
        assert!(
            backend_result.is_ok(),
            "Mock backend failed: {:?}",
            backend_result
        );
        assert!(result.is_ok(), "SessionInitializer failed: {:?}", result);
    }

    #[tokio::test]
    async fn test_initialization_fails_without_debug_request() {
        let config = DebugSessionConfig::builder()
            .spawn_config(SpawnConfig::Stdio(StdioSpawnConfig {
                cmd: "test".to_owned(),
                args: vec![],
                new_session: false,
            }))
            .install_default_exception_breakpoints(false)
            .build();

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend(server));

        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(1));
        let result = initializer.run(client).await;

        backend_handle.abort();
        assert!(result.is_err());
    }

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_failed_initialize_emits_session_init_failed() {
        let events = SharedBuf::default();
        let (mut server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(async move {
            let Some(dap::Message::Request(req)) = server.recv().await? else {
                anyhow::bail!("expected the initialize request");
            };
            let response = dap::Response {
                seq: 1.into(),
                request_seq: req.seq,
                success: false,
                message: Some("adapter refused".to_owned()),
                body: ResponseBody::Initialize(None),
            };
            server.send(response.into()).await
        });

        let result = SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .with_timeout(Duration::from_secs(2))
            .with_event_writer(EventWriter::Writer(Box::new(events.clone())))
            .run(client)
            .await;

        backend_handle.await.expect("backend panicked").unwrap();
        result.expect_err("a failed initialize response must fail init");
        let output = String::from_utf8(events.0.lock().unwrap().clone()).unwrap();
        let last: serde_json::Value =
            serde_json::from_str(output.lines().last().expect("events were emitted")).unwrap();
        assert_eq!(last["stage"], "SESSION_INIT", "got {output}");
        assert_eq!(last["status"], "failed", "got {output}");
        let message = last["message"].as_str().expect("message is a string");
        assert!(
            message.contains("initialize"),
            "the failure should name the failed step, got: {message}"
        );
    }

    #[tokio::test]
    async fn test_receive_loop_propagates_protocol_error() {
        let (client_side, mut peer) = tokio::io::duplex(1024);
        let (client_read, client_write) = tokio::io::split(client_side);
        let mut client = DuplexChannel::from_streams(Box::new(client_write), Box::new(client_read));
        let peer_handle = tokio::spawn(async move {
            peer.write_all(b"Not-A-Header\r\n\r\n").await.unwrap();
        });

        let mut initializer =
            SessionInitializer::new(launch_config(vec![], false), untracked_disconnect());
        let err = initializer
            .receive_messages_until_closed(&mut client)
            .await
            .expect_err("a protocol error in the post-handshake loop must fail the session");
        peer_handle.await.expect("peer panicked");
        assert!(
            format!("{err:#}").contains("Invalid DAP message header"),
            "unexpected error: {err:#}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn test_adapter_exit_is_reported_when_adapter_crashes_mid_frame() {
        let events = SharedBuf::default();
        let (client_side, mut peer) = tokio::io::duplex(1024);
        let (client_read, client_write) = tokio::io::split(client_side);
        let client = DuplexChannel::from_streams(Box::new(client_write), Box::new(client_read));
        let (exit_status_tx, adapter_exit) = oneshot::channel();
        let backend_handle = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let _ = peer.read(&mut buf).await;
            peer.write_all(b"Content-Length: 100\r\n\r\n{\"type\":")
                .await
                .unwrap();
            drop(peer);
            let _ = exit_status_tx.send(ExitStatus::from_raw(libc::SIGSEGV));
        });

        SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .with_event_writer(EventWriter::Writer(Box::new(events.clone())))
            .with_adapter_exit(adapter_exit)
            .run(client)
            .await
            .expect_err("a truncated frame must fail init");

        backend_handle.await.expect("backend panicked");
        let events = json_lines(&events);
        assert!(
            events
                .iter()
                .any(|event| event["stage"] == "ADAPTER_EXITED"
                    && event["signal"] == libc::SIGSEGV),
            "expected ADAPTER_EXITED after mid-frame crash, got {events:?}"
        );
    }

    #[tokio::test]
    async fn test_receive_loop_skips_a_message_too_large_to_parse() {
        let events = SharedBuf::default();
        let (mut proxy, mut client) = DuplexChannel::in_memory(64 * 1024);
        let oversized = dap::Event::new(EventKind::Output(OutputEventBody {
            output: "x".repeat(usize::try_from(MAX_DAP_MESSAGE_SIZE + 1).unwrap()),
            ..Default::default()
        }));
        let stopped = dap::Event::new(EventKind::Stopped(StoppedEventBody {
            reason: StoppedReason::Breakpoint,
            ..Default::default()
        }));
        let proxy_handle = tokio::spawn(async move {
            for event in [
                oversized,
                stopped,
                dap::Event::new(EventKind::Terminated(None)),
            ] {
                proxy.send(event.into()).await?;
            }
            anyhow::Ok(proxy)
        });
        let mut initializer =
            SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
                .with_event_writer(EventWriter::Writer(Box::new(events.clone())));

        initializer
            .receive_messages_until_closed(&mut client)
            .await
            .expect("the session should end when the debuggee terminates");

        proxy_handle.await.expect("proxy panicked").unwrap();
        let stops: Vec<_> = json_lines(&events)
            .into_iter()
            .filter(|event| event["stage"] == "PROGRAM_STOPPED")
            .map(|event| event["reason"].clone())
            .collect();
        assert_eq!(
            stops,
            ["breakpoint", "terminated"],
            "the session should read on past the message too large to parse"
        );
    }

    /// Which message `mock_backend_sending_oversized` sends over the size limit.
    enum Oversized {
        /// An `output` event before `initialized`.
        Event,
        /// The `launch` response.
        LaunchResponse,
    }

    /// Mock backend that runs the launch handshake with one oversized message,
    /// then ends the debuggee.
    async fn mock_backend_sending_oversized(
        mut channel: DuplexChannel,
        oversized: Oversized,
    ) -> anyhow::Result<()> {
        let huge = "x".repeat(usize::try_from(MAX_DAP_MESSAGE_SIZE + 1).unwrap());
        let mut launch_seq = None;
        while let Some(dap::Message::Request(req)) = channel.recv().await? {
            let replies: Vec<dap::Message> = match &req.command {
                RequestCommand::Initialize(_) => vec![
                    dap::Response {
                        seq: 1.into(),
                        request_seq: req.seq,
                        success: true,
                        message: None,
                        body: ResponseBody::Initialize(Some(Capabilities {
                            supports_configuration_done_request: Some(true),
                            ..Default::default()
                        })),
                    }
                    .into(),
                ],
                RequestCommand::Launch(_) => {
                    launch_seq = Some(req.seq);
                    let output = matches!(oversized, Oversized::Event).then(|| {
                        dap::Event::new(EventKind::Output(OutputEventBody {
                            output: huge.clone(),
                            ..Default::default()
                        }))
                        .into()
                    });
                    let initialized = dap::Event::new(EventKind::Initialized(Default::default()));
                    output.into_iter().chain([initialized.into()]).collect()
                }
                RequestCommand::ConfigurationDone(_) => {
                    let Some(launch_seq) = launch_seq.take() else {
                        anyhow::bail!("`configurationDone` came before `launch`");
                    };
                    vec![
                        dap::Response {
                            seq: 2.into(),
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::ConfigurationDone,
                        }
                        .into(),
                        dap::Response {
                            seq: 3.into(),
                            request_seq: launch_seq,
                            success: true,
                            message: matches!(oversized, Oversized::LaunchResponse)
                                .then(|| huge.clone()),
                            body: ResponseBody::Launch,
                        }
                        .into(),
                        dap::Event::new(EventKind::Terminated(None)).into(),
                    ]
                }
                _ => vec![],
            };
            for reply in replies {
                channel.send(reply).await?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_handshake_skips_a_message_too_large_to_parse() {
        let (server, client) = DuplexChannel::in_memory(64 * 1024);
        let backend_handle = tokio::spawn(mock_backend_sending_oversized(server, Oversized::Event));

        SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .with_timeout(Duration::from_secs(10))
            .with_event_writer(EventWriter::Writer(Box::new(SharedBuf::default())))
            .run(client)
            .await
            .expect("the handshake should read on past the oversized event");

        backend_handle.await.expect("backend panicked").unwrap();
    }

    #[tokio::test]
    async fn test_a_launch_response_too_large_to_parse_fails_the_handshake_at_once() {
        let (server, client) = DuplexChannel::in_memory(64 * 1024);
        let backend_handle = tokio::spawn(mock_backend_sending_oversized(
            server,
            Oversized::LaunchResponse,
        ));

        let error = SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .with_timeout(Duration::from_secs(10))
            .with_event_writer(EventWriter::Writer(Box::new(SharedBuf::default())))
            .run(client)
            .await
            .expect_err("a dropped launch response should fail the handshake");

        backend_handle.abort();
        assert!(
            format!("{error:#}").contains("so dapper dropped it"),
            "the handshake should fail on the stand-in response, not wait out its timeout: {error:#}"
        );
    }

    fn json_lines(events: &SharedBuf) -> Vec<serde_json::Value> {
        let output = String::from_utf8(events.0.lock().unwrap().clone()).unwrap();
        output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    async fn events_of_a_successful_handshake(
        initializer: SessionInitializer,
    ) -> Vec<serde_json::Value> {
        let events = SharedBuf::default();
        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend(server));

        initializer
            .with_timeout(Duration::from_secs(2))
            .with_event_writer(EventWriter::Writer(Box::new(events.clone())))
            .run(client)
            .await
            .expect("the handshake should succeed");

        backend_handle.await.expect("backend panicked").unwrap();
        json_lines(&events)
    }

    /// The `DAPPER_READY` `initializer` emits for `session_id`'s control plane.
    fn dapper_ready_of(initializer: SessionInitializer, session_id: &str) -> serde_json::Value {
        let events = SharedBuf::default();
        let mut initializer =
            initializer.with_event_writer(EventWriter::Writer(Box::new(events.clone())));
        initializer
            .handle_control_plane_status(ControlPlaneStatus::success(
                session_id.into(),
                Port::try_new(4711).expect("4711 is not zero"),
            ))
            .expect("a successful control plane status should be handled");
        let mut events = json_lines(&events);
        assert_eq!(events.len(), 1, "got {events:?}");
        events.remove(0)
    }

    #[test]
    fn test_dapper_ready_reports_the_access_policy() {
        let minimal = Policy::try_new(dapper_access::Preset::Minimal.operations())
            .expect("a preset is a whole policy");
        let ready = dapper_ready_of(
            SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
                .with_policy(SessionId::new("session-1"), minimal),
            "session-1",
        );

        assert_eq!(ready["stage"], "DAPPER_READY");
        assert_eq!(ready["control_port"], 4711);
        assert_eq!(
            ready["access"],
            serde_json::json!({ "allow": ["inspect", "read_values"] }),
            "a launcher reads the policy in force here"
        );
    }

    #[test]
    fn test_dapper_ready_without_a_policy_reports_none() {
        let ready = dapper_ready_of(
            SessionInitializer::new(launch_config(vec![], false), untracked_disconnect()),
            "session-1",
        );
        assert_eq!(ready.get("access"), None, "got {ready}");
        assert_eq!(ready.get("override_token"), None, "got {ready}");
    }

    #[test]
    fn test_dapper_ready_reports_no_policy_for_a_relayed_control_plane() {
        let minimal = Policy::try_new(dapper_access::Preset::Minimal.operations())
            .expect("a preset is a whole policy");
        let token: OverrideToken = "d34db33f".parse().expect("hex digits are a valid token");
        let ready = dapper_ready_of(
            SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
                .with_policy(SessionId::new("session-1"), minimal)
                .with_override_token(token),
            "backend-session",
        );

        assert_eq!(ready["session_id"], "backend-session");
        assert_eq!(
            ready.get("access"),
            None,
            "a backend that is itself a dapper proxy enforces its own policy, not this one; got {ready}"
        );
        assert_eq!(
            ready.get("override_token"),
            None,
            "the token lets calls past this proxy's policy, not the backend's; got {ready}"
        );
    }

    #[test]
    fn test_dapper_ready_reports_the_override_token() {
        let token: OverrideToken = "d34db33f".parse().expect("hex digits are a valid token");
        let minimal = Policy::try_new(dapper_access::Preset::Minimal.operations())
            .expect("a preset is a whole policy");
        let ready = dapper_ready_of(
            SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
                .with_policy(SessionId::new("session-1"), minimal)
                .with_override_token(token),
            "session-1",
        );
        assert_eq!(ready["override_token"], "d34db33f", "got {ready}");
    }

    #[tokio::test]
    async fn test_adapter_started_is_the_first_event() {
        let events = events_of_a_successful_handshake(
            SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
                .with_adapter_pid(4711),
        )
        .await;

        assert_eq!(
            events.first(),
            Some(&serde_json::json!({"stage": "ADAPTER_STARTED", "pid": 4711, "elapsed_ms": 0})),
            "got {events:?}"
        );
        assert_eq!(
            events.last().map(|event| &event["stage"]),
            Some(&serde_json::json!("SESSION_READY")),
            "got {events:?}"
        );
    }

    #[tokio::test]
    async fn test_no_adapter_started_without_an_adapter_pid() {
        let events = events_of_a_successful_handshake(SessionInitializer::new(
            launch_config(vec![], false),
            untracked_disconnect(),
        ))
        .await;

        assert!(
            events
                .iter()
                .all(|event| event["stage"] != "ADAPTER_STARTED"),
            "an adapter dapper did not spawn has no pid to report, got {events:?}"
        );
    }

    async fn events_when_the_adapter_closes_the_channel(
        adapter_exit: oneshot::Receiver<ExitStatus>,
    ) -> Vec<serde_json::Value> {
        let events = SharedBuf::default();
        let (mut server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(async move {
            let _ = server.recv().await;
        });

        let result = SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .with_event_writer(EventWriter::Writer(Box::new(events.clone())))
            .with_adapter_exit(adapter_exit)
            .run(client)
            .await;

        backend_handle.await.expect("backend panicked");
        result.expect_err("a closed channel must fail init");
        json_lines(&events)
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn test_adapter_exit_is_reported_after_the_failure() {
        let (exit_status_tx, adapter_exit) = oneshot::channel();
        // The exit status lands after the closed channel has failed the handshake.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = exit_status_tx.send(ExitStatus::from_raw(libc::SIGSEGV));
        });

        let events = events_when_the_adapter_closes_the_channel(adapter_exit).await;

        let [.., failed, exited] = events.as_slice() else {
            panic!("expected at least two events, got {events:?}");
        };
        assert_eq!(exited["stage"], "ADAPTER_EXITED", "got {events:?}");
        assert_eq!(exited["signal"], libc::SIGSEGV, "got {events:?}");
        assert_eq!(exited.get("exit_code"), None, "got {events:?}");
        assert_eq!(failed["stage"], "SESSION_INIT", "got {events:?}");
        assert_eq!(failed["status"], "failed", "got {events:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_adapter_exit_is_reported_when_a_send_finds_the_channel_closed() {
        let events = SharedBuf::default();
        let (server, client) = DuplexChannel::in_memory(1024);
        drop(server);
        let (exit_status_tx, adapter_exit) = oneshot::channel();
        let _ = exit_status_tx.send(ExitStatus::from_raw(3 << 8));

        SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .with_event_writer(EventWriter::Writer(Box::new(events.clone())))
            .with_adapter_exit(adapter_exit)
            .run(client)
            .await
            .expect_err("a closed channel must fail init");

        let events = json_lines(&events);
        assert!(
            events
                .iter()
                .any(|event| event["stage"] == "ADAPTER_EXITED" && event["exit_code"] == 3),
            "got {events:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_no_adapter_exited_while_the_adapter_is_alive() {
        let (_exit_status_tx, adapter_exit) = oneshot::channel();

        let events = events_when_the_adapter_closes_the_channel(adapter_exit).await;

        assert!(
            events
                .iter()
                .all(|event| event["stage"] != "ADAPTER_EXITED"),
            "got {events:?}"
        );
        assert_eq!(
            events.last().map(|event| &event["status"]),
            Some(&serde_json::json!("failed")),
            "got {events:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_a_rejected_request_is_reported_without_waiting_for_an_exit() {
        let (mut server, client) = DuplexChannel::in_memory(1024);
        let (_exit_status_tx, adapter_exit) = oneshot::channel();
        let backend_handle = tokio::spawn(async move {
            let Some(dap::Message::Request(req)) = server.recv().await? else {
                anyhow::bail!("expected the initialize request");
            };
            let response = dap::Response {
                seq: 1.into(),
                request_seq: req.seq,
                success: false,
                message: Some("adapter refused".to_owned()),
                body: ResponseBody::Initialize(None),
            };
            server.send(response.into()).await?;
            Ok(server)
        });
        let start = tokio::time::Instant::now();

        let result = SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .with_adapter_exit(adapter_exit)
            .run(client)
            .await;

        assert!(
            start.elapsed() < ADAPTER_EXIT_GRACE,
            "a live adapter's rejection must not wait for an exit status"
        );
        let _server = backend_handle.await.expect("backend panicked").unwrap();
        result.expect_err("a rejected initialize must fail init");
    }

    #[tokio::test(start_paused = true)]
    async fn test_handshake_timeout_names_the_request() {
        let (mut server, client) = DuplexChannel::in_memory(1024);
        let backend_handle =
            tokio::spawn(async move { while let Ok(Some(_)) = server.recv().await {} });

        let result = SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .run(client)
            .await;

        backend_handle.abort();
        let err = format!(
            "{:#}",
            result.expect_err("an unanswered initialize must time out")
        );
        assert!(
            err.starts_with("Timed out after 300s waiting for `initialize` response"),
            "the timeout should name the request, got: {err}"
        );
    }

    #[tokio::test]
    async fn test_closed_channel_error_names_the_request() {
        let (mut server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(async move {
            let _ = server.recv().await;
        });

        let result = SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .run(client)
            .await;

        backend_handle.await.expect("backend panicked");
        let err = result.expect_err("a closed channel must fail init");
        assert_eq!(
            format!("{err:#}"),
            "Channel closed while waiting for `initialize` response"
        );
    }

    async fn mock_backend_answers_launch_before_initialized(
        mut channel: DuplexChannel,
    ) -> anyhow::Result<()> {
        let mut seq: Seq = 1.into();
        while let Some(msg) = channel.recv().await? {
            let dap::Message::Request(req) = msg else {
                continue;
            };
            let body = match &req.command {
                RequestCommand::Initialize(_) => ResponseBody::Initialize(Some(Capabilities {
                    supports_configuration_done_request: Some(true),
                    ..Default::default()
                })),
                RequestCommand::Launch(_) => ResponseBody::Launch,
                RequestCommand::ConfigurationDone(_) => ResponseBody::ConfigurationDone,
                other => anyhow::bail!("Protocol violation: received '{}'", other.command_name()),
            };
            let response = dap::Response {
                seq,
                request_seq: req.seq,
                success: true,
                message: None,
                body,
            };
            seq = seq.next();
            channel.send(response.into()).await?;

            match req.command {
                RequestCommand::Launch(_) => {
                    let initialized_event = dap::Event {
                        seq,
                        event: EventKind::Initialized(Default::default()),
                    };
                    seq = seq.next();
                    channel.send(initialized_event.into()).await?;
                }
                RequestCommand::ConfigurationDone(_) => return Ok(()),
                _ => {}
            }
        }
        anyhow::bail!("Channel closed before configurationDone")
    }

    #[tokio::test]
    async fn test_launch_response_before_initialized_completes_handshake() {
        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_answers_launch_before_initialized(server));

        let result = SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .with_timeout(Duration::from_secs(2))
            .run(client)
            .await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(result.is_ok(), "SessionInitializer failed: {result:?}");
    }

    /// Mock backend that responds to initialize but never sends the initialized event.
    /// Used to test init timeout behavior.
    async fn mock_backend_hangs_after_initialize(mut channel: DuplexChannel) -> anyhow::Result<()> {
        let mut seq: Seq = 1.into();

        // Wait for initialize request
        loop {
            let Some(msg) = channel.recv().await? else {
                anyhow::bail!("Channel closed");
            };
            if let dap::Message::Request(req) = msg
                && matches!(req.command, RequestCommand::Initialize(_))
            {
                let response = dap::Response {
                    seq,
                    request_seq: req.seq,
                    success: true,
                    message: None,
                    body: ResponseBody::Initialize(Some(Capabilities::default())),
                };
                seq = Seq(seq.0 + 1);
                channel.send(response.into()).await?;
                break;
            }
        }

        // Read launch request but never send initialized event — just hang
        let _ = channel.recv().await;
        let _ = seq;
        std::future::pending::<()>().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_init_timeout_from_config() {
        // Verify that init_timeout_secs from config is applied correctly.
        // Use a very short timeout (1 second) with a backend that never sends
        // the initialized event, so the timeout triggers quickly.
        let config = DebugSessionConfig::builder()
            .spawn_config(SpawnConfig::Stdio(StdioSpawnConfig {
                cmd: "test".to_owned(),
                args: vec![],
                new_session: false,
            }))
            .debug_request(DebugRequest::Launch(
                serde_json::from_value(serde_json::json!({
                    "program": "/path/to/program"
                }))
                .unwrap(),
            ))
            .init_timeout_secs(1)
            .install_default_exception_breakpoints(false)
            .build();

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_hangs_after_initialize(server));

        let initializer = SessionInitializer::new(config, untracked_disconnect());
        let start = std::time::Instant::now();
        let result = initializer.run(client).await;
        let elapsed = start.elapsed();

        backend_handle.abort();
        assert!(result.is_err(), "Expected timeout error");
        assert!(
            format!("{:?}", result.unwrap_err()).contains("Timed out"),
            "Expected timeout error message"
        );
        // Should have timed out in ~1 second, not 5 minutes
        assert!(
            elapsed < Duration::from_secs(5),
            "Timeout took too long: {:?}",
            elapsed
        );
    }

    /// Mock backend that completes the full DAP handshake, then goes silent,
    /// keeping the channel open. It sends `terminated` right before the
    /// `configurationDone` response if `terminate_during_handshake`, and never
    /// sends `exited`/`terminated` otherwise.
    async fn mock_backend_hangs_after_ready(
        mut channel: DuplexChannel,
        terminate_during_handshake: bool,
    ) -> anyhow::Result<()> {
        let mut state = MockState::WaitingForInitialize;
        let mut pending_debug_request: Option<dap::Request> = None;
        let mut seq: Seq = 1.into();

        while let Ok(Some(msg)) = channel.recv().await {
            if let dap::Message::Request(req) = msg {
                match (&state, &req.command) {
                    (MockState::WaitingForInitialize, RequestCommand::Initialize(_)) => {
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::Initialize(Some(Capabilities {
                                supports_configuration_done_request: Some(true),
                                ..Default::default()
                            })),
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;
                        state = MockState::WaitingForDebugRequest;
                    }
                    (
                        MockState::WaitingForDebugRequest,
                        RequestCommand::Launch(_) | RequestCommand::Attach(_),
                    ) => {
                        pending_debug_request = Some(req);
                        let initialized_event = dap::Event {
                            seq,
                            event: EventKind::Initialized(Default::default()),
                        };
                        seq = seq.next();
                        channel.send(initialized_event.into()).await?;
                        state = MockState::WaitingForConfigurationDone;
                    }
                    (
                        MockState::WaitingForConfigurationDone,
                        RequestCommand::ConfigurationDone(_),
                    ) => {
                        if terminate_during_handshake {
                            let terminated = dap::Event {
                                seq,
                                event: EventKind::Terminated(None),
                            };
                            seq = seq.next();
                            channel.send(terminated.into()).await?;
                        }

                        let config_response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::ConfigurationDone,
                        };
                        seq = seq.next();
                        channel.send(config_response.into()).await?;

                        if let Some(debug_req) = pending_debug_request.take() {
                            let body = match &debug_req.command {
                                RequestCommand::Launch(_) => ResponseBody::Launch,
                                RequestCommand::Attach(_) => ResponseBody::Attach,
                                _ => unreachable!(),
                            };
                            let debug_response = dap::Response {
                                seq,
                                request_seq: debug_req.seq,
                                success: true,
                                message: None,
                                body,
                            };
                            channel.send(debug_response.into()).await?;
                        }

                        // Handshake done; hang forever with the channel open.
                        std::future::pending::<()>().await;
                    }
                    (current_state, cmd) => {
                        anyhow::bail!(
                            "Protocol violation: received '{}' in state {:?}",
                            cmd.command_name(),
                            current_state
                        );
                    }
                }
            }
        }
        anyhow::bail!("Channel closed before completion, state: {:?}", state)
    }

    #[tokio::test]
    async fn test_receive_loop_idle_timeout_fails_hung_session() {
        // After a successful handshake the backend goes silent and never sends
        // an `Exited`/`Terminated` event. With a short idle timeout the post-init
        // receive loop must fail with a real error instead of hanging forever.
        let config = launch_config(vec![], false);

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_hangs_after_ready(server, false));

        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2))
            .with_receive_idle_timeout(Duration::from_millis(200));
        let start = std::time::Instant::now();
        let result = initializer.run(client).await;
        let elapsed = start.elapsed();

        backend_handle.abort();
        let err = result.expect_err("expected the hung receive loop to fail with an error");
        assert!(
            err.is::<SessionHungError>(),
            "a hung session must fail with SessionHungError so callers can classify it; got: {err:#}"
        );
        let msg = format!("{err:#}");
        assert!(
            msg.contains("hung") || msg.contains("Timed out"),
            "expected a hang/timeout error, got: {msg}"
        );
        // Should have tripped on the 200ms idle timeout, not the 1h default.
        assert!(
            elapsed < Duration::from_secs(5),
            "idle timeout took too long: {elapsed:?}"
        );
    }

    /// A `session_disconnect` with no proxy behind it. Its watch is closed, so
    /// a session that ends waits only `ADAPTER_EXIT_GRACE`.
    fn untracked_disconnect() -> watch::Receiver<SessionDisconnect> {
        watch::channel(SessionDisconnect::NotSent).1
    }

    #[tokio::test(start_paused = true)]
    async fn test_terminated_during_handshake_ends_receive_loop() {
        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_hangs_after_ready(server, true));
        let (_proxy, session_disconnect) = watch::channel(SessionDisconnect::NotSent);

        let initializer = SessionInitializer::new(launch_config(vec![], false), session_disconnect)
            .with_receive_idle_timeout(Duration::from_secs(3600))
            .with_session_end_timeout(Duration::from_secs(1));
        let start = tokio::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(5), initializer.run(client)).await;

        backend_handle.abort();
        assert!(
            matches!(result, Ok(Ok(()))),
            "a debuggee that ended during the handshake must end the receive loop, got: {result:?}"
        );
        assert!(
            start.elapsed() >= Duration::from_secs(1),
            "the session should wait for an adapter that stays connected before ending"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_ending_session_bounds_sending_disconnect() {
        // Too small for `disconnect` once the adapter stops reading.
        let (server, client) = DuplexChannel::in_memory(64);
        let backend_handle = tokio::spawn(mock_backend_hangs_after_ready(server, true));
        let (_proxy, session_disconnect) = watch::channel(SessionDisconnect::NotSent);

        let initializer = SessionInitializer::new(launch_config(vec![], false), session_disconnect)
            .with_session_end_timeout(Duration::from_secs(1));
        let result = tokio::time::timeout(Duration::from_secs(5), initializer.run(client)).await;

        backend_handle.abort();
        assert!(
            matches!(result, Ok(Ok(()))),
            "sending `disconnect` to a proxy that stopped reading should not outlast the session end timeout, got: {result:?}"
        );
    }

    /// How `mock_adapter_ending_its_debuggee` ends the debuggee.
    enum Ending {
        /// Right after the handshake. Answer the `disconnect` that follows
        /// 100 ms later, last, as lldb-dap does, then send one more event
        /// 100 ms after that.
        AnswerThenSendMore,
        /// On a client's `disconnect`, once the handshake is done and the
        /// test is told. Answer it 100 ms later, then fail on any other
        /// `disconnect` until the channel closes.
        OnAClientsDisconnect(oneshot::Sender<()>),
        /// Right after the handshake. Report exiting on the `disconnect` that
        /// follows, without answering it.
        ExitUnanswered(oneshot::Sender<ExitStatus>),
    }

    /// Mock adapter that runs the launch handshake, then ends the debuggee as
    /// `ending` says. Returns its channel, which stays open while the test
    /// holds it, as fblldb's uploader holds lldb-dap's stdout open.
    async fn mock_adapter_ending_its_debuggee(
        mut channel: DuplexChannel,
        ending: Ending,
    ) -> anyhow::Result<DuplexChannel> {
        let mut seq: Seq = 1.into();
        let mut launch_seq = None;
        loop {
            let Some(dap::Message::Request(req)) = channel.recv().await? else {
                anyhow::bail!("the channel closed during the handshake");
            };
            match &req.command {
                RequestCommand::Initialize(_) => {
                    let capabilities = Capabilities {
                        supports_configuration_done_request: Some(true),
                        ..Default::default()
                    };
                    let body = ResponseBody::Initialize(Some(capabilities));
                    channel
                        .send(response(&mut seq, req.seq, body).into())
                        .await?;
                }
                RequestCommand::Launch(_) => {
                    launch_seq = Some(req.seq);
                    let initialized = EventKind::Initialized(Default::default());
                    send_event(&mut channel, &mut seq, initialized).await?;
                }
                RequestCommand::ConfigurationDone(_) => {
                    let Some(launch_seq) = launch_seq.take() else {
                        anyhow::bail!("`configurationDone` came before `launch`");
                    };
                    for (request_seq, body) in [
                        (req.seq, ResponseBody::ConfigurationDone),
                        (launch_seq, ResponseBody::Launch),
                    ] {
                        channel
                            .send(response(&mut seq, request_seq, body).into())
                            .await?;
                    }
                    break;
                }
                other => anyhow::bail!("unexpected `{}` request", other.command_name()),
            }
        }

        match ending {
            Ending::AnswerThenSendMore => {
                end_debuggee(&mut channel, &mut seq).await?;
                let disconnect = next_disconnect(&mut channel).await?;
                tokio::time::sleep(Duration::from_millis(100)).await;
                let answer = response(&mut seq, disconnect, ResponseBody::Disconnect);
                channel.send(answer.into()).await?;
                tokio::time::sleep(Duration::from_millis(100)).await;
                let output = OutputEventBody {
                    output: "after the answer\n".to_owned(),
                    ..Default::default()
                };
                send_event(&mut channel, &mut seq, EventKind::Output(output)).await?;
            }
            Ending::OnAClientsDisconnect(handshake_done) => {
                let _ = handshake_done.send(());
                let disconnect = next_disconnect(&mut channel).await?;
                end_debuggee(&mut channel, &mut seq).await?;
                tokio::time::sleep(Duration::from_millis(100)).await;
                let answer = response(&mut seq, disconnect, ResponseBody::Disconnect);
                channel.send(answer.into()).await?;
                while let Some(message) = channel.recv().await? {
                    if let dap::Message::Request(req) = message
                        && matches!(req.command, RequestCommand::Disconnect(_))
                    {
                        anyhow::bail!("got a second `disconnect`");
                    }
                }
            }
            Ending::ExitUnanswered(exit) => {
                end_debuggee(&mut channel, &mut seq).await?;
                next_disconnect(&mut channel).await?;
                let _ = exit.send(ExitStatus::default());
            }
        }
        Ok(channel)
    }

    fn response(seq: &mut Seq, request_seq: Seq, body: ResponseBody) -> dap::Response {
        let response = dap::Response {
            seq: *seq,
            request_seq,
            success: true,
            message: None,
            body,
        };
        *seq = seq.next();
        response
    }

    async fn send_event(
        channel: &mut DuplexChannel,
        seq: &mut Seq,
        event: EventKind,
    ) -> anyhow::Result<()> {
        channel.send(dap::Event { seq: *seq, event }.into()).await?;
        *seq = seq.next();
        Ok(())
    }

    /// Send `exited`, then `terminated`, as lldb-dap does when the debuggee ends.
    async fn end_debuggee(channel: &mut DuplexChannel, seq: &mut Seq) -> anyhow::Result<()> {
        let exited = EventKind::Exited(ExitedEventBody::default());
        send_event(channel, seq, exited).await?;
        send_event(channel, seq, EventKind::Terminated(None)).await
    }

    async fn next_disconnect(channel: &mut DuplexChannel) -> anyhow::Result<Seq> {
        match channel.recv().await? {
            Some(dap::Message::Request(req))
                if matches!(req.command, RequestCommand::Disconnect(_)) =>
            {
                Ok(req.seq)
            }
            other => anyhow::bail!("expected `disconnect`, got {other:?}"),
        }
    }

    /// Run a session against `adapter` through a proxy, as `dapper proxy`
    /// does, so the proxy's tracker follows the session's `disconnect`.
    /// Returns the proxy's control-plane client and the running session.
    fn spawn_proxied_session(
        adapter: DuplexChannel,
        adapter_exit: Option<oneshot::Receiver<ExitStatus>>,
    ) -> (ProxyClient, JoinHandle<anyhow::Result<()>>) {
        let backend = Backend {
            duplex: adapter,
            handle: None,
            process_id: None,
            exit_status: None,
            adapter: None,
        };
        let session_id = SessionId::from("test-session");
        let proxy = ProxyServer::new(backend, DapperConfig::default(), None, session_id, None);
        let control_plane = proxy.create_client(ClientId::new("control-plane"));
        let session_disconnect = control_plane.debug_session_tracker().session_disconnect();
        let (proxy_side, session_side) = DuplexChannel::in_memory(64 * 1024);
        tokio::spawn(proxy.run_headless(proxy_side));

        let mut session = SessionInitializer::new(launch_config(vec![], false), session_disconnect);
        if let Some(adapter_exit) = adapter_exit {
            session = session.with_adapter_exit(adapter_exit);
        }
        (control_plane, tokio::spawn(session.run(session_side)))
    }

    #[tokio::test(start_paused = true)]
    async fn test_secondary_client_traffic_resets_idle_timeout_while_silence_still_hangs() {
        let (mut adapter, proxy_backend) = DuplexChannel::in_memory(64 * 1024);
        let (handshake_done_tx, handshake_done) = oneshot::channel();
        let adapter_handle = tokio::spawn(async move {
            let mut handshake_done_tx = Some(handshake_done_tx);
            let mut seq = Seq(1);
            let mut launch_seq = None;
            while let Some(dap::Message::Request(req)) = adapter.recv().await? {
                match &req.command {
                    RequestCommand::Initialize(_) => {
                        let body = ResponseBody::Initialize(Some(Capabilities {
                            supports_configuration_done_request: Some(true),
                            ..Default::default()
                        }));
                        adapter
                            .send(response(&mut seq, req.seq, body).into())
                            .await?;
                    }
                    RequestCommand::Launch(_) => {
                        launch_seq = Some(req.seq);
                        send_event(&mut adapter, &mut seq, EventKind::Initialized(None)).await?;
                    }
                    RequestCommand::ConfigurationDone(_) => {
                        let Some(launch_seq) = launch_seq.take() else {
                            anyhow::bail!("configurationDone before launch");
                        };
                        for (request_seq, body) in [
                            (req.seq, ResponseBody::ConfigurationDone),
                            (launch_seq, ResponseBody::Launch),
                        ] {
                            adapter
                                .send(response(&mut seq, request_seq, body).into())
                                .await?;
                        }
                        if let Some(tx) = handshake_done_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                    RequestCommand::Threads => {
                        let body = ResponseBody::Threads(ThreadsResponseBody {
                            threads: vec![Thread {
                                id: ThreadId(1),
                                name: "main".to_owned(),
                            }],
                            ..Default::default()
                        });
                        adapter
                            .send(response(&mut seq, req.seq, body).into())
                            .await?;
                    }
                    other => anyhow::bail!("unexpected `{}` request", other.command_name()),
                }
            }
            anyhow::Ok(())
        });

        let backend = Backend {
            duplex: proxy_backend,
            handle: None,
            process_id: None,
            exit_status: None,
            adapter: None,
        };
        let proxy = ProxyServer::new(
            backend,
            DapperConfig::default(),
            None,
            SessionId::from("idle-activity-test"),
            None,
        );
        let control_plane = proxy.create_client(ClientId::new("control-plane"));
        let backend_activity = proxy.backend_activity();
        let session_disconnect = control_plane.debug_session_tracker().session_disconnect();
        let (proxy_side, session_side) = DuplexChannel::in_memory(64 * 1024);
        let proxy_handle = tokio::spawn(proxy.run_headless(proxy_side));

        let idle_timeout = Duration::from_secs(10);
        let session = SessionInitializer::new(launch_config(vec![], false), session_disconnect)
            .with_receive_idle_timeout(idle_timeout)
            .with_backend_activity(backend_activity);
        let session_handle = tokio::spawn(session.run(session_side));

        handshake_done.await.expect("handshake should finish");
        let after_handshake = tokio::time::Instant::now();

        // Secondary-client responses are filtered out of `main_client`, yet they
        // must keep the session alive well past `idle_timeout`.
        tokio::time::sleep(Duration::from_secs(6)).await;
        control_plane
            .threads(Expansion::NONE)
            .await
            .expect("first secondary threads request should succeed");

        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(
            !session_handle.is_finished(),
            "active secondary traffic past idle_timeout must keep the session alive"
        );
        control_plane
            .threads(Expansion::NONE)
            .await
            .expect("second secondary threads request past idle_timeout should succeed");

        // Now go truly silent: the session must fail with SessionHungError after
        // `idle_timeout` from the last adapter response (at ~22s since handshake).
        let err = session_handle
            .await
            .expect("session task panicked")
            .expect_err("true adapter silence must still trigger SessionHungError");
        assert!(
            err.is::<SessionHungError>(),
            "expected SessionHungError, got: {err:#}"
        );
        assert!(
            after_handshake.elapsed() >= Duration::from_secs(22),
            "idle timeout should fire 10s after the 12s response, elapsed: {:?}",
            after_handshake.elapsed()
        );

        proxy_handle.abort();
        adapter_handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn test_ending_session_reads_until_after_the_disconnect_answer() {
        let (adapter, proxy_backend) = DuplexChannel::in_memory(64 * 1024);
        let adapter = tokio::spawn(mock_adapter_ending_its_debuggee(
            adapter,
            Ending::AnswerThenSendMore,
        ));
        let start = tokio::time::Instant::now();
        let (_control_plane, session) = spawn_proxied_session(proxy_backend, None);

        session
            .await
            .expect("session panicked")
            .expect("the session should end once the adapter answers its `disconnect`");
        adapter
            .await
            .expect("adapter panicked")
            .expect("what the adapter sends after its answer should still be read");
        assert!(
            start.elapsed() < DEFAULT_SESSION_END_TIMEOUT,
            "the proxy tracks the session's own `disconnect`, so its answer ends the wait"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_ending_session_waits_for_a_clients_disconnect_instead_of_sending_one() {
        let (adapter, proxy_backend) = DuplexChannel::in_memory(64 * 1024);
        let (handshake_done, handshake) = oneshot::channel();
        let adapter = tokio::spawn(mock_adapter_ending_its_debuggee(
            adapter,
            Ending::OnAClientsDisconnect(handshake_done),
        ));
        let (control_plane, session) = spawn_proxied_session(proxy_backend, None);

        handshake.await.expect("the handshake should finish");
        let disconnect = dap::Request::new(RequestCommand::Disconnect(None));
        let reply = control_plane
            .send_message(disconnect)
            .await
            .expect("the client's `disconnect` should reach the proxy");
        reply
            .response
            .await
            .expect("the client should get the adapter's answer");

        session
            .await
            .expect("session panicked")
            .expect("the session should end once the client's `disconnect` is answered");
        adapter
            .await
            .expect("adapter panicked")
            .expect("the session should not send a `disconnect` of its own");
    }

    #[tokio::test(start_paused = true)]
    async fn test_ending_session_stops_when_the_adapter_exits() {
        let (adapter, proxy_backend) = DuplexChannel::in_memory(64 * 1024);
        let (exit_status, adapter_exit) = oneshot::channel();
        let adapter = tokio::spawn(mock_adapter_ending_its_debuggee(
            adapter,
            Ending::ExitUnanswered(exit_status),
        ));
        let start = tokio::time::Instant::now();
        let (_control_plane, session) = spawn_proxied_session(proxy_backend, Some(adapter_exit));

        session
            .await
            .expect("session panicked")
            .expect("the session should end once the adapter exits");
        adapter
            .await
            .expect("adapter panicked")
            .expect("the session should send `disconnect`");
        assert!(
            start.elapsed() < DEFAULT_SESSION_END_TIMEOUT,
            "an adapter that exited should not be waited on until the timeout"
        );
    }

    /// Mock backend variant that captures any setExceptionBreakpoints
    /// requests received between `initialized` and `configurationDone`.
    /// `caps` is returned in the initialize response.
    async fn mock_backend_with_caps(
        mut channel: DuplexChannel,
        caps: Capabilities,
        captured: Arc<Mutex<Vec<SetExceptionBreakpointsArguments>>>,
    ) -> anyhow::Result<()> {
        let mut state = MockState::WaitingForInitialize;
        let mut pending_debug_request: Option<dap::Request> = None;
        let mut seq: Seq = 1.into();

        while let Ok(Some(msg)) = channel.recv().await {
            if let dap::Message::Request(req) = msg {
                match (&state, &req.command) {
                    (MockState::WaitingForInitialize, RequestCommand::Initialize(_)) => {
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::Initialize(Some(caps.clone())),
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;
                        state = MockState::WaitingForDebugRequest;
                    }
                    (
                        MockState::WaitingForDebugRequest,
                        RequestCommand::Launch(_) | RequestCommand::Attach(_),
                    ) => {
                        pending_debug_request = Some(req);
                        let initialized_event = dap::Event {
                            seq,
                            event: EventKind::Initialized(Default::default()),
                        };
                        seq = seq.next();
                        channel.send(initialized_event.into()).await?;
                        state = MockState::WaitingForConfigurationDone;
                    }
                    // Allow setExceptionBreakpoints between initialized and
                    // configurationDone; capture for assertions.
                    (
                        MockState::WaitingForConfigurationDone,
                        RequestCommand::SetExceptionBreakpoints(args),
                    ) => {
                        captured.lock().unwrap().push(args.clone());
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::SetExceptionBreakpoints(None),
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;
                    }
                    (
                        MockState::WaitingForConfigurationDone,
                        RequestCommand::ConfigurationDone(_),
                    ) => {
                        let config_response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::ConfigurationDone,
                        };
                        seq = seq.next();
                        channel.send(config_response.into()).await?;

                        if let Some(debug_req) = pending_debug_request.take() {
                            let body = match &debug_req.command {
                                RequestCommand::Launch(_) => ResponseBody::Launch,
                                RequestCommand::Attach(_) => ResponseBody::Attach,
                                _ => unreachable!(),
                            };
                            let debug_response = dap::Response {
                                seq,
                                request_seq: debug_req.seq,
                                success: true,
                                message: None,
                                body,
                            };
                            channel.send(debug_response.into()).await?;
                        }
                        return Ok(());
                    }
                    (current_state, cmd) => {
                        anyhow::bail!(
                            "Protocol violation: received '{}' in state {:?}",
                            cmd.command_name(),
                            current_state
                        );
                    }
                }
            }
        }
        anyhow::bail!("Channel closed before completion, state: {:?}", state)
    }

    /// Mock backend that advertises `caps_event_filters` via a post-initialize
    /// `capabilities` event and captures any setExceptionBreakpoints requests.
    async fn mock_backend_with_late_filters(
        mut channel: DuplexChannel,
        caps_event_filters: Vec<ExceptionBreakpointsFilter>,
        captured: Arc<Mutex<Vec<SetExceptionBreakpointsArguments>>>,
    ) -> anyhow::Result<()> {
        let mut state = MockState::WaitingForInitialize;
        let mut pending_debug_request: Option<dap::Request> = None;
        let mut seq: Seq = 1.into();

        while let Ok(Some(msg)) = channel.recv().await {
            if let dap::Message::Request(req) = msg {
                match (&state, &req.command) {
                    (MockState::WaitingForInitialize, RequestCommand::Initialize(_)) => {
                        // Baseline caps: configurationDone yes, no exception filters yet.
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::Initialize(Some(Capabilities {
                                supports_configuration_done_request: Some(true),
                                ..Default::default()
                            })),
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;
                        state = MockState::WaitingForDebugRequest;
                    }
                    (
                        MockState::WaitingForDebugRequest,
                        RequestCommand::Launch(_) | RequestCommand::Attach(_),
                    ) => {
                        pending_debug_request = Some(req);

                        // Advertise the exception filters late (before `initialized`).
                        let caps_event = dap::Event {
                            seq,
                            event: EventKind::Capabilities(CapabilitiesEventBody {
                                capabilities: Capabilities {
                                    exception_breakpoint_filters: Some(caps_event_filters.clone()),
                                    ..Default::default()
                                },
                                ..Default::default()
                            }),
                        };
                        seq = seq.next();
                        channel.send(caps_event.into()).await?;

                        let initialized_event = dap::Event {
                            seq,
                            event: EventKind::Initialized(Default::default()),
                        };
                        seq = seq.next();
                        channel.send(initialized_event.into()).await?;
                        state = MockState::WaitingForConfigurationDone;
                    }
                    (
                        MockState::WaitingForConfigurationDone,
                        RequestCommand::SetExceptionBreakpoints(args),
                    ) => {
                        captured.lock().unwrap().push(args.clone());
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::SetExceptionBreakpoints(None),
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;
                    }
                    (
                        MockState::WaitingForConfigurationDone,
                        RequestCommand::ConfigurationDone(_),
                    ) => {
                        let config_response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::ConfigurationDone,
                        };
                        seq = seq.next();
                        channel.send(config_response.into()).await?;

                        if let Some(debug_req) = pending_debug_request.take() {
                            let body = match &debug_req.command {
                                RequestCommand::Launch(_) => ResponseBody::Launch,
                                RequestCommand::Attach(_) => ResponseBody::Attach,
                                _ => unreachable!(),
                            };
                            let debug_response = dap::Response {
                                seq,
                                request_seq: debug_req.seq,
                                success: true,
                                message: None,
                                body,
                            };
                            channel.send(debug_response.into()).await?;
                        }
                        return Ok(());
                    }
                    (current_state, cmd) => {
                        anyhow::bail!(
                            "Protocol violation: received '{}' in state {:?}",
                            cmd.command_name(),
                            current_state
                        );
                    }
                }
            }
        }
        anyhow::bail!("Channel closed before completion, state: {:?}", state)
    }

    fn launch_config(
        breakpoints: Vec<BreakpointSpec>,
        install_defaults: bool,
    ) -> DebugSessionConfig {
        DebugSessionConfig::builder()
            .spawn_config(SpawnConfig::Stdio(StdioSpawnConfig {
                cmd: "test".to_owned(),
                args: vec![],
                new_session: false,
            }))
            .debug_request(DebugRequest::Launch(
                serde_json::from_value(serde_json::json!({
                    "program": "/path/to/program"
                }))
                .unwrap(),
            ))
            .breakpoints(breakpoints)
            .install_default_exception_breakpoints(install_defaults)
            .build()
    }

    #[tokio::test]
    async fn test_no_filters_advertised_no_explicit_no_request_sent() {
        // Adapter advertises nothing; config has no Exception entries; even
        // with install_defaults=true the path should no-op silently
        // (debug-level log only).
        let config = launch_config(vec![], true);
        let captured = Arc::new(Mutex::new(Vec::new()));

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_with_caps(
            server,
            Capabilities {
                supports_configuration_done_request: Some(true),
                ..Default::default()
            },
            Arc::clone(&captured),
        ));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(result.is_ok(), "init failed: {:?}", result);
        assert!(
            captured.lock().unwrap().is_empty(),
            "expected no setExceptionBreakpoints request",
        );
    }

    #[tokio::test]
    async fn test_no_filters_advertised_with_explicit_warns_no_request() {
        // Adapter advertises nothing but config has an explicit Exception
        // entry. Init succeeds (warn-only); no DAP request is sent.
        let config = launch_config(vec![BreakpointSpec::exception("uncaught", None)], false);
        let captured = Arc::new(Mutex::new(Vec::new()));

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_with_caps(
            server,
            Capabilities {
                supports_configuration_done_request: Some(true),
                ..Default::default()
            },
            Arc::clone(&captured),
        ));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(result.is_ok(), "init failed: {:?}", result);
        assert!(captured.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_default_filters_expanded_from_capabilities() {
        // Adapter advertises a default-true filter; config opts in to defaults;
        // request should include that filter.
        let caps = Capabilities {
            supports_configuration_done_request: Some(true),
            exception_breakpoint_filters: Some(vec![ExceptionBreakpointsFilter {
                filter: "uncaught".to_string(),
                label: "Uncaught Exceptions".to_string(),
                default: Some(true),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let config = launch_config(vec![], true);
        let captured = Arc::new(Mutex::new(Vec::new()));

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle =
            tokio::spawn(mock_backend_with_caps(server, caps, Arc::clone(&captured)));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(result.is_ok(), "init failed: {:?}", result);
        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].filters, vec!["uncaught"]);
    }

    #[tokio::test]
    async fn test_dynamic_capabilities_event_enables_exception_filters() {
        // Filters are advertised via a post-initialize `capabilities` event; if it
        // were dropped, no setExceptionBreakpoints request would be sent.
        let config = launch_config(vec![], true);
        let captured = Arc::new(Mutex::new(Vec::new()));

        let late_filters = vec![ExceptionBreakpointsFilter {
            filter: "raised".to_string(),
            label: "Raised".to_string(),
            default: Some(true),
            ..Default::default()
        }];

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_with_late_filters(
            server,
            late_filters,
            Arc::clone(&captured),
        ));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(result.is_ok(), "init failed: {:?}", result);
        let captured = captured.lock().unwrap();
        assert_eq!(
            captured.len(),
            1,
            "expected a setExceptionBreakpoints request built from the dynamically-advertised filter",
        );
        assert_eq!(
            captured[0].filters,
            vec!["raised"],
            "the filter advertised via the capabilities event must be installed",
        );
    }

    #[tokio::test]
    async fn test_unknown_filter_id_with_advertised_filters_fails_init() {
        // Adapter advertises only "raised"; config asks for "bogus" → init
        // should bail with an error listing the valid ids.
        let caps = Capabilities {
            supports_configuration_done_request: Some(true),
            exception_breakpoint_filters: Some(vec![ExceptionBreakpointsFilter {
                filter: "raised".to_string(),
                label: "Raised".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let config = launch_config(vec![BreakpointSpec::exception("bogus", None)], false);
        let captured = Arc::new(Mutex::new(Vec::new()));

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle =
            tokio::spawn(mock_backend_with_caps(server, caps, Arc::clone(&captured)));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.abort();
        let err = result.expect_err("expected init to fail on unknown filter id");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("bogus"),
            "expected error to mention the bad id; got: {msg}"
        );
        assert!(
            msg.contains("raised"),
            "expected error to list valid ids; got: {msg}"
        );
        assert!(captured.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_explicit_overrides_default_filter() {
        // Adapter advertises both `uncaught` (default=true) and `raised`
        // (default=false). Config opts in to defaults AND lists an explicit
        // `uncaught` with a condition. The explicit entry must win — the
        // request should carry the explicit condition, not just the bare
        // default-expansion entry.
        let caps = Capabilities {
            supports_configuration_done_request: Some(true),
            supports_exception_filter_options: Some(true),
            exception_breakpoint_filters: Some(vec![
                ExceptionBreakpointsFilter {
                    filter: "uncaught".to_string(),
                    label: "Uncaught".to_string(),
                    default: Some(true),
                    supports_condition: Some(true),
                    ..Default::default()
                },
                ExceptionBreakpointsFilter {
                    filter: "raised".to_string(),
                    label: "Raised".to_string(),
                    default: Some(false),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let config = launch_config(
            vec![BreakpointSpec::exception(
                "uncaught",
                Some("err.code == 42".to_string()),
            )],
            true,
        );
        let captured = Arc::new(Mutex::new(Vec::new()));

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle =
            tokio::spawn(mock_backend_with_caps(server, caps, Arc::clone(&captured)));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(result.is_ok(), "init failed: {:?}", result);
        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        // Explicit entry wins: uncaught carries the condition via filter_options;
        // no plain `filters` entry.
        assert!(
            captured[0].filters.is_empty(),
            "expected explicit entry to take filterOptions slot; got filters={:?}",
            captured[0].filters
        );
        let opts = captured[0]
            .filter_options
            .as_ref()
            .expect("expected filter_options to be populated");
        assert_eq!(opts.len(), 1);
        assert_eq!(opts[0].filter_id, "uncaught");
        assert_eq!(opts[0].condition.as_deref(), Some("err.code == 42"));
    }

    #[tokio::test]
    async fn test_no_request_when_neither_defaults_nor_explicit_contribute() {
        // Adapter advertises filters but none are default-true; config has
        // no explicit entries and `install_defaults=false`. The merge step
        // produces an empty set and no setExceptionBreakpoints request
        // should be sent.
        let caps = Capabilities {
            supports_configuration_done_request: Some(true),
            exception_breakpoint_filters: Some(vec![ExceptionBreakpointsFilter {
                filter: "raised".to_string(),
                label: "Raised".to_string(),
                default: Some(false),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let config = launch_config(vec![], false);
        let captured = Arc::new(Mutex::new(Vec::new()));

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle =
            tokio::spawn(mock_backend_with_caps(server, caps, Arc::clone(&captured)));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(result.is_ok(), "init failed: {:?}", result);
        assert!(
            captured.lock().unwrap().is_empty(),
            "expected no setExceptionBreakpoints request when merged set is empty"
        );
    }

    #[tokio::test]
    async fn test_explicit_condition_dropped_when_caps_lack_support() {
        // Adapter advertises "raised" but has neither
        // `supports_exception_filter_options` nor per-filter
        // `supports_condition`. The condition on the explicit Exception
        // entry must be dropped silently in `filter_options` and the
        // request must carry the bare filter id.
        let caps = Capabilities {
            supports_configuration_done_request: Some(true),
            exception_breakpoint_filters: Some(vec![ExceptionBreakpointsFilter {
                filter: "raised".to_string(),
                label: "Raised".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let config = launch_config(
            vec![BreakpointSpec::exception("raised", Some("x>5".to_string()))],
            false,
        );
        let captured = Arc::new(Mutex::new(Vec::new()));

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle =
            tokio::spawn(mock_backend_with_caps(server, caps, Arc::clone(&captured)));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(result.is_ok(), "init failed: {:?}", result);
        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].filters, vec!["raised"]);
        assert!(
            captured[0].filter_options.is_none(),
            "expected no filterOptions because caps don't support conditions; got {:?}",
            captured[0].filter_options
        );
    }

    /// Variant of `mock_backend_with_caps` that responds to
    /// `setExceptionBreakpoints` with `success: false` so we can verify
    /// the warn-on-failure path doesn't bail init.
    async fn mock_backend_rejecting_set_exception_breakpoints(
        mut channel: DuplexChannel,
        caps: Capabilities,
    ) -> anyhow::Result<()> {
        let mut state = MockState::WaitingForInitialize;
        let mut pending_debug_request: Option<dap::Request> = None;
        let mut seq: Seq = 1.into();

        while let Ok(Some(msg)) = channel.recv().await {
            if let dap::Message::Request(req) = msg {
                match (&state, &req.command) {
                    (MockState::WaitingForInitialize, RequestCommand::Initialize(_)) => {
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::Initialize(Some(caps.clone())),
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;
                        state = MockState::WaitingForDebugRequest;
                    }
                    (
                        MockState::WaitingForDebugRequest,
                        RequestCommand::Launch(_) | RequestCommand::Attach(_),
                    ) => {
                        pending_debug_request = Some(req);
                        let initialized_event = dap::Event {
                            seq,
                            event: EventKind::Initialized(Default::default()),
                        };
                        seq = seq.next();
                        channel.send(initialized_event.into()).await?;
                        state = MockState::WaitingForConfigurationDone;
                    }
                    (
                        MockState::WaitingForConfigurationDone,
                        RequestCommand::SetExceptionBreakpoints(_),
                    ) => {
                        // Respond with success=false to exercise the warn path.
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: false,
                            message: Some("simulated adapter rejection".to_string()),
                            body: ResponseBody::SetExceptionBreakpoints(None),
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;
                    }
                    (
                        MockState::WaitingForConfigurationDone,
                        RequestCommand::ConfigurationDone(_),
                    ) => {
                        let config_response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::ConfigurationDone,
                        };
                        seq = seq.next();
                        channel.send(config_response.into()).await?;
                        if let Some(debug_req) = pending_debug_request.take() {
                            let body = match &debug_req.command {
                                RequestCommand::Launch(_) => ResponseBody::Launch,
                                RequestCommand::Attach(_) => ResponseBody::Attach,
                                _ => unreachable!(),
                            };
                            let debug_response = dap::Response {
                                seq,
                                request_seq: debug_req.seq,
                                success: true,
                                message: None,
                                body,
                            };
                            channel.send(debug_response.into()).await?;
                        }
                        return Ok(());
                    }
                    (current_state, cmd) => {
                        anyhow::bail!(
                            "Protocol violation: received '{}' in state {:?}",
                            cmd.command_name(),
                            current_state
                        );
                    }
                }
            }
        }
        anyhow::bail!("Channel closed before completion, state: {:?}", state)
    }

    #[tokio::test]
    async fn test_set_exception_breakpoints_rejection_does_not_bail_init() {
        // Adapter advertises a default-true filter so the install path
        // sends a request, but rejects it. Init should still complete
        // (warn-only, matching the function-bp pattern).
        let caps = Capabilities {
            supports_configuration_done_request: Some(true),
            exception_breakpoint_filters: Some(vec![ExceptionBreakpointsFilter {
                filter: "uncaught".to_string(),
                label: "Uncaught".to_string(),
                default: Some(true),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let config = launch_config(vec![], true);

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_rejecting_set_exception_breakpoints(
            server, caps,
        ));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(
            result.is_ok(),
            "init should succeed despite adapter rejection; got: {:?}",
            result
        );
    }

    async fn mock_backend_recording_config_requests(
        mut channel: DuplexChannel,
        caps: Capabilities,
        recorded: Arc<Mutex<Vec<RequestCommand>>>,
    ) -> anyhow::Result<()> {
        let mut state = MockState::WaitingForInitialize;
        let mut pending_debug_request: Option<dap::Request> = None;
        let mut seq: Seq = 1.into();

        while let Ok(Some(msg)) = channel.recv().await {
            if let dap::Message::Request(req) = msg {
                match (&state, &req.command) {
                    (MockState::WaitingForInitialize, RequestCommand::Initialize(_)) => {
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::Initialize(Some(caps.clone())),
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;
                        state = MockState::WaitingForDebugRequest;
                    }
                    (
                        MockState::WaitingForDebugRequest,
                        RequestCommand::Launch(_) | RequestCommand::Attach(_),
                    ) => {
                        pending_debug_request = Some(req);
                        let initialized_event = dap::Event {
                            seq,
                            event: EventKind::Initialized(Default::default()),
                        };
                        seq = seq.next();
                        channel.send(initialized_event.into()).await?;
                        state = MockState::WaitingForConfigurationDone;
                    }
                    (
                        MockState::WaitingForConfigurationDone,
                        RequestCommand::ConfigurationDone(_),
                    ) => {
                        let config_response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::ConfigurationDone,
                        };
                        seq = seq.next();
                        channel.send(config_response.into()).await?;

                        if let Some(debug_req) = pending_debug_request.take() {
                            let body = match &debug_req.command {
                                RequestCommand::Launch(_) => ResponseBody::Launch,
                                RequestCommand::Attach(_) => ResponseBody::Attach,
                                _ => unreachable!(),
                            };
                            let debug_response = dap::Response {
                                seq,
                                request_seq: debug_req.seq,
                                success: true,
                                message: None,
                                body,
                            };
                            channel.send(debug_response.into()).await?;
                        }
                        return Ok(());
                    }
                    (MockState::WaitingForConfigurationDone, command) => {
                        let body = match command {
                            RequestCommand::SetBreakpoints(_) => {
                                ResponseBody::SetBreakpoints(Default::default())
                            }
                            RequestCommand::SetFunctionBreakpoints(_) => {
                                ResponseBody::SetFunctionBreakpoints(Default::default())
                            }
                            RequestCommand::SetExceptionBreakpoints(_) => {
                                ResponseBody::SetExceptionBreakpoints(None)
                            }
                            other => anyhow::bail!(
                                "Protocol violation: received '{}' during configuration",
                                other.command_name()
                            ),
                        };
                        recorded.lock().unwrap().push(command.clone());
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body,
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;
                    }
                    (current_state, cmd) => {
                        anyhow::bail!(
                            "Protocol violation: received '{}' in state {:?}",
                            cmd.command_name(),
                            current_state
                        );
                    }
                }
            }
        }
        anyhow::bail!("Channel closed before completion, state: {:?}", state)
    }

    async fn record_breakpoint_install(caps: Capabilities) -> Vec<RequestCommand> {
        let config = launch_config(
            vec![
                BreakpointSpec::source("a.cpp", 10),
                BreakpointSpec::function("main"),
                BreakpointSpec::source("b.cpp", 20),
                BreakpointSpec::function("helper"),
            ],
            false,
        );
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_recording_config_requests(
            server,
            caps,
            Arc::clone(&recorded),
        ));
        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(2));
        let result = initializer.run(client).await;

        backend_handle.await.expect("backend panicked").unwrap();
        assert!(result.is_ok(), "init failed: {:?}", result);
        recorded.lock().unwrap().clone()
    }

    fn set_breakpoints_paths(recorded: &[RequestCommand]) -> Vec<&str> {
        let mut paths: Vec<&str> = recorded
            .iter()
            .filter_map(|command| match command {
                RequestCommand::SetBreakpoints(args) => args.source.path.as_deref(),
                _ => None,
            })
            .collect();
        paths.sort_unstable();
        paths
    }

    #[tokio::test]
    async fn test_function_breakpoints_sent_after_source_breakpoints_when_supported() {
        let recorded = record_breakpoint_install(Capabilities {
            supports_configuration_done_request: Some(true),
            supports_function_breakpoints: Some(true),
            ..Default::default()
        })
        .await;

        assert_eq!(recorded.len(), 3, "got {recorded:?}");
        assert_eq!(
            set_breakpoints_paths(&recorded[..2]),
            ["a.cpp", "b.cpp"],
            "expected one setBreakpoints per file first; got {recorded:?}"
        );
        match &recorded[2] {
            RequestCommand::SetFunctionBreakpoints(args) => {
                let names: Vec<&str> = args.breakpoints.iter().map(|bp| bp.name.as_str()).collect();
                assert_eq!(names, ["main", "helper"]);
            }
            other => panic!("expected a trailing setFunctionBreakpoints, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_function_breakpoints_skipped_when_not_supported() {
        let recorded = record_breakpoint_install(Capabilities {
            supports_configuration_done_request: Some(true),
            ..Default::default()
        })
        .await;

        assert_eq!(
            set_breakpoints_paths(&recorded),
            ["a.cpp", "b.cpp"],
            "source breakpoints are still installed; got {recorded:?}"
        );
        assert_eq!(
            recorded.len(),
            2,
            "setFunctionBreakpoints must not be sent without supportsFunctionBreakpoints; got {recorded:?}"
        );
    }

    #[tokio::test]
    async fn test_initialization_with_custom_initialize_args() {
        let config = DebugSessionConfig::builder()
            .spawn_config(SpawnConfig::Stdio(StdioSpawnConfig {
                cmd: "test".to_owned(),
                args: vec![],
                new_session: false,
            }))
            .debug_request(DebugRequest::Launch(
                serde_json::from_value(serde_json::json!({
                    "program": "/path/to/program"
                }))
                .unwrap(),
            ))
            .initialize_args(serde_json::json!({
                "adapterID": "cppdbg",
                "linesStartAt1": true,
                "columnsStartAt1": true,
                "pathFormat": "path"
            }))
            .install_default_exception_breakpoints(false)
            .build();

        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend(server));

        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(1));
        let result = initializer.run(client).await;

        let backend_result = backend_handle.await.expect("backend task panicked");
        assert!(
            backend_result.is_ok(),
            "Mock backend failed: {:?}",
            backend_result
        );
        assert!(result.is_ok(), "SessionInitializer failed: {:?}", result);
    }

    /// Mock backend that does not advertise supportsConfigurationDoneRequest,
    /// and expects no configurationDone request (per DAP spec). It sends the
    /// debug response only after the empty setExceptionBreakpoints that the
    /// spec makes the end of configuration for such an adapter.
    async fn mock_backend_no_config_done(
        mut channel: DuplexChannel,
        caps: Capabilities,
    ) -> anyhow::Result<()> {
        let mut seq: Seq = 1.into();
        let mut pending_debug_request: Option<dap::Request> = None;

        while let Ok(Some(msg)) = channel.recv().await {
            if let dap::Message::Request(req) = msg {
                match &req.command {
                    RequestCommand::Initialize(_) => {
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::Initialize(Some(caps.clone())),
                        };
                        seq = seq.next();
                        channel
                            .send(response.into())
                            .await
                            .context("Failed to send initialize response")?;
                    }

                    RequestCommand::Launch(_) | RequestCommand::Attach(_) => {
                        pending_debug_request = Some(req);
                        let initialized_event = dap::Event {
                            seq,
                            event: EventKind::Initialized(Default::default()),
                        };
                        seq = seq.next();
                        channel
                            .send(initialized_event.into())
                            .await
                            .context("Failed to send initialized event")?;
                    }

                    RequestCommand::SetExceptionBreakpoints(args)
                        if args.filters.is_empty() && args.filter_options.is_none() =>
                    {
                        let response = dap::Response {
                            seq,
                            request_seq: req.seq,
                            success: true,
                            message: None,
                            body: ResponseBody::SetExceptionBreakpoints(None),
                        };
                        seq = seq.next();
                        channel.send(response.into()).await?;

                        let debug_req = pending_debug_request
                            .take()
                            .context("setExceptionBreakpoints before launch/attach")?;
                        let debug_response_body = match &debug_req.command {
                            RequestCommand::Launch(_) => ResponseBody::Launch,
                            RequestCommand::Attach(_) => ResponseBody::Attach,
                            _ => unreachable!(),
                        };
                        let debug_response = dap::Response {
                            seq,
                            request_seq: debug_req.seq,
                            success: true,
                            message: None,
                            body: debug_response_body,
                        };
                        channel
                            .send(debug_response.into())
                            .await
                            .context("Failed to send debug response")?;
                        return Ok(());
                    }

                    // Invalid: out-of-order request, including unexpected ConfigurationDone
                    cmd => {
                        anyhow::bail!(
                            "Protocol violation: received '{}' (expected no configurationDone)",
                            cmd.command_name()
                        );
                    }
                }
            }
        }

        anyhow::bail!("Channel closed before completion")
    }

    async fn run_against_mock_without_config_done(caps: Capabilities, config: DebugSessionConfig) {
        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend_no_config_done(server, caps));

        let initializer = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(1));
        let result = initializer.run(client).await;

        let backend_result = backend_handle.await.expect("backend task panicked");
        assert!(
            backend_result.is_ok(),
            "Mock backend failed (it needs the empty setExceptionBreakpoints and no configurationDone): {:?}",
            backend_result
        );
        assert!(result.is_ok(), "SessionInitializer failed: {:?}", result);
    }

    #[tokio::test]
    async fn test_configuration_done_skipped_when_not_supported() {
        // Adapter does NOT advertise supportsConfigurationDoneRequest.
        // SessionInitializer should skip sending configurationDone and still succeed.
        run_against_mock_without_config_done(Capabilities::default(), launch_config(vec![], false))
            .await;
    }

    #[tokio::test]
    async fn test_legacy_end_of_configuration_sent_when_no_advertised_filter_is_selected() {
        let caps = Capabilities {
            exception_breakpoint_filters: Some(vec![ExceptionBreakpointsFilter {
                filter: "raised".to_string(),
                label: "Raised".to_string(),
                default: Some(false),
                ..Default::default()
            }]),
            ..Default::default()
        };
        run_against_mock_without_config_done(caps, launch_config(vec![], true)).await;
    }

    /// Drive `recv_message` once with `request` (a serialized DAP reverse
    /// request from the backend) and return the failure `Response` the
    /// initializer sends back. Asserts the reply echoes the inbound
    /// `request_seq`, is a failure, and arrives without hanging.
    async fn decline_reverse_request_response(request: serde_json::Value) -> dap::Response {
        let config = launch_config(vec![], false);
        let mut initializer = SessionInitializer::new(config, untracked_disconnect());
        let (mut server, mut client) = DuplexChannel::in_memory(1024);

        let req: dap::Request =
            serde_json::from_value(request).expect("valid reverse request JSON");
        let req_seq = req.seq;
        let req_command = req.command_name().to_string();
        server.send(req.into()).await.expect("send reverse request");

        // recv_message processes the request (sending a decline) and returns it.
        tokio::time::timeout(
            Duration::from_secs(5),
            initializer.recv_message(&mut client),
        )
        .await
        .expect("recv_message should not hang")
        .expect("recv_message ok")
        .expect("a message was received");

        let resp_msg = tokio::time::timeout(Duration::from_secs(5), server.recv())
            .await
            .expect("decline response should be sent without hanging")
            .expect("recv ok")
            .expect("a response was received");

        match resp_msg {
            dap::Message::Response(resp) => {
                assert_eq!(
                    resp.request_seq, req_seq,
                    "decline must echo the inbound request_seq"
                );
                assert!(!resp.success, "decline must be a failure response");
                assert!(
                    resp.message
                        .as_deref()
                        .is_some_and(|m| m.contains(&req_command)),
                    "decline must carry a human-readable reason naming the command, got: {:?}",
                    resp.message
                );
                resp
            }
            other => panic!("expected a Response, got {:?}", other.message_type()),
        }
    }

    #[tokio::test]
    async fn test_decline_start_debugging_reverse_request() {
        let resp = decline_reverse_request_response(serde_json::json!({
            "seq": 42,
            "command": "startDebugging",
            "arguments": { "request": "launch", "configuration": {} }
        }))
        .await;
        assert!(
            matches!(resp.body, ResponseBody::StartDebugging),
            "startDebugging decline should use the StartDebugging response body"
        );
    }

    #[tokio::test]
    async fn test_decline_run_in_terminal_reverse_request() {
        let resp = decline_reverse_request_response(serde_json::json!({
            "seq": 7,
            "command": "runInTerminal",
            "arguments": { "cwd": "/tmp", "args": ["echo", "hi"] }
        }))
        .await;
        assert!(
            matches!(resp.body, ResponseBody::RunInTerminal(_)),
            "runInTerminal decline should use the RunInTerminal response body"
        );
    }

    #[tokio::test]
    async fn test_decline_unknown_reverse_request() {
        let resp = decline_reverse_request_response(serde_json::json!({
            "seq": 99,
            "command": "someUnknownReverseRequest",
            "arguments": {}
        }))
        .await;
        match resp.body {
            ResponseBody::Unknown(u) => assert_eq!(u.command, "someUnknownReverseRequest"),
            other => panic!("expected an Unknown response body, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_decline_unexpected_known_request() {
        // A backend should never send `threads` as a reverse request, but the
        // handler is total and must still decline it via the catch-all arm,
        // keyed by the command name.
        let resp = decline_reverse_request_response(serde_json::json!({
            "seq": 5,
            "command": "threads"
        }))
        .await;
        match resp.body {
            ResponseBody::Unknown(u) => assert_eq!(u.command, "threads"),
            other => panic!(
                "expected an Unknown catch-all response body, got {:?}",
                other
            ),
        }
    }

    // ----- startDebugging spawn-handler tests (mpsc-channel seam) -----

    /// A debugpy-style headless config with autoSpawn enabled and a tcp
    /// connect-back rule keyed on `request == "attach"` and
    /// `configuration.connect.{host,port}`.
    fn child_spawn_config() -> DebugSessionConfig {
        serde_json::from_str(
            r#"{
                "spawnConfig": { "type": "stdio", "cmd": "python", "args": ["-m", "debugpy.adapter"] },
                "childSessions": {
                    "autoSpawn": true,
                    "maxDepth": 2,
                    "profile": {
                        "rules": [{
                            "when": {
                                "request": "attach",
                                "exists": ["configuration.connect.host", "configuration.connect.port"]
                            },
                            "childBackend": {
                                "type": "tcp",
                                "host": "${configuration.connect.host}",
                                "port": "${configuration.connect.port}"
                            },
                            "debugRequest": { "request": "${request}", "arguments": "${configuration}" }
                        }]
                    }
                }
            }"#,
        )
        .unwrap()
    }

    /// A `startDebugging` reverse request that resolves under `child_spawn_config`
    /// (attach to `configuration.connect`).
    fn attach_start_debugging(seq: i64) -> dap::Request {
        serde_json::from_value(serde_json::json!({
            "seq": seq,
            "command": "startDebugging",
            "arguments": {
                "request": "attach",
                "configuration": { "connect": { "host": "127.0.0.1", "port": 5679 } }
            }
        }))
        .expect("valid startDebugging request")
    }

    /// Drive `recv_message` once (bounded) so the handler processes a request.
    async fn drive_recv(initializer: &mut SessionInitializer, client: &mut DuplexChannel) {
        tokio::time::timeout(Duration::from_secs(5), initializer.recv_message(client))
            .await
            .expect("recv_message should not hang")
            .expect("recv_message ok");
    }

    async fn read_response(server: &mut DuplexChannel) -> dap::Response {
        match tokio::time::timeout(Duration::from_secs(5), server.recv())
            .await
            .expect("a response should be sent without hanging")
            .expect("recv ok")
            .expect("a response message")
        {
            dap::Message::Response(resp) => resp,
            other => panic!("expected a Response, got {:?}", other.message_type()),
        }
    }

    #[tokio::test]
    async fn test_start_debugging_spawns_child_and_acks() {
        let (spawn_tx, mut spawn_rx) = mpsc::channel(1);
        let mut initializer = SessionInitializer::new(child_spawn_config(), untracked_disconnect())
            .with_child_spawn_tx(spawn_tx);
        let (mut server, mut client) = DuplexChannel::in_memory(1024);

        // Fake supervisor: assert the resolved child config, then confirm spawn.
        let supervisor = tokio::spawn(async move {
            let req = spawn_rx.recv().await.expect("a spawn request");
            match &req.config.spawn_config {
                SpawnConfig::Tcp(tcp) => {
                    assert_eq!(
                        tcp.addr,
                        "127.0.0.1:5679".parse().unwrap(),
                        "child should connect to configuration.connect"
                    );
                }
                other => panic!("expected tcp child backend, got {other:?}"),
            }
            req.reply.send(Ok(())).expect("reply delivered");
        });

        server
            .send(attach_start_debugging(50).into())
            .await
            .unwrap();
        drive_recv(&mut initializer, &mut client).await;

        let resp = read_response(&mut server).await;
        assert_eq!(resp.request_seq, Seq(50), "ack must echo request_seq");
        assert!(resp.success, "a confirmed spawn must ack success");
        assert!(matches!(resp.body, ResponseBody::StartDebugging));

        supervisor.await.unwrap();
    }

    #[tokio::test]
    async fn test_start_debugging_spawn_failure_fails_closed() {
        let (spawn_tx, mut spawn_rx) = mpsc::channel(1);
        let mut initializer = SessionInitializer::new(child_spawn_config(), untracked_disconnect())
            .with_child_spawn_tx(spawn_tx);
        let (mut server, mut client) = DuplexChannel::in_memory(1024);

        let supervisor = tokio::spawn(async move {
            let req = spawn_rx.recv().await.expect("a spawn request");
            req.reply
                .send(Err(anyhow::anyhow!("simulated spawn failure")))
                .expect("reply delivered");
        });

        server
            .send(attach_start_debugging(51).into())
            .await
            .unwrap();
        drive_recv(&mut initializer, &mut client).await;

        let resp = read_response(&mut server).await;
        assert_eq!(resp.request_seq, Seq(51));
        assert!(!resp.success, "a spawn failure must fail closed");
        assert!(matches!(resp.body, ResponseBody::StartDebugging));

        supervisor.await.unwrap();
    }

    #[tokio::test]
    async fn test_start_debugging_resolver_error_fails_closed_without_spawning() {
        let (spawn_tx, mut spawn_rx) = mpsc::channel(1);
        let mut initializer = SessionInitializer::new(child_spawn_config(), untracked_disconnect())
            .with_child_spawn_tx(spawn_tx);
        let (mut server, mut client) = DuplexChannel::in_memory(1024);

        // request kind "launch" doesn't match the rule (which requires "attach").
        let req: dap::Request = serde_json::from_value(serde_json::json!({
            "seq": 52,
            "command": "startDebugging",
            "arguments": { "request": "launch", "configuration": {} }
        }))
        .unwrap();
        server.send(req.into()).await.unwrap();
        drive_recv(&mut initializer, &mut client).await;

        let resp = read_response(&mut server).await;
        assert!(!resp.success, "an unresolvable request must fail closed");
        assert!(matches!(resp.body, ResponseBody::StartDebugging));
        assert!(
            spawn_rx.try_recv().is_err(),
            "a resolver error must not reach the supervisor"
        );
    }

    #[tokio::test]
    async fn test_start_debugging_max_depth_zero_fails_closed_without_spawning() {
        let config: DebugSessionConfig = serde_json::from_str(
            r#"{
                "spawnConfig": { "type": "stdio", "cmd": "python" },
                "childSessions": { "autoSpawn": true, "maxDepth": 0, "profile": { "rules": [] } }
            }"#,
        )
        .unwrap();
        let (spawn_tx, mut spawn_rx) = mpsc::channel(1);
        let mut initializer =
            SessionInitializer::new(config, untracked_disconnect()).with_child_spawn_tx(spawn_tx);
        let (mut server, mut client) = DuplexChannel::in_memory(1024);

        server
            .send(attach_start_debugging(53).into())
            .await
            .unwrap();
        drive_recv(&mut initializer, &mut client).await;

        let resp = read_response(&mut server).await;
        assert!(!resp.success, "max_depth==0 must fail closed");
        assert!(
            spawn_rx.try_recv().is_err(),
            "max_depth==0 must not reach the supervisor"
        );
    }

    #[tokio::test]
    async fn test_start_debugging_without_supervisor_channel_fails_closed() {
        // autoSpawn is on but no spawn channel was installed (a wiring error):
        // fail closed rather than panic, drop, or hang.
        let mut initializer = SessionInitializer::new(child_spawn_config(), untracked_disconnect());
        let (mut server, mut client) = DuplexChannel::in_memory(1024);

        server
            .send(attach_start_debugging(54).into())
            .await
            .unwrap();
        drive_recv(&mut initializer, &mut client).await;

        let resp = read_response(&mut server).await;
        assert!(
            !resp.success,
            "autoSpawn with no supervisor channel must fail closed"
        );
        assert!(matches!(resp.body, ResponseBody::StartDebugging));
    }

    // ----- supportsStartDebuggingRequest capability gate -----

    #[test]
    fn test_supports_start_debugging_gate() {
        // The capability is advertised only when this process holds a supervisor
        // channel AND the config/profile gates pass; install a dummy channel so
        // each case below exercises its specific config gate, not the
        // missing-channel gate (covered separately at the end).
        fn with_channel(config: DebugSessionConfig) -> SessionInitializer {
            SessionInitializer::new(config, untracked_disconnect())
                .with_child_spawn_tx(mpsc::channel(1).0)
        }

        // debugpy-style config: autoSpawn + a tcp connect-back rule (a literal
        // backend, compatible with any parent) -> advertised on Unix.
        assert_eq!(
            with_channel(child_spawn_config()).supports_start_debugging(),
            cfg!(unix),
            "debugpy-style config should advertise on Unix"
        );

        // No child_sessions -> never advertised.
        assert!(
            !with_channel(launch_config(vec![], false)).supports_start_debugging(),
            "config without child_sessions must not advertise"
        );

        // autoSpawn off -> not advertised.
        let off: DebugSessionConfig = serde_json::from_str(
            r#"{
                "spawnConfig": { "type": "stdio", "cmd": "python" },
                "childSessions": {
                    "autoSpawn": false,
                    "profile": { "rules": [{
                        "when": {},
                        "childBackend": { "type": "inheritParentStdio" },
                        "debugRequest": { "request": "${request}", "arguments": "${configuration}" }
                    }] }
                }
            }"#,
        )
        .unwrap();
        assert!(!with_channel(off).supports_start_debugging());

        // maxDepth 0 -> not advertised.
        let depth0: DebugSessionConfig = serde_json::from_str(
            r#"{
                "spawnConfig": { "type": "stdio", "cmd": "python" },
                "childSessions": {
                    "autoSpawn": true,
                    "maxDepth": 0,
                    "profile": { "rules": [{
                        "when": {},
                        "childBackend": { "type": "inheritParentStdio" },
                        "debugRequest": { "request": "${request}", "arguments": "${configuration}" }
                    }] }
                }
            }"#,
        )
        .unwrap();
        assert!(!with_channel(depth0).supports_start_debugging());

        // autoSpawn on but no rule whose action fits the parent backend
        // (parentBackend rule + stdio parent) -> not advertised.
        let incompatible: DebugSessionConfig = serde_json::from_str(
            r#"{
                "spawnConfig": { "type": "stdio", "cmd": "lldb-dap" },
                "childSessions": {
                    "autoSpawn": true,
                    "profile": { "rules": [{
                        "when": { "parentBackend": ["tcp", "uds"] },
                        "childBackend": { "type": "parentBackend" },
                        "debugRequest": { "request": "${request}", "arguments": "${configuration}" }
                    }] }
                }
            }"#,
        )
        .unwrap();
        assert!(
            !with_channel(incompatible).supports_start_debugging(),
            "a stdio parent with only a parentBackend rule must not advertise"
        );

        // Valid config but NO supervisor channel installed (e.g.
        // `setup_child_supervisor` returned None because `current_exe()` failed)
        // -> not advertised, even though the config/profile gates would pass.
        assert!(
            !SessionInitializer::new(child_spawn_config(), untracked_disconnect())
                .supports_start_debugging(),
            "valid config without a supervisor channel must not advertise"
        );
    }

    #[test]
    fn test_initialize_advertises_capability_only_when_enabled() {
        let enabled = super::requests::initialize(None, true).unwrap();
        match enabled.command {
            RequestCommand::Initialize(args) => {
                assert_eq!(args.supports_start_debugging_request, Some(true));
            }
            other => panic!("expected Initialize, got {other:?}"),
        }

        let disabled = super::requests::initialize(None, false).unwrap();
        match disabled.command {
            RequestCommand::Initialize(args) => {
                assert_eq!(args.supports_start_debugging_request, None);
            }
            other => panic!("expected Initialize, got {other:?}"),
        }

        // Applied even on the full-override path, so an override can't drop it.
        let overridden =
            super::requests::initialize(Some(&serde_json::json!({ "adapterID": "x" })), true)
                .unwrap();
        match overridden.command {
            RequestCommand::Initialize(args) => {
                assert_eq!(args.supports_start_debugging_request, Some(true));
            }
            other => panic!("expected Initialize, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_with_handshake_failed_flags_only_handshake_errors() {
        let config = DebugSessionConfig::builder()
            .spawn_config(SpawnConfig::Stdio(StdioSpawnConfig {
                cmd: "test".to_owned(),
                args: vec![],
                new_session: false,
            }))
            .debug_request(DebugRequest::Launch(
                serde_json::from_value(serde_json::json!({ "program": "/path/to/program" }))
                    .unwrap(),
            ))
            .install_default_exception_breakpoints(false)
            .build();

        let failed = Arc::new(AtomicBool::new(false));
        let (server, client) = DuplexChannel::in_memory(1024);
        drop(server);
        let result = SessionInitializer::new(config.clone(), untracked_disconnect())
            .with_timeout(Duration::from_secs(1))
            .with_handshake_failed(failed.clone())
            .run(client)
            .await;
        assert!(result.is_err(), "closed peer must fail the handshake");
        assert!(
            failed.load(Ordering::SeqCst),
            "handshake failure must set the flag"
        );

        let succeeded_flag = Arc::new(AtomicBool::new(false));
        let (server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(mock_backend(server));
        let result = SessionInitializer::new(config, untracked_disconnect())
            .with_timeout(Duration::from_secs(1))
            .with_handshake_failed(succeeded_flag.clone())
            .run(client)
            .await;
        assert!(result.is_ok(), "mock handshake should succeed: {result:?}");
        assert!(
            !succeeded_flag.load(Ordering::SeqCst),
            "successful handshake must leave the flag false"
        );
        backend_handle
            .await
            .expect("backend task panicked")
            .expect("mock backend failed");
    }

    #[tokio::test]
    async fn test_initialized_event_before_initialize_response_completes_handshake() {
        let (mut server, client) = DuplexChannel::in_memory(1024);
        let backend_handle = tokio::spawn(async move {
            let mut seq = Seq(1);
            let mut launch_seq = None;
            while let Some(dap::Message::Request(req)) = server.recv().await? {
                match req.command {
                    RequestCommand::Initialize(_) => {
                        send_event(&mut server, &mut seq, EventKind::Initialized(None)).await?;
                        let caps = Capabilities {
                            supports_configuration_done_request: Some(true),
                            ..Default::default()
                        };
                        let resp =
                            response(&mut seq, req.seq, ResponseBody::Initialize(Some(caps)));
                        server.send(resp.into()).await?;
                    }
                    RequestCommand::Launch(_) => launch_seq = Some(req.seq),
                    RequestCommand::ConfigurationDone(_) => {
                        let lseq = launch_seq.context("configurationDone before launch")?;
                        for (rseq, body) in [
                            (req.seq, ResponseBody::ConfigurationDone),
                            (lseq, ResponseBody::Launch),
                        ] {
                            server.send(response(&mut seq, rseq, body).into()).await?;
                        }
                        return Ok::<(), anyhow::Error>(());
                    }
                    _ => {}
                }
            }
            anyhow::bail!("channel closed before configurationDone")
        });

        let result = SessionInitializer::new(launch_config(vec![], false), untracked_disconnect())
            .with_timeout(Duration::from_millis(500))
            .run(client)
            .await;
        assert!(
            result.is_ok(),
            "initialized event arriving before initialize response must complete handshake: {result:?}"
        );
        backend_handle
            .await
            .expect("backend task panicked")
            .expect("mock backend failed");
    }
}
