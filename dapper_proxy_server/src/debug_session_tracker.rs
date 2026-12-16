// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

mod breakpoint_state;
mod exception_filter_state;
mod execution_state;

pub use execution_state::DispatchStamp;
pub use execution_state::ReadTarget;
pub use execution_state::ReplyStamp;
mod history_writer;
mod output_state;
mod tracker_inner;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

pub use breakpoint_state::BreakpointDiff;
pub(crate) use breakpoint_state::breakpoints_with_fallback;
pub(crate) use breakpoint_state::resolved_source_path;
use dapper_config::DapperConfig;
use dapper_dap_protocol::capabilities::Capabilities;
use dapper_dap_protocol::capabilities::apply_capabilities_event;
use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::data_types::SourceBreakpoint;
use dapper_dap_protocol::events::EventKind;
use dapper_dap_protocol::protocol::Event;
use dapper_dap_protocol::protocol::Message;
use dapper_dap_protocol::protocol::Request;
use dapper_dap_protocol::protocol::Response;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_dap_protocol::responses::ResponseBody;
pub use dapper_session::BreakpointInfo;
pub use dapper_session::ExceptionFilterEntry;
use dapper_session::Port;
use dapper_session::RequestType;
use dapper_session::ScopeId;
use dapper_session::SessionId;
use dapper_session::SessionInfo;
use dapper_session::SessionStore;
use dapper_session::session_type_from_args;
#[cfg(test)]
use execution_state::ExecutionState;
use tokio::sync::watch;
use tracker_inner::DebugSessionTrackerInner;

use crate::dapper_event::DapperEvent;
use crate::stop_policy;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClientType {
    Main,
    Secondary,
}

#[derive(Debug, Clone)]
pub struct DebugSessionTracker {
    /// Session ID — immutable after construction, readable without locking.
    session_id: SessionId,
    /// The parent proxy's session id, when this proxy was spawned as a child
    /// via a `startDebugging` reverse request. Immutable after construction;
    /// stamped into the written `SessionInfo`. `None` for root sessions.
    parent_session_id: Option<SessionId>,
    /// The file name of the debug adapter the proxy spawned, naming the
    /// debugger when the launch/attach request has no `type`. Immutable after
    /// construction; `None` when the proxy connected to a running adapter.
    adapter: Option<String>,
    /// Configuration — immutable after construction, readable without locking.
    config: DapperConfig,
    /// Where session files are written and other sessions are discovered.
    /// `None` when no sessions dir is available: session files are skipped
    /// (with a warning) and other-session discovery is empty.
    sessions: Option<SessionStore>,
    inner: Arc<Mutex<DebugSessionTrackerInner>>,
    disconnect: watch::Sender<SessionDisconnect>,
    started_at: std::time::SystemTime,
}

/// Whether any client has sent the adapter a `disconnect` request, and
/// whether the adapter has answered the first one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDisconnect {
    NotSent,
    /// Sent with this backend seq, not answered yet.
    Sent(Seq),
    Answered,
}

impl DebugSessionTracker {
    /// Create a new debug session tracker
    ///
    /// # Arguments
    /// * `session_id` - Unique identifier for this debug session
    /// * `config` - Dapper configuration (the caller's single loaded copy)
    /// * `sessions` - Session store for session files, if one is available
    pub(crate) fn new(
        session_id: SessionId,
        config: DapperConfig,
        sessions: Option<SessionStore>,
    ) -> Self {
        let inner = Arc::new(Mutex::new(DebugSessionTrackerInner::new(
            &session_id,
            config.context.max_output_lines,
        )));
        Self {
            session_id,
            parent_session_id: None,
            adapter: None,
            config,
            sessions,
            inner,
            disconnect: watch::Sender::new(SessionDisconnect::NotSent),
            started_at: std::time::SystemTime::now(),
        }
    }

    /// When the debug session began.
    pub fn started_at(&self) -> std::time::SystemTime {
        self.started_at
    }

    /// Follows whether a client has sent the adapter `disconnect`, and
    /// whether the adapter has answered it.
    pub fn session_disconnect(&self) -> watch::Receiver<SessionDisconnect> {
        self.disconnect.subscribe()
    }

    /// Set the parent session id (the proxy that spawned this one as a child).
    /// Must be set before any client is created so all tracker clones observe
    /// it. `None` for root sessions.
    pub(crate) fn with_parent_session_id(mut self, parent_session_id: Option<SessionId>) -> Self {
        self.parent_session_id = parent_session_id;
        self
    }

    /// Set the spawned debug adapter's file name. Must be set before any
    /// client is created so all tracker clones observe it.
    pub(crate) fn with_adapter(mut self, adapter: Option<String>) -> Self {
        self.adapter = adapter;
        self
    }

    /// Acquire the inner lock and apply `f`, recovering from poisoning.
    /// Tracker state is advisory bookkeeping: skipping updates on a
    /// poisoned lock would silently drop every subsequent update, while
    /// recovery risks at most the one update a panicking writer left
    /// unfinished.
    fn with_inner<R>(&self, f: impl FnOnce(&mut DebugSessionTrackerInner) -> R) -> R {
        f(&mut self.inner.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Track a message from a client going to the backend.
    pub(crate) fn track_message_from_client(&self, message: &Message, client_type: ClientType) {
        if let Message::Request(request) = message {
            match &request.command {
                // Only track the set breakpoints request for the main client
                // As the 2nd clients already track the breakpoints they created explicitly in
                // their set breakpoints function.
                RequestCommand::SetBreakpoints(bp_args) if client_type == ClientType::Main => {
                    if let Some(source_path) =
                        bp_args.source.path.as_deref().filter(|p| !p.is_empty())
                    {
                        let specs = if let Some(breakpoints) = &bp_args.breakpoints {
                            breakpoints.clone()
                        } else if let Some(lines) = &bp_args.lines {
                            lines
                                .iter()
                                .map(|&line| SourceBreakpoint {
                                    line,
                                    ..Default::default()
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        self.track_breakpoint_request(request.seq, source_path, specs);
                    }
                }
                // Secondary clients record adapter-accepted filters explicitly.
                RequestCommand::SetExceptionBreakpoints(args)
                    if client_type == ClientType::Main =>
                {
                    let entries = exception_filter_state::parse_request_entries(args);
                    self.track_exception_filter_request(request.seq, entries);
                }
                // Track launch/attach requests to capture session info
                RequestCommand::Launch(args) => {
                    self.track_launch_or_attach(
                        RequestType::Launch,
                        serde_json::to_value(args).ok(),
                    );
                }
                RequestCommand::Attach(args) => {
                    self.track_launch_or_attach(
                        RequestType::Attach,
                        serde_json::to_value(args).ok(),
                    );
                }
                _ => {}
            }
        }
    }

    pub(crate) fn is_redundant_disconnect(&self, request: &Request) -> bool {
        Self::ends_session(request) && *self.disconnect.borrow() != SessionDisconnect::NotSent
    }

    fn ends_session(request: &Request) -> bool {
        matches!(&request.command, RequestCommand::Disconnect(args)
            if args.as_ref().and_then(|args| args.restart) != Some(true))
    }

    pub(crate) fn track_execution_request_to_backend(&self, request: &Request) {
        if Self::ends_session(request) {
            self.disconnect.send_if_modified(|disconnect| {
                let first = *disconnect == SessionDisconnect::NotSent;
                if first {
                    *disconnect = SessionDisconnect::Sent(request.seq);
                }
                first
            });
        }
        self.with_inner(|inner| inner.execution_state.track_request(request));
    }

    #[cfg(test)]
    pub(crate) fn track_message_to_client(&self, message: &Message) {
        self.track_message_metadata_to_client(message);
        match message {
            Message::Response(response) => self.track_execution_response_from_backend(response),
            Message::Event(event) => self.track_execution_event_from_backend(event),
            _ => {}
        }
    }

    pub(crate) fn track_message_metadata_to_client(&self, message: &Message) {
        if let Message::Response(response) = message {
            if response.command_name() == "setBreakpoints" {
                self.with_inner(|inner| inner.breakpoint_state.complete_response(response));
            }
            if response.success
                && let ResponseBody::Initialize(caps) = &response.body
            {
                self.with_inner(|inner| {
                    inner.adapter_capabilities = caps.clone();
                });
            }
            if response.command_name() == "setExceptionBreakpoints" {
                let success = response.success;
                let request_seq = response.request_seq;
                self.with_inner(|inner| {
                    inner
                        .exception_filter_state
                        .complete_response(request_seq, success);
                });
            }
        }
        if let Message::Event(event) = message {
            match &event.event {
                EventKind::Output(_) => self.track_output_event(event),
                EventKind::Breakpoint(bp_event) => {
                    self.with_inner(|inner| {
                        inner
                            .breakpoint_state
                            .apply_breakpoint_event(&bp_event.reason, &bp_event.breakpoint);
                    });
                }
                _ => {}
            }
        }
    }

    pub(crate) fn track_execution_response_from_backend(&self, response: &Response) {
        if response.command_name() == "disconnect" {
            self.disconnect.send_if_modified(|disconnect| {
                let answers = *disconnect == SessionDisconnect::Sent(response.request_seq);
                if answers {
                    *disconnect = SessionDisconnect::Answered;
                }
                answers
            });
        }
        self.with_inner(|inner| {
            inner
                .execution_state
                .track_response(response, inner.adapter_capabilities.as_ref());
        });
    }

    pub(crate) fn track_execution_event_from_backend(&self, event: &Event) {
        if let EventKind::Capabilities(caps_event) = &event.event {
            self.with_inner(|inner| {
                apply_capabilities_event(
                    &mut inner.adapter_capabilities,
                    caps_event.capabilities.clone(),
                );
            });
        }
        // A backend that emits a successful `controlPlaneStatus` is itself a
        // dapper proxy. Logged on first detection only.
        if let Some(DapperEvent::ControlPlaneStatus(status)) = DapperEvent::from_event(&event.event)
            && status.success
            && self.mark_backend_is_dapper()
        {
            tracing::info!(
                relay_mode_triggered = true,
                backend_session_id = %status.session_id,
                backend_control_port = ?status.port,
                "detected backend is a dapper proxy; relay candidate"
            );
        }
        self.with_inner(|inner| inner.execution_state.track_event(event));
    }

    pub(crate) fn get_breakpoints(&self, source_path: &str) -> Vec<BreakpointInfo> {
        self.with_inner(|inner| inner.breakpoint_state.get_breakpoints(source_path))
    }

    pub fn register_control_plane(
        &self,
        control_plane_port: Option<Port>,
        scope_id: Option<ScopeId>,
    ) {
        let to_save = self.with_inner(|inner| {
            inner.control_plane_port = control_plane_port;
            inner.scope_id = scope_id;
            inner.try_finalize_session(
                &self.session_id,
                self.parent_session_id.as_ref(),
                self.adapter.as_deref(),
            )
        });
        self.save_session_file(to_save);
    }

    pub fn get_session_info(&self) -> Option<SessionInfo> {
        self.with_inner(|inner| inner.session_info.clone())
    }

    pub fn adapter_capabilities(&self) -> Option<Capabilities> {
        self.with_inner(|inner| inner.adapter_capabilities.clone())
    }

    /// The DAP request that stops this session. See [`stop_policy`].
    pub fn stop_request(&self) -> RequestCommand {
        self.with_inner(|inner| {
            let session_type = inner
                .debugger_args
                .as_ref()
                .and_then(session_type_from_args);

            stop_policy::stop_request(
                inner.request_type,
                session_type,
                inner.adapter_capabilities.as_ref(),
                &self.config.stop,
            )
        })
    }

    /// Record that the backend was detected to be a dapper proxy.
    fn mark_backend_is_dapper(&self) -> bool {
        self.with_inner(|inner| {
            if inner.backend_is_dapper {
                false
            } else {
                inner.backend_is_dapper = true;
                true
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn backend_is_dapper(&self) -> bool {
        self.with_inner(|inner| inner.backend_is_dapper)
    }

    #[cfg(test)]
    pub(crate) fn get_execution_state(&self) -> ExecutionState {
        self.with_inner(|inner| inner.execution_state.clone())
    }

    #[cfg(test)]
    pub(crate) fn is_stopped(&self) -> bool {
        self.with_inner(|inner| inner.execution_state.is_all_stopped())
    }

    /// Track a setBreakpoints request's source path to match with its response later
    fn track_breakpoint_request(&self, seq: Seq, source_path: &str, specs: Vec<SourceBreakpoint>) {
        self.with_inner(|inner| {
            inner
                .breakpoint_state
                .track_request(seq, source_path.to_string(), specs);
        });
    }

    /// Track a setExceptionBreakpoints request keyed by its main-client seq
    /// so we can commit the entries on a successful response.
    fn track_exception_filter_request(&self, seq: Seq, entries: Vec<ExceptionFilterEntry>) {
        self.with_inner(|inner| {
            inner.exception_filter_state.track_request(seq, entries);
        });
    }

    /// Replace a secondary client's filters with the adapter-accepted set.
    pub(crate) fn update_exception_filters(&self, entries: Vec<ExceptionFilterEntry>) {
        self.with_inner(|inner| {
            inner.exception_filter_state.replace(entries);
        });
    }

    /// Read the current installed exception filter set, sorted by filter id.
    pub(crate) fn get_installed_exception_filters(&self) -> Vec<ExceptionFilterEntry> {
        self.with_inner(|inner| inner.exception_filter_state.get_installed().to_vec())
    }

    /// Track launch or attach requests to capture session information
    fn track_launch_or_attach(
        &self,
        request_type: RequestType,
        debugger_args: Option<serde_json::Value>,
    ) {
        let session_id = &self.session_id;
        let to_save = self.with_inner(|inner| {
            inner.debugger_args = debugger_args;
            inner.request_type = Some(request_type);

            tracing::debug!(
                request_type = ?request_type,
                session_type = inner.debugger_args.as_ref().and_then(session_type_from_args),
                "Captured session info from {:?} request",
                request_type
            );

            inner.try_finalize_session(
                session_id,
                self.parent_session_id.as_ref(),
                self.adapter.as_deref(),
            )
        });
        self.save_session_file(to_save);
    }

    /// Persist a finalized `SessionInfo` outside the tracker lock (file IO
    /// must not block message tracking). Racing finalizers may both save;
    /// each save atomically renames a consistent snapshot, so either may win.
    fn save_session_file(&self, info: Option<SessionInfo>) {
        let Some(info) = info else { return };
        let Some(store) = &self.sessions else {
            tracing::warn!("Session store unavailable; session file not written");
            return;
        };
        match store.save(&info) {
            Ok(path) => {
                tracing::info!("Session file written to: {}", path.display());
                self.with_inner(|inner| inner.session_file_written = true);
            }
            Err(e) => {
                tracing::warn!("Failed to write session file: {}", e);
            }
        }
    }

    /// Track breakpoints when source path is explicitly known.
    /// This is used by the MCP set_breakpoints command where the source path is known upfront.
    /// `requested_source_path` is the original path from the caller; `resolved_source_path`
    /// is the path the debug adapter response reported, if any.
    /// Returns a diff of breakpoints to add and remove.
    pub fn track_breakpoints_with_source(
        &self,
        requested_source_path: &str,
        resolved_source_path: Option<&str>,
        new_breakpoints: Vec<BreakpointInfo>,
    ) -> BreakpointDiff {
        self.with_inner(|inner| {
            // Read only a direct entry under `resolved_source_path`: following
            // `resolved`'s own alias would diff against another key that
            // `replace_source` leaves untouched.
            let old_breakpoints = resolved_source_path
                .filter(|path| !path.is_empty())
                .and_then(|resolved| inner.breakpoint_state.breakpoints.get(resolved).cloned())
                .unwrap_or_else(|| {
                    inner
                        .breakpoint_state
                        .get_breakpoints(requested_source_path)
                });
            let diff = Self::compute_breakpoint_diff(&old_breakpoints, &new_breakpoints);
            inner.breakpoint_state.replace_source(
                requested_source_path,
                resolved_source_path,
                new_breakpoints,
            );
            diff
        })
    }

    /// Track output events from the debugger (stdout, stderr, console)
    fn track_output_event(&self, event: &Event) {
        if let EventKind::Output(output) = &event.event {
            let dap_seq = event.seq;
            let history_writer = self.with_inner(|inner| {
                inner
                    .output_state
                    .buffer_output(&output.output, output.category.as_ref(), dap_seq)
            });
            if let Some(writer) = history_writer {
                writer.ensure_thread_started();
            }
        }
    }

    pub fn dispatch_stamp(&self, target: ReadTarget) -> DispatchStamp {
        self.with_inner(|inner| inner.execution_state.dispatch_stamp(target))
    }

    pub fn reply_stamp(&self) -> ReplyStamp {
        self.with_inner(|inner| inner.execution_state.reply_stamp())
    }

    pub fn response_context(&self) -> Option<dapper_session::ResponseContext> {
        if !self.config.context.enable {
            let session = if self.config.context.show_session {
                self.with_inner(|inner| inner.session_info.clone())
            } else {
                None
            };
            return Some(dapper_session::ResponseContext {
                session,
                ..Default::default()
            });
        }

        let ctx = &self.config.context;

        // Single lock acquisition for all mutable state, then drop
        // the lock before any filesystem I/O.
        let (
            session,
            scope_id,
            execution_state,
            breakpoints,
            installed_exception_filters,
            output,
            pending_history_flush,
        ) = self.with_inner(|inner| {
            let session = if ctx.show_session {
                inner.session_info.clone()
            } else {
                None
            };

            let execution_state = if ctx.show_execution_state {
                Some(inner.execution_state.summary())
            } else {
                None
            };

            let breakpoints = if ctx.show_breakpoints {
                inner.breakpoint_state.breakpoints.clone()
            } else {
                Default::default()
            };

            let installed_exception_filters = if ctx.show_exception_breakpoints {
                inner.exception_filter_state.get_installed().to_vec()
            } else {
                Vec::new()
            };

            let (output, pending_history_flush) =
                if ctx.max_output_lines > 0 && inner.output_state.has_buffered_output() {
                    let (buffered, flush) = inner.output_state.take_buffered_output();
                    (buffered, Some(flush))
                } else {
                    (Default::default(), None)
                };

            (
                session,
                inner.scope_id.clone(),
                execution_state,
                breakpoints,
                installed_exception_filters,
                output,
                pending_history_flush,
            )
        });

        // Filesystem I/O happens here, outside the lock. Flush buffered output
        // before advertising its path so a failed flush returns None.
        let output_history_file =
            pending_history_flush.and_then(history_writer::PendingHistoryFlush::flush);
        let other_sessions = match (&self.sessions, ctx.show_sessions) {
            (Some(store), true) => store
                .iter_active_sessions(scope_id)
                .filter(|s| s.session_id != self.session_id)
                .collect(),
            _ => vec![],
        };

        Some(dapper_session::ResponseContext {
            session,
            other_sessions,
            execution_state,
            breakpoints,
            installed_exception_filters,
            output,
            output_history_file,
            ..Default::default()
        })
    }

    /// Compute the difference between old and new breakpoints
    fn compute_breakpoint_diff(
        old_breakpoints: &[BreakpointInfo],
        new_breakpoints: &[BreakpointInfo],
    ) -> BreakpointDiff {
        let mut old_matched = vec![false; old_breakpoints.len()];
        let mut to_add = Vec::new();

        for new_bp in new_breakpoints {
            if let Some(old_idx) = old_breakpoints
                .iter()
                .enumerate()
                .position(|(i, old_bp)| !old_matched[i] && old_bp == new_bp)
            {
                old_matched[old_idx] = true;
            } else {
                to_add.push(new_bp.clone());
            }
        }

        let to_remove: Vec<_> = old_breakpoints
            .iter()
            .enumerate()
            .filter(|&(i, _)| !old_matched[i])
            .map(|(_, old_bp)| old_bp.clone())
            .collect();

        tracing::debug!(
            to_add_count = to_add.len(),
            to_add_lines = ?to_add.iter().map(|bp| (bp.line, bp.id)).collect::<Vec<_>>(),
            to_remove_count = to_remove.len(),
            to_remove_lines = ?to_remove.iter().map(|bp| (bp.line, bp.id)).collect::<Vec<_>>(),
            "Breakpoint diff computed"
        );

        BreakpointDiff { to_add, to_remove }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use dapper_dap_protocol::data_types::Breakpoint as DapBreakpoint;
    use dapper_dap_protocol::data_types::Seq;
    use dapper_dap_protocol::data_types::Source as DapSource;
    use dapper_dap_protocol::data_types::SourceBreakpoint;
    use dapper_dap_protocol::data_types::ThreadId;
    use dapper_dap_protocol::enums::BreakpointEventReason;
    use dapper_dap_protocol::enums::OutputCategory;
    use dapper_dap_protocol::enums::StoppedReason;
    use dapper_dap_protocol::events::BreakpointEventBody;
    use dapper_dap_protocol::events::CapabilitiesEventBody;
    use dapper_dap_protocol::events::EventKind;
    use dapper_dap_protocol::events::OutputEventBody;
    use dapper_dap_protocol::events::StoppedEventBody;
    use dapper_dap_protocol::protocol::Event;
    use dapper_dap_protocol::protocol::Request;
    use dapper_dap_protocol::protocol::Response;
    use dapper_dap_protocol::requests::ContinueArguments;
    use dapper_dap_protocol::requests::DisconnectArguments;
    use dapper_dap_protocol::requests::RequestCommand;
    use dapper_dap_protocol::requests::ReverseContinueArguments;
    use dapper_dap_protocol::requests::SetBreakpointsArguments;
    use dapper_dap_protocol::responses::ContinueResponseBody;
    use dapper_dap_protocol::responses::ResponseBody;
    use dapper_dap_protocol::responses::SetBreakpointsResponseBody;

    use super::*;

    fn test_store() -> SessionStore {
        SessionStore::at(dapper_session::get_user_temp_dir().join("tracker_test_sessions"))
    }

    fn test_tracker_with_id(session_id: SessionId) -> DebugSessionTracker {
        DebugSessionTracker::new(session_id, DapperConfig::default(), Some(test_store()))
    }

    fn test_tracker() -> DebugSessionTracker {
        test_tracker_with_id("test-session".into())
    }

    #[test]
    fn session_disconnect_follows_the_first_disconnect_until_answered() {
        let tracker = test_tracker();
        let session_disconnect = tracker.session_disconnect();
        let request = |seq: i64, command| Request {
            seq: Seq(seq),
            command,
        };
        let response = |request_seq: i64, body| Response {
            seq: Seq(100),
            request_seq: Seq(request_seq),
            success: true,
            message: None,
            body,
        };

        tracker.track_execution_request_to_backend(&request(1, RequestCommand::Threads));
        tracker.track_execution_request_to_backend(&request(
            4,
            RequestCommand::Disconnect(Some(DisconnectArguments {
                restart: Some(true),
                ..Default::default()
            })),
        ));
        assert_eq!(
            *session_disconnect.borrow(),
            SessionDisconnect::NotSent,
            "neither another request nor a restart's disconnect ends the session"
        );

        tracker.track_execution_request_to_backend(&request(2, RequestCommand::Disconnect(None)));
        tracker.track_execution_request_to_backend(&request(3, RequestCommand::Disconnect(None)));
        tracker.track_execution_response_from_backend(&response(3, ResponseBody::Disconnect));
        assert_eq!(
            *session_disconnect.borrow(),
            SessionDisconnect::Sent(Seq(2)),
            "only the answer to the first disconnect counts"
        );

        // lldb-dap's answer when it cannot detach from a core.
        let failed: Response = serde_json::from_value(serde_json::json!({
            "seq": 101,
            "type": "response",
            "request_seq": 2,
            "command": "disconnect",
            "success": false,
            "message": "elf-core does not support detaching from processes",
            "body": {"error": {"id": 1, "format": "elf-core does not support detaching from processes"}},
        }))
        .expect("lldb-dap's failed disconnect answer should parse");
        tracker.track_execution_response_from_backend(&failed);
        assert_eq!(
            *session_disconnect.borrow(),
            SessionDisconnect::Answered,
            "a failed answer answers the disconnect too"
        );
    }

    #[test]
    fn test_parse_breakpoints_with_source_in_response() {
        let tracker = test_tracker();

        let source_path = "/some/path/to/main.cpp";
        let request_seq = Seq(42);

        // Create a setBreakpoints request message
        let request = Request {
            seq: request_seq,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(source_path.to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![
                    SourceBreakpoint {
                        line: 16,
                        ..Default::default()
                    },
                    SourceBreakpoint {
                        line: 18,
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
        };

        // Track the request using the public API
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        // Construct a response with breakpoints containing source info (C++ debugger style)
        let response = Response {
            seq: 100.into(),
            request_seq,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![
                    DapBreakpoint {
                        column: Some(32),
                        id: Some(12.into()),
                        line: Some(16),
                        source: Some(DapSource {
                            name: Some("main.cpp".to_string()),
                            path: Some(source_path.to_string()),
                            ..Default::default()
                        }),
                        verified: true,
                        ..Default::default()
                    },
                    DapBreakpoint {
                        column: Some(32),
                        id: Some(13.into()),
                        line: Some(18),
                        source: Some(DapSource {
                            name: Some("main.cpp".to_string()),
                            path: Some(source_path.to_string()),
                            ..Default::default()
                        }),
                        verified: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
        };

        // Track the response using the public API
        tracker.track_message_to_client(&Message::Response(response));

        // Verify the breakpoints were stored
        let breakpoints = tracker.get_breakpoints(source_path);
        assert_eq!(breakpoints.len(), 2);
        assert_eq!(breakpoints[0].line, 16);
        assert!(breakpoints[0].verified);
        assert_eq!(breakpoints[0].id, Some(12.into()));
        assert_eq!(breakpoints[1].line, 18);
        assert!(breakpoints[1].verified);
        assert_eq!(breakpoints[1].id, Some(13.into()));
    }

    #[test]
    fn test_clear_breakpoints_with_empty_array() {
        let tracker = test_tracker();

        let source_path = "/some/path/to/main.cpp";

        // First, set some breakpoints
        let request_seq_set = Seq(42);
        let set_request = Request {
            seq: request_seq_set,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(source_path.to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![SourceBreakpoint {
                    line: 16,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        };

        // Track the set request using the public API
        tracker.track_message_from_client(&Message::Request(set_request), ClientType::Main);

        let set_response = Response {
            seq: 100.into(),
            request_seq: request_seq_set,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![DapBreakpoint {
                    id: Some(12.into()),
                    line: Some(16),
                    verified: true,
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };

        // Track the set response using the public API
        tracker.track_message_to_client(&Message::Response(set_response));

        // Verify breakpoints were set
        let breakpoints = tracker.get_breakpoints(source_path);
        assert_eq!(breakpoints.len(), 1);

        // Now clear the breakpoints with an empty array response (no source path in response)
        let request_seq_clear = Seq(43);
        let clear_request = Request {
            seq: request_seq_clear,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(source_path.to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![]),
                ..Default::default()
            }),
        };

        // Track the clear request using the public API
        tracker.track_message_from_client(&Message::Request(clear_request), ClientType::Main);

        let clear_response = Response {
            seq: 101.into(),
            request_seq: request_seq_clear,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![],
                ..Default::default()
            }),
        };

        // Track the clear response using the public API
        tracker.track_message_to_client(&Message::Response(clear_response));

        // Verify breakpoints were cleared
        let breakpoints = tracker.get_breakpoints(source_path);
        assert_eq!(breakpoints.len(), 0);
    }

    #[test]
    fn test_track_output_event() {
        let session_id: SessionId = format!(
            "test-output-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
        .into();
        let tracker = test_tracker_with_id(session_id);

        let event = Event {
            seq: 100.into(),
            event: EventKind::Output(OutputEventBody {
                category: Some(OutputCategory::Stdout),
                output: "Hello, World!\n".to_string(),
                ..Default::default()
            }),
        };

        // Track the event using the public API
        tracker.track_message_to_client(&Message::Event(event));

        // Verify the output state was updated
        match tracker.inner.lock() {
            Ok(mut inner) => {
                let output_state = &mut inner.output_state;
                assert!(output_state.has_any());
                let content = output_state.read_last_lines(10).unwrap();
                assert!(content.contains("Hello, World!"));
                // Cleanup
                output_state.cleanup();
            }
            Err(e) => {
                panic!("Intentional test failure: failed to get inner lock: {}", e);
            }
        }
    }

    #[test]
    fn test_track_multiple_output_events() {
        let session_id: SessionId = format!(
            "test-multi-output-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
        .into();
        let tracker = test_tracker_with_id(session_id);

        // Send multiple output events
        for i in 1..=5 {
            let event = Event {
                seq: Seq(100 + i),
                event: EventKind::Output(OutputEventBody {
                    category: Some(OutputCategory::Stdout),
                    output: format!("Output line {}\n", i),
                    ..Default::default()
                }),
            };
            tracker.track_message_to_client(&Message::Event(event));
        }

        // Verify all output was captured
        match tracker.inner.lock() {
            Ok(mut inner) => {
                let output_state = &mut inner.output_state;
                assert!(output_state.has_any());
                let content = output_state.read_last_lines(10).unwrap();
                assert!(content.contains("Output line 1"));
                assert!(content.contains("Output line 5"));
                // Cleanup
                output_state.cleanup();
            }
            Err(e) => {
                panic!("Intentional test failure: failed to get inner lock: {}", e);
            }
        }
    }

    #[test]
    fn test_response_context_flushes_output_to_disk_before_advertising_path() {
        let session_id: SessionId = format!(
            "test-ctx-flush-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
        .into();
        let tracker = test_tracker_with_id(session_id);

        for i in 1..=3 {
            let event = Event {
                seq: Seq(200 + i),
                event: EventKind::Output(OutputEventBody {
                    category: Some(OutputCategory::Stdout),
                    output: format!("Flushed line {i}\n"),
                    ..Default::default()
                }),
            };
            tracker.track_message_to_client(&Message::Event(event));
        }

        let ctx = tracker.response_context().expect("context enabled");
        assert_eq!(ctx.output.total_count, 3);
        let history_path = ctx
            .output_history_file
            .expect("response_context should advertise flushed output history file");
        let on_disk = std::fs::read_to_string(&history_path).expect("history file readable");
        for i in 1..=3 {
            assert!(
                on_disk.contains(&format!("Flushed line {i}")),
                "output must already be flushed on disk when response_context returns: {on_disk}"
            );
        }

        tracker.inner.lock().unwrap().output_state.cleanup();
    }

    #[test]
    fn test_track_typed_set_breakpoints_request_and_response() {
        let tracker = test_tracker();

        let request_seq = Seq(50);
        let request = Request {
            seq: request_seq,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some("/test.rs".to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![SourceBreakpoint {
                    line: 10,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let response = Response {
            seq: 200.into(),
            request_seq,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![DapBreakpoint {
                    id: Some(1.into()),
                    verified: true,
                    line: Some(10),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Response(response));

        let breakpoints = tracker.get_breakpoints("/test.rs");
        assert_eq!(breakpoints.len(), 1);
        assert_eq!(breakpoints[0].line, 10);
        assert!(breakpoints[0].verified);
        assert_eq!(breakpoints[0].id, Some(1.into()));
    }

    #[test]
    fn test_track_typed_launch_request() {
        use dapper_dap_protocol::requests::LaunchRequestArguments;

        let tracker = test_tracker();

        let request = Request {
            seq: Seq(1),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(request.clone()), ClientType::Main);
        tracker.track_execution_request_to_backend(&request);

        let execution_state = tracker.get_execution_state();
        assert!(execution_state.is_all_running());

        match tracker.inner.lock() {
            Ok(inner) => {
                assert_eq!(inner.request_type, Some(RequestType::Launch));
            }
            Err(e) => {
                panic!("Intentional test failure: failed to get inner lock: {}", e);
            }
        }
    }

    #[test]
    fn test_track_typed_continue_and_stopped() {
        let tracker = test_tracker();

        let initial_stop = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Event(initial_stop));
        assert!(tracker.is_stopped());

        let continue_request = Request {
            seq: Seq(10),
            command: RequestCommand::Continue(ContinueArguments {
                thread_id: ThreadId(1),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(
            &Message::Request(continue_request.clone()),
            ClientType::Main,
        );
        tracker.track_execution_request_to_backend(&continue_request);

        let continue_response = Response {
            seq: 200.into(),
            request_seq: Seq(10),
            success: true,
            message: None,
            body: ResponseBody::Continue(ContinueResponseBody {
                all_threads_continued: Some(true),
                ..Default::default()
            }),
        };
        tracker.track_execution_response_from_backend(&continue_response);
        tracker.track_message_to_client(&Message::Response(continue_response));
        assert!(!tracker.is_stopped());

        let second_stop = Event {
            seq: 101.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Step,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Event(second_stop));
        assert!(tracker.is_stopped());
    }

    #[test]
    fn test_track_breakpoints_without_line_in_response() {
        let tracker = test_tracker();
        let source_path = "/some/path/to/main.php";
        let request_seq = Seq(42);

        let request = Request {
            seq: request_seq,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(source_path.to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![
                    SourceBreakpoint {
                        line: 10,
                        ..Default::default()
                    },
                    SourceBreakpoint {
                        line: 20,
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let response = Response {
            seq: 100.into(),
            request_seq,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![
                    DapBreakpoint {
                        id: Some(1.into()),
                        verified: true,
                        line: None,
                        ..Default::default()
                    },
                    DapBreakpoint {
                        id: Some(2.into()),
                        verified: true,
                        line: None,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Response(response));

        let breakpoints = tracker.get_breakpoints(source_path);
        assert_eq!(breakpoints.len(), 2);
        assert_eq!(breakpoints[0].line, 10);
        assert!(breakpoints[0].verified);
        assert_eq!(breakpoints[0].id, Some(1.into()));
        assert_eq!(breakpoints[1].line, 20);
        assert!(breakpoints[1].verified);
        assert_eq!(breakpoints[1].id, Some(2.into()));
    }

    #[test]
    fn test_track_breakpoints_partial_line_in_response() {
        let tracker = test_tracker();
        let source_path = "/some/path/to/main.php";
        let request_seq = Seq(42);

        let request = Request {
            seq: request_seq,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(source_path.to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![
                    SourceBreakpoint {
                        line: 10,
                        ..Default::default()
                    },
                    SourceBreakpoint {
                        line: 20,
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let response = Response {
            seq: 100.into(),
            request_seq,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![
                    DapBreakpoint {
                        id: Some(1.into()),
                        verified: true,
                        line: Some(10),
                        ..Default::default()
                    },
                    DapBreakpoint {
                        id: Some(2.into()),
                        verified: true,
                        line: None,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Response(response));

        let breakpoints = tracker.get_breakpoints(source_path);
        assert_eq!(breakpoints.len(), 2);
        assert_eq!(breakpoints[0].line, 10);
        assert_eq!(breakpoints[1].line, 20);
    }

    #[test]
    fn test_track_breakpoints_with_source_missing_line() {
        let tracker = test_tracker();
        let source_path = "/some/path/to/main.php";

        let requested_specs = vec![
            SourceBreakpoint {
                line: 30,
                condition: Some("x > 5".to_string()),
                ..Default::default()
            },
            SourceBreakpoint {
                line: 40,
                ..Default::default()
            },
        ];

        let response_breakpoints = vec![
            DapBreakpoint {
                id: Some(5.into()),
                verified: true,
                line: None,
                ..Default::default()
            },
            DapBreakpoint {
                id: Some(6.into()),
                verified: true,
                line: None,
                ..Default::default()
            },
        ];

        let resolved =
            breakpoint_state::breakpoints_with_fallback(&response_breakpoints, &requested_specs);

        let diff = tracker.track_breakpoints_with_source(source_path, None, resolved);
        assert_eq!(diff.to_add.len(), 2);
        assert_eq!(diff.to_remove.len(), 0);

        let breakpoints = tracker.get_breakpoints(source_path);
        assert_eq!(breakpoints.len(), 2);
        assert_eq!(breakpoints[0].line, 30);
        assert_eq!(breakpoints[0].condition, Some("x > 5".to_string()));
        assert_eq!(breakpoints[1].line, 40);
    }

    #[test]
    fn test_track_breakpoint_changed_event() {
        let tracker = test_tracker();
        let source_path = "/some/path/to/main.cpp";
        let request_seq = Seq(42);

        let request = Request {
            seq: request_seq,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(source_path.to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![SourceBreakpoint {
                    line: 10,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let response = Response {
            seq: 100.into(),
            request_seq,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![DapBreakpoint {
                    id: Some(1.into()),
                    verified: false,
                    line: Some(10),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Response(response));

        let bps = tracker.get_breakpoints(source_path);
        assert_eq!(bps.len(), 1);
        assert!(!bps[0].verified);

        let bp_event = Event {
            seq: 200.into(),
            event: EventKind::Breakpoint(BreakpointEventBody {
                reason: BreakpointEventReason::Changed,
                breakpoint: DapBreakpoint {
                    id: Some(1.into()),
                    verified: true,
                    line: Some(12),
                    ..Default::default()
                },
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Event(bp_event));

        let bps = tracker.get_breakpoints(source_path);
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 12);
        assert!(bps[0].verified);
    }

    #[test]
    fn test_deferred_breakpoint_resolution() {
        let tracker = test_tracker();
        let source_path = "/some/path/to/main.php";
        let request_seq = Seq(42);

        let request = Request {
            seq: request_seq,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(source_path.to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![SourceBreakpoint {
                    line: 10,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let response = Response {
            seq: 100.into(),
            request_seq,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![DapBreakpoint {
                    id: Some(1.into()),
                    verified: true,
                    line: None,
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Response(response));

        let bps = tracker.get_breakpoints(source_path);
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 10, "should fall back to requested line");

        let bp_event = Event {
            seq: 200.into(),
            event: EventKind::Breakpoint(BreakpointEventBody {
                reason: BreakpointEventReason::Changed,
                breakpoint: DapBreakpoint {
                    id: Some(1.into()),
                    verified: true,
                    line: Some(12),
                    ..Default::default()
                },
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Event(bp_event));

        let bps = tracker.get_breakpoints(source_path);
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 12, "should update to resolved line");
        assert!(bps[0].verified);
    }

    #[test]
    fn test_deferred_resolution_updates_context_lines() {
        let tracker = test_tracker();
        let source_path = "/some/path/to/main.php";
        let request_seq = Seq(42);

        let request = Request {
            seq: request_seq,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(source_path.to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![
                    SourceBreakpoint {
                        line: 10,
                        ..Default::default()
                    },
                    SourceBreakpoint {
                        line: 30,
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let response = Response {
            seq: 100.into(),
            request_seq,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![
                    DapBreakpoint {
                        id: Some(1.into()),
                        verified: true,
                        line: None,
                        ..Default::default()
                    },
                    DapBreakpoint {
                        id: Some(2.into()),
                        verified: true,
                        line: None,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Response(response));

        let bps = tracker.get_breakpoints(source_path);
        assert_eq!(bps[0].line, 10);
        assert_eq!(bps[1].line, 30);

        let bp_event_1 = Event {
            seq: 200.into(),
            event: EventKind::Breakpoint(BreakpointEventBody {
                reason: BreakpointEventReason::Changed,
                breakpoint: DapBreakpoint {
                    id: Some(1.into()),
                    verified: true,
                    line: Some(12),
                    ..Default::default()
                },
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Event(bp_event_1));

        let bp_event_2 = Event {
            seq: 201.into(),
            event: EventKind::Breakpoint(BreakpointEventBody {
                reason: BreakpointEventReason::Changed,
                breakpoint: DapBreakpoint {
                    id: Some(2.into()),
                    verified: true,
                    line: Some(32),
                    ..Default::default()
                },
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Event(bp_event_2));

        let bps = tracker.get_breakpoints(source_path);
        assert_eq!(bps.len(), 2);
        assert_eq!(
            bps[0].line, 12,
            "first breakpoint should be at resolved line"
        );
        assert_eq!(
            bps[1].line, 32,
            "second breakpoint should be at resolved line"
        );
    }

    #[test]
    fn test_breakpoint_event_moves_source_path() {
        let tracker = test_tracker();
        let original_path = "/some/path/to/main.php";
        let resolved_path = "/canonical/path/to/main.php";
        let request_seq = Seq(42);

        let request = Request {
            seq: request_seq,
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(original_path.to_string()),
                    ..Default::default()
                },
                breakpoints: Some(vec![SourceBreakpoint {
                    line: 10,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let response = Response {
            seq: 100.into(),
            request_seq,
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![DapBreakpoint {
                    id: Some(1.into()),
                    verified: true,
                    line: Some(10),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Response(response));

        assert_eq!(tracker.get_breakpoints(original_path).len(), 1);

        let bp_event = Event {
            seq: 200.into(),
            event: EventKind::Breakpoint(BreakpointEventBody {
                reason: BreakpointEventReason::Changed,
                breakpoint: DapBreakpoint {
                    id: Some(1.into()),
                    verified: true,
                    line: Some(12),
                    source: Some(DapSource {
                        path: Some(resolved_path.to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Event(bp_event));

        assert!(tracker.get_breakpoints(original_path).is_empty());
        let bps = tracker.get_breakpoints(resolved_path);
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 12);
        assert_eq!(bps[0].id, Some(1.into()));
    }

    #[test]
    fn test_track_breakpoints_with_source_follows_a_resolution_back_to_the_requested_path() {
        let tracker = test_tracker();
        let breakpoint = |line| BreakpointInfo {
            line,
            verified: true,
            id: Some(line.into()),
            ..Default::default()
        };
        tracker.track_breakpoints_with_source(
            "/requested.py",
            Some("/resolved.py"),
            vec![breakpoint(10)],
        );

        let diff = tracker.track_breakpoints_with_source(
            "/requested.py",
            Some("/requested.py"),
            vec![breakpoint(20)],
        );

        assert_eq!(diff.to_remove[0].line, 10, "the old entry is diffed away");
        assert_eq!(tracker.get_breakpoints("/requested.py")[0].line, 20);
        assert!(tracker.get_breakpoints("/resolved.py").is_empty());
    }

    #[test]
    fn test_track_breakpoints_with_source_keeps_the_resolution_when_the_response_has_no_source() {
        let tracker = test_tracker();
        let breakpoint = |line| BreakpointInfo {
            line,
            verified: true,
            ..Default::default()
        };
        tracker.track_breakpoints_with_source(
            "/requested.py",
            Some("/resolved.py"),
            vec![breakpoint(10)],
        );

        tracker.track_breakpoints_with_source("/requested.py", None, vec![breakpoint(20)]);

        assert_eq!(tracker.get_breakpoints("/resolved.py")[0].line, 20);
        assert_eq!(tracker.get_breakpoints("/requested.py")[0].line, 20);
    }

    #[test]
    fn test_track_breakpoints_with_source_alias_fallback() {
        let tracker = test_tracker();
        let original_path = "/home/user/main.py";
        let resolved_path = "/canonical/main.py";

        let breakpoints = vec![BreakpointInfo {
            line: 10,
            verified: true,
            id: Some(1.into()),
            condition: None,
            log_message: None,
            ..Default::default()
        }];

        tracker.track_breakpoints_with_source(original_path, Some(resolved_path), breakpoints);

        let bps_by_resolved = tracker.get_breakpoints(resolved_path);
        assert_eq!(bps_by_resolved.len(), 1);
        assert_eq!(bps_by_resolved[0].line, 10);

        let bps_by_original = tracker.get_breakpoints(original_path);
        assert_eq!(
            bps_by_original.len(),
            1,
            "alias fallback should find breakpoints via original path"
        );
        assert_eq!(bps_by_original[0].line, 10);
    }

    fn breakpoint_at(line: i64, condition: Option<&str>) -> BreakpointInfo {
        BreakpointInfo {
            line,
            verified: true,
            condition: condition.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn test_compute_breakpoint_diff_replaces_changed_breakpoint_on_same_line() {
        let old = vec![breakpoint_at(10, None)];
        let new = vec![breakpoint_at(10, Some("x > 1"))];

        let diff = DebugSessionTracker::compute_breakpoint_diff(&old, &new);
        assert_eq!(diff.to_remove, old);
        assert_eq!(diff.to_add, new);
    }

    #[test]
    fn test_compute_breakpoint_diff_removes_dropped_line() {
        let old = vec![breakpoint_at(10, None), breakpoint_at(20, None)];
        let new = vec![breakpoint_at(10, None)];

        let diff = DebugSessionTracker::compute_breakpoint_diff(&old, &new);
        assert!(
            diff.to_add.is_empty(),
            "dropping a line adds nothing: {:?}",
            diff.to_add
        );
        assert_eq!(diff.to_remove, vec![breakpoint_at(20, None)]);
    }

    #[test]
    fn test_compute_breakpoint_diff_ignores_unchanged_breakpoints() {
        let breakpoints = vec![breakpoint_at(10, None), breakpoint_at(20, Some("x > 1"))];

        let diff = DebugSessionTracker::compute_breakpoint_diff(&breakpoints, &breakpoints);
        assert!(
            diff.to_add.is_empty() && diff.to_remove.is_empty(),
            "identical breakpoints must produce no events: {diff:?}"
        );
    }

    /// Drive a synthetic Initialize response through the tracker and return the
    /// `supports_step_back` value the tracker captured.
    fn capture_step_back_after_initialize(caps: Option<Capabilities>) -> Option<Option<bool>> {
        let tracker = test_tracker();
        let response = Response {
            seq: 1.into(),
            request_seq: 1.into(),
            success: true,
            message: None,
            body: ResponseBody::Initialize(caps),
        };
        tracker.track_message_to_client(&Message::Response(response));
        tracker.adapter_capabilities().map(|c| c.supports_step_back)
    }

    #[test]
    fn captures_supports_step_back_true() {
        let caps = Capabilities {
            supports_step_back: Some(true),
            ..Default::default()
        };
        assert_eq!(
            capture_step_back_after_initialize(Some(caps)),
            Some(Some(true)),
        );
    }

    #[test]
    fn captures_supports_step_back_false() {
        let caps = Capabilities {
            supports_step_back: Some(false),
            ..Default::default()
        };
        assert_eq!(
            capture_step_back_after_initialize(Some(caps)),
            Some(Some(false)),
        );
    }

    #[test]
    fn captures_supports_step_back_absent() {
        // Field omitted: tracker stores Capabilities but the option is None.
        assert_eq!(
            capture_step_back_after_initialize(Some(Capabilities::default())),
            Some(None),
        );
    }

    #[test]
    fn capabilities_none_when_initialize_body_is_none() {
        // Adapter responded to initialize without a body; tracker stores None,
        // so adapter_capabilities() returns None. Mirrors the `Initialize(caps)`
        // arm in `DebugSessionTracker::track_message_metadata_to_client`, which clones
        // the Option<Capabilities> verbatim.
        assert_eq!(capture_step_back_after_initialize(None), None);
    }

    #[test]
    fn capabilities_none_when_initialize_never_received() {
        let tracker = test_tracker();
        assert!(tracker.adapter_capabilities().is_none());
    }

    #[test]
    fn stop_request_feeds_the_policy_from_tracked_session_state() {
        use dapper_dap_protocol::requests::AttachRequestArguments;
        use dapper_dap_protocol::requests::DisconnectArguments;

        let tracker = test_tracker();
        let initialize = Response {
            seq: 1.into(),
            request_seq: 1.into(),
            success: true,
            message: None,
            body: ResponseBody::Initialize(Some(Capabilities {
                support_terminate_debuggee: Some(true),
                ..Default::default()
            })),
        };
        tracker.track_message_to_client(&Message::Response(initialize));

        let attach = Request {
            seq: Seq(2),
            command: RequestCommand::Attach(AttachRequestArguments {
                extra: [("type".to_string(), serde_json::json!("pwa-extensionHost"))]
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(attach), ClientType::Main);

        assert_eq!(
            tracker.stop_request(),
            RequestCommand::Disconnect(Some(DisconnectArguments {
                terminate_debuggee: Some(true),
                ..Default::default()
            })),
            "stopping an extension host session should terminate the host"
        );
    }

    #[test]
    fn does_not_capture_capabilities_when_initialize_failed() {
        // The tracker's `track_message_metadata_to_client` only stores capabilities for
        // successful Initialize responses. Lock that in so a future change to
        // the success-gating doesn't silently let a half-initialized session
        // pass the reverse-debugging gate downstream.
        let tracker = test_tracker();
        let response = Response {
            seq: 1.into(),
            request_seq: 1.into(),
            success: false,
            message: Some("init failed".into()),
            body: ResponseBody::Initialize(Some(Capabilities {
                supports_step_back: Some(true),
                ..Default::default()
            })),
        };
        tracker.track_message_to_client(&Message::Response(response));
        assert!(tracker.adapter_capabilities().is_none());
    }

    #[test]
    fn capabilities_event_overlays_and_preserves_baseline() {
        let tracker = test_tracker();

        // Baseline from `initialize`: single-thread supported, stepBack unset.
        let init = Response {
            seq: 1.into(),
            request_seq: 1.into(),
            success: true,
            message: None,
            body: ResponseBody::Initialize(Some(Capabilities {
                supports_single_thread_execution_requests: Some(true),
                ..Default::default()
            })),
        };
        tracker.track_message_to_client(&Message::Response(init));

        // A later `capabilities` event advertises stepBack (a partial delta).
        let event = Event {
            seq: 2.into(),
            event: EventKind::Capabilities(CapabilitiesEventBody {
                capabilities: Capabilities {
                    supports_step_back: Some(true),
                    ..Default::default()
                },
                ..Default::default()
            }),
        };
        tracker.track_message_to_client(&Message::Event(event));

        let caps = tracker
            .adapter_capabilities()
            .expect("capabilities should be present after initialize");
        assert_eq!(
            caps.supports_step_back,
            Some(true),
            "the capabilities event should advertise stepBack post-initialize"
        );
        assert_eq!(
            caps.supports_single_thread_execution_requests,
            Some(true),
            "the initialize baseline must survive the capabilities merge"
        );
    }

    #[test]
    fn capabilities_event_enables_single_thread_reverse_continue() {
        let tracker = test_tracker();
        tracker.track_message_to_client(&Message::Response(Response {
            seq: 1.into(),
            request_seq: 1.into(),
            success: true,
            message: None,
            body: ResponseBody::Initialize(Some(Capabilities::default())),
        }));
        tracker.track_message_to_client(&Message::Event(Event {
            seq: 2.into(),
            event: EventKind::Capabilities(CapabilitiesEventBody {
                capabilities: Capabilities {
                    supports_single_thread_execution_requests: Some(true),
                    ..Default::default()
                },
                ..Default::default()
            }),
        }));
        tracker.track_message_to_client(&Message::Event(Event {
            seq: 3.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        }));
        tracker.track_execution_request_to_backend(&Request {
            seq: Seq(10),
            command: RequestCommand::ReverseContinue(ReverseContinueArguments {
                thread_id: ThreadId(1),
                single_thread: Some(true),
                ..Default::default()
            }),
        });
        tracker.track_message_to_client(&Message::Response(Response {
            seq: 4.into(),
            request_seq: Seq(10),
            success: true,
            message: None,
            body: ResponseBody::ReverseContinue,
        }));

        let state = tracker.get_execution_state();
        assert!(!state.is_thread_stopped(ThreadId(1)));
        assert!(
            state.is_thread_stopped(ThreadId(2)),
            "a single-thread reverseContinue must leave the other threads stopped"
        );
    }

    fn make_set_exception_breakpoints_request(seq: Seq, filters: Vec<&str>) -> Request {
        use dapper_dap_protocol::requests::SetExceptionBreakpointsArguments;
        Request {
            seq,
            command: RequestCommand::SetExceptionBreakpoints(SetExceptionBreakpointsArguments {
                filters: filters.into_iter().map(String::from).collect(),
                ..Default::default()
            }),
        }
    }

    fn make_set_exception_breakpoints_response(
        seq: Seq,
        request_seq: Seq,
        success: bool,
    ) -> Response {
        Response {
            seq,
            request_seq,
            success,
            message: if success {
                None
            } else {
                Some("rejected".into())
            },
            body: ResponseBody::SetExceptionBreakpoints(None),
        }
    }

    #[test]
    fn test_track_set_exception_breakpoints_request_response() {
        // IDE-driven round-trip: request → success response → installed
        // matches the request entries, sorted by filter id.
        let tracker = test_tracker();
        let request = make_set_exception_breakpoints_request(Seq(7), vec!["uncaught", "raised"]);
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let response = make_set_exception_breakpoints_response(20.into(), Seq(7), true);
        tracker.track_message_to_client(&Message::Response(response));

        let installed = tracker.get_installed_exception_filters();
        let ids: Vec<&str> = installed.iter().map(|e| e.filter.as_str()).collect();
        assert_eq!(ids, vec!["raised", "uncaught"]);
    }

    #[test]
    fn test_secondary_client_request_not_tracked_in_pending() {
        // Secondary clients (control-plane MCP/CLI) shouldn't add pending
        // entries via `track_message_from_client` because their responses
        // don't reach `track_message_metadata_to_client`. They use the explicit
        // `update_exception_filters` setter instead.
        let tracker = test_tracker();
        let request = make_set_exception_breakpoints_request(Seq(7), vec!["uncaught"]);
        tracker.track_message_from_client(&Message::Request(request), ClientType::Secondary);

        // A subsequent successful response should NOT commit anything,
        // because no pending entry was recorded.
        let response = make_set_exception_breakpoints_response(20.into(), Seq(7), true);
        tracker.track_message_to_client(&Message::Response(response));

        assert!(tracker.get_installed_exception_filters().is_empty());
    }

    #[test]
    fn test_explicit_update_exception_filters_replaces() {
        // Control-plane setter path: explicit replace bypasses the
        // pending-request bookkeeping and updates `installed` directly.
        let tracker = test_tracker();
        tracker.update_exception_filters(vec![
            ExceptionFilterEntry {
                filter: "uncaught".to_string(),
                condition: None,
            },
            ExceptionFilterEntry {
                filter: "raised".to_string(),
                condition: Some("x>5".to_string()),
            },
        ]);
        let installed = tracker.get_installed_exception_filters();
        let ids: Vec<&str> = installed.iter().map(|e| e.filter.as_str()).collect();
        assert_eq!(ids, vec!["raised", "uncaught"]);
        assert_eq!(installed[0].condition.as_deref(), Some("x>5"));
    }

    #[test]
    fn test_failed_response_pops_pending_without_replacing() {
        // Pending entry recorded → failure response arrives → installed
        // unchanged, pending cleared.
        let tracker = test_tracker();
        // Pre-seed installed with a value via the explicit setter so we
        // can verify it's *not* replaced by the failed response.
        tracker.update_exception_filters(vec![ExceptionFilterEntry {
            filter: "old".to_string(),
            condition: None,
        }]);

        let request = make_set_exception_breakpoints_request(Seq(7), vec!["new"]);
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let response = make_set_exception_breakpoints_response(20.into(), Seq(7), false);
        tracker.track_message_to_client(&Message::Response(response));

        let installed = tracker.get_installed_exception_filters();
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].filter, "old");
    }

    #[test]
    fn test_response_context_includes_exception_filters() {
        let tracker = test_tracker();
        tracker.update_exception_filters(vec![ExceptionFilterEntry {
            filter: "uncaught".to_string(),
            condition: None,
        }]);

        let ctx = tracker
            .response_context()
            .expect("response_context should be Some");
        assert_eq!(ctx.installed_exception_filters.len(), 1);
        assert_eq!(ctx.installed_exception_filters[0].filter, "uncaught");
    }

    #[test]
    fn test_response_context_hides_other_scopes_before_session_file_exists() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let store_dir =
            dapper_session::get_user_temp_dir().join(format!("tracker_scope_test_{unique}"));
        let store = SessionStore::at(store_dir.clone());
        let tracker = DebugSessionTracker::new(
            format!("mine-{unique}").into(),
            DapperConfig::default(),
            Some(store.clone()),
        );
        tracker.register_control_plane(None, Some("mine".into()));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let foreign = SessionInfo::generate(
            format!("foreign-{unique}").into(),
            Port::try_new(listener.local_addr().unwrap().port()),
            Some("other".into()),
            None,
            None,
        );
        store.save(&foreign).unwrap();

        let other_sessions = tracker
            .response_context()
            .expect("response_context should be Some")
            .other_sessions;
        std::fs::remove_dir_all(&store_dir).unwrap();
        assert!(
            other_sessions.is_empty(),
            "a session from another scope leaked into the footer: {other_sessions:?}"
        );
    }

    #[test]
    fn test_parent_session_id_threaded_into_finalized_session_info() {
        use dapper_dap_protocol::requests::LaunchRequestArguments;
        use dapper_session::Port;

        // `try_finalize_session` produces the `SessionInfo` only once both the
        // control-plane port and a launch/attach request are seen. Drive both,
        // return the finalized info, and clean up the written session file.
        fn finalize(tracker: &DebugSessionTracker) -> SessionInfo {
            tracker.track_message_from_client(
                &Message::Request(Request {
                    seq: Seq(1),
                    command: RequestCommand::Launch(LaunchRequestArguments::default()),
                }),
                ClientType::Main,
            );
            tracker.register_control_plane(Port::try_new(12345), Some("test-scope".into()));
            let info = tracker
                .get_session_info()
                .expect("session should be finalized");
            let _ = test_store().delete(&info);
            info
        }

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        // Child proxy: the parent id threads all the way into the SessionInfo.
        let child = test_tracker_with_id(format!("child-{unique}").into())
            .with_parent_session_id(Some("the-parent".into()));
        assert_eq!(
            finalize(&child).parent_session_id,
            Some("the-parent".into()),
            "child tracker must stamp parent_session_id into the finalized SessionInfo"
        );

        // Root proxy: no parent id is recorded.
        let root = test_tracker_with_id(format!("root-{unique}").into());
        let root_info = finalize(&root);
        assert_eq!(
            root_info.parent_session_id, None,
            "root tracker must leave parent_session_id unset"
        );

        // A launch without `type` (fdb's LLDB launches) is named after the
        // adapter the proxy spawned.
        let spawned = test_tracker_with_id(format!("spawned-{unique}").into())
            .with_adapter(Some("lldb-dap".to_owned()));
        assert_eq!(
            finalize(&spawned).session_type.as_deref(),
            Some("lldb-dap"),
            "an untyped launch must take the spawned adapter's name as its debugger"
        );
        assert_eq!(
            root_info.session_type, None,
            "with no type and no spawned adapter the debugger stays unnamed"
        );
    }

    #[test]
    fn test_track_set_breakpoints_falls_back_to_lines_and_skips_empty_source_path() {
        let tracker = test_tracker();

        let empty_req = Request {
            seq: Seq(40),
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some(String::new()),
                    ..Default::default()
                },
                breakpoints: Some(vec![SourceBreakpoint {
                    line: 5,
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(empty_req), ClientType::Main);
        tracker.track_message_to_client(&Message::Response(Response {
            seq: Seq(100),
            request_seq: Seq(40),
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![DapBreakpoint {
                    id: Some(1.into()),
                    verified: true,
                    line: Some(5),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        }));
        assert!(tracker.get_breakpoints("").is_empty());

        let lines_req = Request {
            seq: Seq(41),
            command: RequestCommand::SetBreakpoints(SetBreakpointsArguments {
                source: DapSource {
                    path: Some("/legacy.rs".to_owned()),
                    ..Default::default()
                },
                breakpoints: None,
                lines: Some(vec![10, 20]),
                ..Default::default()
            }),
        };
        tracker.track_message_from_client(&Message::Request(lines_req), ClientType::Main);
        tracker.track_message_to_client(&Message::Response(Response {
            seq: Seq(101),
            request_seq: Seq(41),
            success: true,
            message: None,
            body: ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                breakpoints: vec![
                    DapBreakpoint {
                        id: Some(2.into()),
                        verified: true,
                        line: None,
                        ..Default::default()
                    },
                    DapBreakpoint {
                        id: Some(3.into()),
                        verified: true,
                        line: None,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
        }));

        let bps = tracker.get_breakpoints("/legacy.rs");
        assert_eq!(bps.len(), 2);
        assert_eq!(bps[0].line, 10);
        assert_eq!(bps[1].line, 20);
    }

    #[test]
    fn test_compute_breakpoint_diff_multiple_breakpoints_on_same_line() {
        let bp = |line: i64, col: Option<i64>, id: i64, cond: Option<&str>| BreakpointInfo {
            line,
            column: col,
            id: Some(id.into()),
            verified: true,
            condition: cond.map(str::to_owned),
            ..Default::default()
        };

        let col5 = bp(10, Some(5), 1, None);
        let col15 = bp(10, Some(15), 2, None);
        let col15_cond = bp(10, Some(15), 2, Some("x > 0"));

        let diff = DebugSessionTracker::compute_breakpoint_diff(
            &[col5.clone(), col15.clone()],
            &[col15.clone(), col5.clone()],
        );
        assert!(diff.to_add.is_empty() && diff.to_remove.is_empty());

        let diff = DebugSessionTracker::compute_breakpoint_diff(
            &[col5.clone(), col15.clone()],
            std::slice::from_ref(&col5),
        );
        assert!(diff.to_add.is_empty());
        assert_eq!(diff.to_remove, vec![col15.clone()]);

        let diff = DebugSessionTracker::compute_breakpoint_diff(
            std::slice::from_ref(&col5),
            &[col5.clone(), col15.clone()],
        );
        assert_eq!(diff.to_add, vec![col15.clone()]);
        assert!(diff.to_remove.is_empty());

        let diff = DebugSessionTracker::compute_breakpoint_diff(
            &[col5.clone(), col15.clone()],
            &[col5.clone(), col15_cond.clone()],
        );
        assert_eq!(diff.to_remove, vec![col15]);
        assert_eq!(diff.to_add, vec![col15_cond]);

        let moved = bp(12, Some(5), 1, None);
        let newcomer = bp(10, Some(5), 3, None);
        let diff = DebugSessionTracker::compute_breakpoint_diff(
            std::slice::from_ref(&col5),
            &[newcomer.clone(), moved.clone()],
        );
        assert_eq!(diff.to_remove, vec![col5]);
        assert_eq!(diff.to_add, vec![newcomer, moved]);
    }

    #[test]
    fn test_track_breakpoints_with_source_diffs_against_resolved_path() {
        let tracker = test_tracker();
        let bp10 = breakpoint_at(10, None);
        let bp20 = breakpoint_at(20, None);

        tracker.track_breakpoints_with_source("/real/main.rs", None, vec![bp10.clone()]);

        let diff = tracker.track_breakpoints_with_source(
            "/symlink/main.rs",
            Some("/real/main.rs"),
            vec![bp10.clone(), bp20.clone()],
        );
        assert_eq!(diff.to_add, vec![bp20.clone()]);
        assert!(diff.to_remove.is_empty());

        let diff2 = tracker.track_breakpoints_with_source(
            "/other_link/main.rs",
            Some("/real/main.rs"),
            vec![bp20.clone()],
        );
        assert!(diff2.to_add.is_empty());
        assert_eq!(diff2.to_remove, vec![bp10.clone()]);

        // Do not follow an alias chained off `resolved_source_path`: `/a -> /b`
        // leaves `/b` untouched when `/c` later resolves to `/a`.
        let chained = test_tracker();
        chained.track_breakpoints_with_source("/a", Some("/b"), vec![bp10.clone()]);
        let diff_new = chained.track_breakpoints_with_source("/c", Some("/a"), vec![bp20.clone()]);
        assert_eq!(diff_new.to_add, vec![bp20]);
        assert!(
            diff_new.to_remove.is_empty(),
            "must not emit removal for /b's breakpoint when writing /a"
        );
        assert_eq!(chained.get_breakpoints("/b"), vec![bp10]);
    }

    #[test]
    fn test_failed_unknown_set_exception_breakpoints_response_pops_pending() {
        use dapper_dap_protocol::responses::UnknownResponseBody;

        let tracker = test_tracker();
        tracker.update_exception_filters(vec![ExceptionFilterEntry {
            filter: "old".to_owned(),
            condition: None,
        }]);

        let request = make_set_exception_breakpoints_request(Seq(7), vec!["new"]);
        tracker.track_message_from_client(&Message::Request(request), ClientType::Main);

        let failed_unknown = Response {
            seq: Seq(20),
            request_seq: Seq(7),
            success: false,
            message: Some("dropped oversized".to_owned()),
            body: ResponseBody::Unknown(UnknownResponseBody {
                command: "setExceptionBreakpoints".to_owned(),
                body: None,
                extra: Default::default(),
            }),
        };
        tracker.track_message_to_client(&Message::Response(failed_unknown));

        let installed = tracker.get_installed_exception_filters();
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].filter, "old");

        let late_success = make_set_exception_breakpoints_response(Seq(21), Seq(7), true);
        tracker.track_message_to_client(&Message::Response(late_success));
        let installed = tracker.get_installed_exception_filters();
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].filter, "old");
    }

    #[test]
    fn test_launch_and_attach_preserve_no_debug_and_restart_in_debugger_args() {
        use dapper_dap_protocol::requests::AttachRequestArguments;
        use dapper_dap_protocol::requests::LaunchRequestArguments;

        let tracker = test_tracker();
        let launch = Request {
            seq: Seq(1),
            command: RequestCommand::Launch(LaunchRequestArguments {
                no_debug: Some(true),
                restart: Some(serde_json::json!({"generation": 1})),
                extra: [("type".to_owned(), serde_json::json!("python"))]
                    .into_iter()
                    .collect(),
            }),
        };
        tracker.track_message_from_client(&Message::Request(launch), ClientType::Main);

        let launch_args = tracker
            .inner
            .lock()
            .unwrap()
            .debugger_args
            .clone()
            .expect("launch should record debugger_args");
        assert_eq!(launch_args.get("noDebug"), Some(&serde_json::json!(true)));
        assert_eq!(
            launch_args.get("__restart"),
            Some(&serde_json::json!({"generation": 1}))
        );
        assert_eq!(launch_args.get("type"), Some(&serde_json::json!("python")));

        let attach = Request {
            seq: Seq(2),
            command: RequestCommand::Attach(AttachRequestArguments {
                restart: Some(serde_json::json!(true)),
                extra: [("pid".to_owned(), serde_json::json!(42))]
                    .into_iter()
                    .collect(),
            }),
        };
        tracker.track_message_from_client(&Message::Request(attach), ClientType::Main);

        let attach_args = tracker
            .inner
            .lock()
            .unwrap()
            .debugger_args
            .clone()
            .expect("attach should record debugger_args");
        assert_eq!(attach_args.get("__restart"), Some(&serde_json::json!(true)));
        assert_eq!(attach_args.get("pid"), Some(&serde_json::json!(42)));
    }
}
