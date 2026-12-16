// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::sync::RwLockReadGuard;
use std::sync::RwLockWriteGuard;
use std::time::Instant;

use anyhow::Context as _;
use base64::Engine as _;
use dapper_config::DapperConfig;
use dapper_config::OutputFormat;
use dapper_control_api::CallInfo;
use dapper_control_api::ControlPlaneResult;
use dapper_control_api::DapperControlPlane;
use dapper_control_api::DapperControlPlaneClient;
use dapper_control_api::DeniedByAccessPolicy;
use dapper_control_api::RejectedByDebugger;
use dapper_control_api::RenderedResponse;
use dapper_control_api::is_session_mismatch;
use dapper_control_api::is_transport_disconnect;
use dapper_control_api::render;
use dapper_control_api::resolve_unique_session;
use dapper_dap_protocol::data_types::SourceBreakpoint;
use dapper_dap_protocol::enums::EvaluateContext;
use dapper_dap_protocol::requests::ReadMemoryArguments;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_dap_protocol::requests::WriteMemoryArguments;
use dapper_dap_protocol::responses::ResponseBody;
use dapper_session::Expansion;
use dapper_session::Port;
use dapper_session::ScopeClause;
use dapper_session::ScopeId;
use dapper_session::SessionId;
use dapper_session::SessionInfo;
use dapper_session::SessionStore;
use dapper_session::SessionsResult;
use dapper_tracing::events::TelemetryEvent;
use dapper_tracing::normalize_reason;
use rmcp::ErrorData;
use rmcp::ServerHandler;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolRequestParams;
use rmcp::model::CallToolResponse;
use rmcp::model::CallToolResult;
use rmcp::model::ContentBlock as Content;
use rmcp::model::ListToolsResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ServerCapabilities;
use rmcp::model::ServerConfig;
use rmcp::model::Tool;
use rmcp::serde_json;
use rmcp::service::NotificationContext;
use rmcp::service::RequestContext;
use rmcp::service::RoleServer;
use rmcp::tool;
use rmcp::tool_router;
use strum::AsRefStr;
use tracing::Instrument as _;
use tracing::Span;

use crate::toolsets::ALWAYS_AVAILABLE;
use crate::toolsets::DebugTool;
use crate::toolsets::Toolset;

mod format;
mod params;

use format::format_memory_read;
use params::EmptyParams;
use params::EvaluateRequest;
use params::FrameIdRequest;
use params::NavigateRequest;
use params::RawDapRequestParams;
use params::ReadByteCount;
use params::ReadMemoryRequest;
use params::Reasoned;
use params::SessionTargeted;
use params::SetBreakpointsRequest;
use params::SetExceptionBreakpointsRequest;
use params::SetVariableRequest;
use params::StackTraceRequest;
use params::ThreadSnapshotRequest;
use params::VariablesReferenceRequest;
use params::WriteMemoryRequest;
use params::clamp_snapshot_limits;
use params::default_timeout;
use params::hex_string_to_bytes;

struct CachedClient {
    client: Arc<DapperControlPlaneClient>,
    /// Full session info for the cached client, so the fast path in
    /// `get_client` can cheaply re-validate liveness (`is_active`) without a
    /// full sessions-directory scan.
    session: SessionInfo,
}

/// Everything an `McpHandler` needs from its environment.
pub struct McpServerEnv {
    /// Session selected at server startup for calls that pass no per-call
    /// `session_id`. Re-resolved by id and `scope_id` on every request.
    pub startup_session_id: Option<SessionId>,
    /// Control plane port of the session targeted by calls that pass no
    /// `session_id` when no startup session id was selected.
    pub control_port: Option<Port>,
    /// Scope filter for session discovery.
    pub scope_id: Option<ScopeId>,
    /// Where to discover active sessions.
    pub sessions: SessionStore,
    /// Rendering and context configuration.
    pub config: DapperConfig,
}

#[derive(Clone)]
pub struct McpHandler {
    startup_session_id: Option<SessionId>,
    control_port: Option<Port>,
    scope_id: Option<ScopeId>,
    /// Where to discover active sessions.
    sessions: SessionStore,
    tool_router: ToolRouter<McpHandler>,
    /// The auto-expansion `threads`, `stack_trace` and `scopes` ask for,
    /// derived from the toolset.
    expansion: Expansion,
    config: DapperConfig,
    /// Cached client for connection reuse.
    cached_client: Arc<RwLock<Option<CachedClient>>>,
    /// Tracks the last session this MCP server instance interacted with, so
    /// that when the caller omits `session_id` we fall back to *their* session
    /// rather than an arbitrary active session.
    last_session_id: Arc<Mutex<Option<SessionId>>>,
    /// MCP peer's `client_info.name`, captured from `call_tool` and forwarded
    /// on control-plane gRPC calls.
    peer_name: Arc<OnceLock<String>>,
}

/// Shorthand for a successful text tool result.
fn ok_text(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![Content::text(text.into())])
}

/// Outcome flags a tool records on the span `call_tool` opens around it, for
/// facts its rendered result does not carry in a form telemetry can read: a
/// timeout renders as a successful result ("program still running after 60
/// seconds"), a truncated response as a successful result with a notice at the
/// end, and a request the debug adapter rejected as the same tool error as
/// Dapper failing to get an answer. The tracing layers attach the span's fields
/// to the `tool_call` event logged inside it.
///
/// A flag is only ever recorded as `true`, and an unset one is absent rather
/// than `false`: the Scuba layer keeps every value recorded on a span field and
/// lets the first one win, so a `false` recorded when the span opens would mask
/// a later `true`.
#[derive(Debug, Clone, Copy, AsRefStr)]
#[strum(serialize_all = "snake_case")]
enum ToolCallFlag {
    TimedOut,
    Truncated,
    /// The debug adapter answered the tool's request with `success: false`, e.g.
    /// an lldb command that failed on its input. Set with the tool's error result.
    RejectedByDebugger,
    /// The session's access policy refused the tool's call before it reached
    /// the debug adapter. Set with the tool's error result.
    DeniedByAccessPolicy,
}

/// The span `call_tool` runs each tool in; it declares the outcome flags and
/// the targeted proxy session id.
fn tool_call_span() -> Span {
    tracing::info_span!(
        "mcp_tool_call",
        timed_out = tracing::field::Empty,
        truncated = tracing::field::Empty,
        rejected_by_debugger = tracing::field::Empty,
        denied_by_access_policy = tracing::field::Empty,
        proxy_session_id = tracing::field::Empty,
    )
}

fn record_proxy_session_id(session_id: &SessionId) {
    Span::current().record("proxy_session_id", session_id.as_str());
}

/// Set an outcome flag on the current tool call when `raised`. Only ever
/// records `true`, see [`ToolCallFlag`]. Outside a `call_tool` span, as when a
/// tool body runs directly in a test, it records nothing.
fn flag_tool_call(flag: ToolCallFlag, raised: bool) {
    if raised {
        Span::current().record(flag.as_ref(), true);
    }
}

/// Shorthand for a failed text tool result in `output_format`.
fn err_text(output_format: OutputFormat, text: impl Into<String>) -> CallToolResult {
    let text = text.into();
    let body = match output_format {
        OutputFormat::Json => serde_json::json!({ "error": text }).to_string(),
        OutputFormat::Plaintext => text,
    };
    CallToolResult::error(vec![Content::text(body)])
}

/// Reads the raw map, not the parsed params, so one site covers every tool
/// whichever envelope it uses.
fn extract_reason(
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    normalize_reason(arguments?.get("reason")?.as_str()?)
}

/// Render a control-plane result in `config`'s output format.
fn render_result<T: std::fmt::Display + serde::Serialize>(
    result: &ControlPlaneResult<T>,
    config: &DapperConfig,
) -> CallToolResult {
    match render(result, config) {
        Ok(text) => ok_text(text),
        Err(e) => err_text(
            config.output_format,
            format!("Error rendering response: {e:#}"),
        ),
    }
}

#[tool_router]
impl McpHandler {
    pub fn new(env: McpServerEnv, toolset: Toolset) -> Self {
        let exposed = toolset.tools() | ALWAYS_AVAILABLE;
        let mut tool_router = Self::tool_router();
        tool_router.map.retain(|name, _| {
            name.parse::<DebugTool>()
                .is_ok_and(|tool| exposed.contains(tool))
        });

        Self {
            startup_session_id: env.startup_session_id,
            control_port: env.control_port,
            scope_id: env.scope_id,
            sessions: env.sessions,
            tool_router,
            expansion: toolset.expansion(),
            config: env.config,
            cached_client: Arc::new(RwLock::new(None)),
            last_session_id: Arc::new(Mutex::new(None)),
            peer_name: Arc::new(OnceLock::new()),
        }
    }

    fn call_info(&self, reason: Option<String>) -> CallInfo {
        CallInfo {
            caller: self.peer_name.get().cloned(),
            reason,
        }
    }

    pub(crate) fn tool_count(&self) -> usize {
        self.tool_router.map.len()
    }

    fn last_session(&self) -> MutexGuard<'_, Option<SessionId>> {
        self.last_session_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn cached(&self) -> RwLockReadGuard<'_, Option<CachedClient>> {
        self.cached_client
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn cached_mut(&self) -> RwLockWriteGuard<'_, Option<CachedClient>> {
        self.cached_client
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn evict_cached_if_same(&self, client: &Arc<DapperControlPlaneClient>) {
        let mut cache = self.cached_mut();
        if cache
            .as_ref()
            .is_some_and(|cached| Arc::ptr_eq(&cached.client, client))
        {
            *cache = None;
        }
    }

    fn set_last_session_id(&self, session_id: &SessionId) {
        *self.last_session() = Some(session_id.clone());
    }

    fn scope_suffix(&self) -> ScopeClause<'_> {
        ScopeId::clause(self.scope_id.as_ref())
    }

    /// [`err_text`] in the handler's configured format, so no call site can
    /// report a failure in a format its success branch would not have used.
    fn err(&self, text: impl Into<String>) -> CallToolResult {
        err_text(self.config.output_format, text)
    }

    fn evict_on_mismatch(&self, client: &Arc<DapperControlPlaneClient>, e: &anyhow::Error) {
        if is_session_mismatch(e) {
            self.evict_cached_if_same(client);
        }
    }

    /// A tool error for the control-plane failure `e`, prefixed with `ctx`.
    fn client_err(
        &self,
        client: &Arc<DapperControlPlaneClient>,
        ctx: &str,
        e: &anyhow::Error,
    ) -> CallToolResult {
        self.evict_on_mismatch(client, e);
        flag_tool_call(
            ToolCallFlag::RejectedByDebugger,
            e.is::<RejectedByDebugger>(),
        );
        flag_tool_call(
            ToolCallFlag::DeniedByAccessPolicy,
            e.is::<DeniedByAccessPolicy>(),
        );
        self.err(format!("{ctx}: {e:#}"))
    }

    /// Resolve the target session from an optional explicit session ID.
    fn resolve_session(&self, session_id: Option<&SessionId>) -> anyhow::Result<SessionInfo> {
        if let Some(id) = session_id.or(self.startup_session_id.as_ref()) {
            let session = self
                .sessions
                .find_active_session_with_id(self.scope_id.clone(), id)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Session '{}' not found or not active{}.",
                        id,
                        self.scope_suffix()
                    )
                })?;
            self.set_last_session_id(id);
            Ok(session)
        } else if let Some(port) = self.control_port {
            self.sessions
                .iter_active_sessions(None)
                .find(|s| s.control_plane_port == Some(port))
                .ok_or_else(|| anyhow::anyhow!("no session found on port {port}"))
        } else {
            // Don't inline: the guard would then live until the end of the
            // `from_last` statement, holding the lock across the store scan.
            let last_session_id = self.last_session().clone();
            let from_last = last_session_id.and_then(|id| {
                self.sessions
                    .find_active_session_with_id(self.scope_id.clone(), &id)
            });

            if let Some(session) = from_last {
                Ok(session)
            } else {
                let candidates: Vec<SessionInfo> = self
                    .sessions
                    .iter_active_sessions(self.scope_id.clone())
                    .collect();
                let session = resolve_unique_session(
                    candidates,
                    &self.scope_id,
                    Some("MCP tool calls also accept a session_id argument."),
                )?;
                self.set_last_session_id(&session.session_id);
                Ok(session)
            }
        }
    }

    /// Get a DapperControlPlaneClient for the specified session.
    ///
    /// Fast path: when the target session can be determined without touching the
    /// filesystem (no fixed `control_port`) and it matches the cached client, we
    /// return the cached client directly. This skips the per-call sessions
    /// directory scan in `resolve_session()` — a `read_dir` plus a JSON parse and
    /// liveness probe (`is_process_alive` + `TcpListener::bind`) for *every*
    /// active session — which dominates latency when an agent (e.g. heal) issues
    /// many tool calls in tight succession against a single session.
    ///
    /// The fast path still re-validates the cached session with an O(1)
    /// `is_active()` check (a single process-liveness check + one port probe) —
    /// not the O(N) directory scan — so a dead remembered session correctly
    /// falls through to the slow path, which re-resolves and falls back to
    /// another active session.
    fn get_client(
        &self,
        session_id: Option<&SessionId>,
    ) -> anyhow::Result<Arc<DapperControlPlaneClient>> {
        let start = Instant::now();

        // Fast path: resolve the target session id cheaply (no FS scan) and
        // return the cached client if it matches. Skipped when a fixed
        // `control_port` is configured, since that path resolves by port, and
        // when a startup `session_id` is configured, since that identity and
        // its scope must be re-resolved from the store on every request.
        if self.control_port.is_none() && self.startup_session_id.is_none() {
            let want_id = session_id.cloned().or_else(|| self.last_session().clone());
            if let Some(want) = want_id {
                // Pull the matching client + a snapshot of its session out from
                // under the lock, then probe liveness *after* releasing it — the
                // probe does syscalls (and on some platforms `is_process_alive`
                // spawns a subprocess), which should not be held under the lock.
                let candidate = {
                    let cache = self.cached();
                    cache
                        .as_ref()
                        .filter(|cached| cached.session.session_id == want)
                        .map(|cached| (Arc::clone(&cached.client), cached.session.clone()))
                };
                if let Some((client, session)) = candidate {
                    if session.is_active() {
                        if let Some(id) = session_id {
                            self.set_last_session_id(id);
                        }
                        record_proxy_session_id(&want);
                        tracing::info!(
                            cache_hit = true,
                            lookup_duration_us = start.elapsed().as_micros() as u64,
                            control_plane_session_id = %want,
                            "dapper_mcp_session_lookup"
                        );
                        return Ok(client);
                    }
                    self.evict_cached_if_same(&client);
                }
            }
        }

        // Slow path: resolve the session (FS scan + liveness check), then reuse
        // the cached gRPC client if it targets the resolved session, otherwise
        // construct and cache a new one.
        let session = match self.resolve_session(session_id) {
            Ok(session) => session,
            Err(e) => {
                let candidate = self
                    .cached()
                    .as_ref()
                    .map(|cached| (Arc::clone(&cached.client), cached.session.clone()));
                if let Some((client, cached_session)) = candidate
                    && !cached_session.is_active()
                {
                    self.evict_cached_if_same(&client);
                }
                return Err(e);
            }
        };
        let resolved_id = session.session_id.clone();
        let port_only = self.control_port.is_some()
            && self.startup_session_id.is_none()
            && session_id.is_none();

        let reused = self
            .cached()
            .as_ref()
            .filter(|cached| {
                cached.client.is_port_only() == port_only
                    && cached.session.session_id == resolved_id
                    && cached.session.control_plane_port == session.control_plane_port
                    && cached.session.pid == session.pid
            })
            .map(|cached| Arc::clone(&cached.client));

        let client = match reused {
            Some(client) => client,
            None => {
                let port = session
                    .control_plane_port
                    .context("the resolved session has no control plane port")?;
                let client = Arc::new(if port_only {
                    DapperControlPlaneClient::for_port(port)
                } else {
                    DapperControlPlaneClient::for_session(port, &resolved_id)
                });
                *self.cached_mut() = Some(CachedClient {
                    client: Arc::clone(&client),
                    session,
                });
                client
            }
        };

        record_proxy_session_id(&resolved_id);
        tracing::info!(
            cache_hit = false,
            lookup_duration_us = start.elapsed().as_micros() as u64,
            control_plane_session_id = %resolved_id,
            "dapper_mcp_session_lookup"
        );
        Ok(client)
    }

    /// Keep the original cache entry for conditional eviction alongside the
    /// handle carrying this call's metadata.
    fn client_for(
        &self,
        session_id: Option<&SessionId>,
        reason: Option<String>,
    ) -> Result<(Arc<DapperControlPlaneClient>, DapperControlPlaneClient), CallToolResult> {
        let cached = self
            .get_client(session_id)
            .map_err(|e| self.err(format!("Error connecting to session: {e:#}")))?;
        let client = cached.with_call_info(self.call_info(reason));
        Ok((cached, client))
    }

    /// Bound an already-rendered DAP payload, spilling oversized text to a
    /// temp file off the async runtime.
    async fn bounded_dap_text(text: String) -> String {
        match RenderedResponse::from_text(text) {
            RenderedResponse::Complete(text) => text,
            rendered @ RenderedResponse::Truncated { .. } => {
                flag_tool_call(ToolCallFlag::Truncated, true);
                let total_bytes = match &rendered {
                    RenderedResponse::Truncated { full, .. } => full.len(),
                    RenderedResponse::Complete(s) => s.len(),
                };
                match tokio::task::spawn_blocking(move || rendered.spill_to_temp_and_render()).await
                {
                    Ok(rendered) => rendered,
                    Err(e) => {
                        tracing::warn!(error = %e, "response spill blocking task failed");
                        format!(
                            "[Response truncated: {total_bytes} bytes total; spill task failed]"
                        )
                    }
                }
            }
        }
    }

    /// Pretty-print a thread snapshot and bound it. Split out of the tool body
    /// so the bounding path is reachable without a live DAP client.
    async fn finalize_thread_snapshot_response(response: serde_json::Value) -> CallToolResult {
        ok_text(Self::bounded_dap_text(format!("{:#}", response)).await)
    }

    /// The shared skeleton of the tools that fetch and render a
    /// `ControlPlaneResult`: resolve the target client, run `f` against it,
    /// render success with the handler's config, and prefix errors with
    /// `err_ctx`.
    async fn run_rendered<T: std::fmt::Display + serde::Serialize>(
        &self,
        session_id: Option<&SessionId>,
        reason: Option<String>,
        err_ctx: &str,
        f: impl AsyncFnOnce(DapperControlPlaneClient) -> anyhow::Result<ControlPlaneResult<T>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (cached, client) = match self.client_for(session_id, reason) {
            Ok(c) => c,
            Err(e) => return Ok(e),
        };
        Ok(match f(client).await {
            Ok(result) => render_result(&result, &self.config),
            Err(e) => self.client_err(&cached, err_ctx, &e),
        })
    }

    #[tool(
        description = "Get the current debug session status, including execution state (stop reason, signal, crashed thread ID), active breakpoints, and session metadata. This is a lightweight command that does not interact with the debugger — use it as a first step to understand the session state before issuing other debug commands."
    )]
    async fn debug_status_command(
        &self,
        request: Parameters<SessionTargeted<EmptyParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id, reason, ..
        }) = request;
        let (cached, client) = match self.client_for(session_id.as_ref(), reason) {
            Ok(c) => c,
            Err(e) => return Ok(e),
        };
        Ok(match client.status().await {
            Ok(result) => {
                let config = DapperConfig {
                    context: dapper_config::ContextConfig::all_enabled(),
                    ..self.config.clone()
                };
                render_result(&result, &config)
            }
            Err(e) => self.client_err(&cached, "Error getting status", &e),
        })
    }

    #[tool(
        description = "Execute the `threads` command in the debugger. The `threads` command lists all available threads in the debugged process. May also include the first thread's stack trace, along with the topmost frame's scopes and top-level local variable values."
    )]
    async fn debug_threads_command(
        &self,
        request: Parameters<SessionTargeted<EmptyParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id, reason, ..
        }) = request;
        self.run_rendered(
            session_id.as_ref(),
            reason,
            "Error getting threads",
            async |c| c.threads(self.expansion).await,
        )
        .await
    }

    #[tool(
        description = "Navigate debugger execution by stepping through code or continuing the program. Supports seven types of navigation: 'step_in' (step into functions), 'step_over' (step over functions - most commonly used), 'step_out' (step out of current frame), 'continue' (resume execution until breakpoint or exit), 'pause' (pause a running program), 'step_back' (step back one source line), and 'reverse_continue' (resume reverse execution until a breakpoint or the start of recording). The reverse navigation types ('step_back' and 'reverse_continue') require the connected adapter to advertise the DAP capability 'supportsStepBack'; otherwise the request is rejected without contacting the adapter."
    )]
    async fn debug_navigate_command(
        &self,
        request: Parameters<SessionTargeted<NavigateRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner:
                NavigateRequest {
                    thread_id,
                    navigation_type,
                    single_thread,
                },
        }) = request;
        self.run_rendered(
            session_id.as_ref(),
            reason,
            &format!("Error executing navigate {} command", navigation_type),
            async |c| {
                let result = c.navigate(navigation_type, thread_id, single_thread).await;
                if let Ok(navigation) = &result {
                    flag_tool_call(ToolCallFlag::TimedOut, navigation.result.timed_out());
                }
                result
            },
        )
        .await
    }

    #[tool(
        description = "Execute the `stack-trace` command in the debugger. The `stack-trace` command prints the current stack trace showing the call hierarchy for the specified thread. May also include the topmost frame's scopes with top-level local variable values."
    )]
    async fn debug_stack_trace_command(
        &self,
        request: Parameters<SessionTargeted<StackTraceRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner:
                StackTraceRequest {
                    thread_id,
                    start_frame,
                    levels,
                },
        }) = request;
        self.run_rendered(
            session_id.as_ref(),
            reason,
            "Error getting stack trace",
            async |c| {
                c.stack_trace(thread_id, start_frame, levels, self.expansion)
                    .await
            },
        )
        .await
    }

    #[tool(
        description = "Execute the `scopes` command in the debugger. The `scopes` command lists all available scopes (like local variables, arguments, etc.) for the specified stack frame. May also include expanded top-level variable values for the 'Locals' scope."
    )]
    async fn debug_scopes_command(
        &self,
        request: Parameters<SessionTargeted<FrameIdRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner: FrameIdRequest { frame_id },
        }) = request;
        self.run_rendered(
            session_id.as_ref(),
            reason,
            "Error getting scopes",
            async |c| c.scopes(frame_id, self.expansion).await,
        )
        .await
    }

    #[tool(
        description = "Execute the `variables` command in the debugger. The `variables` command lists all variables for the specified variables reference (obtained from scopes command or from other variables)."
    )]
    async fn debug_variables_command(
        &self,
        request: Parameters<SessionTargeted<VariablesReferenceRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner: VariablesReferenceRequest {
                variables_reference,
            },
        }) = request;
        self.run_rendered(
            session_id.as_ref(),
            reason,
            "Error getting variables",
            async |c| c.variables(variables_reference).await,
        )
        .await
    }

    #[tool(
        description = "Execute the `set-variable` command in the debugger. The `set-variable` command sets the value of the specified variable to the given value, which adapters typically evaluate as an expression in the debuggee's language: quote string values the way that language does."
    )]
    async fn debug_set_variable_command(
        &self,
        request: Parameters<SessionTargeted<SetVariableRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner:
                SetVariableRequest {
                    variables_reference,
                    name,
                    value,
                },
        }) = request;
        self.run_rendered(
            session_id.as_ref(),
            reason,
            "Error setting variable",
            async |c| c.set_variable(variables_reference, &name, &value).await,
        )
        .await
    }

    #[tool(
        description = r#"Execute the `setBreakpoints` command in the debugger. Adds breakpoints at the specified lines in a source file. When clear_existing is false (default), new breakpoints are appended to existing ones. When clear_existing is true, all existing breakpoints are removed first.

Each breakpoint specifies a line and optionally:
- `condition`: expression that must evaluate to true for the breakpoint to stop execution
- `logMessage`: message to log instead of stopping; expressions within {} are interpolated

Example:
  {"source_path": "/path/to/file.py", "breakpoints": [
    {"line": 10, "condition": "x > 5"},
    {"line": 20, "logMessage": "value of x is {x}"},
    {"line": 30}
  ]}"#
    )]
    async fn debug_set_breakpoints_command(
        &self,
        request: Parameters<SessionTargeted<SetBreakpointsRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner:
                SetBreakpointsRequest {
                    source_path,
                    breakpoints,
                    clear_existing,
                },
        }) = request;
        let breakpoint_specs: Vec<SourceBreakpoint> = breakpoints
            .into_iter()
            .map(SourceBreakpoint::from)
            .collect();
        self.run_rendered(
            session_id.as_ref(),
            reason,
            "Error setting breakpoint",
            async |c| {
                c.set_breakpoints(&source_path, clear_existing, &breakpoint_specs)
                    .await
            },
        )
        .await
    }

    #[tool(
        description = r#"Execute the `setExceptionBreakpoints` command in the debugger. Configures which adapter-advertised exception filters cause the debuggee to stop.

Discover supported filter ids via `debug_capabilities_command` — they vary by adapter (e.g. debugpy: `raised`/`uncaught`/`userUnhandled`; lldb-dap: `cpp_throw`/`cpp_catch`; vscode-js-debug: `all`/`uncaught`).

Behavior:
- `clear_existing: false` (default): the explicit list is merged with the currently-installed set; existing conditions on re-specified filters are preserved (this surface has no way to express conditions, so re-specifying must not silently drop them).
- `clear_existing: true`: replaces the active set verbatim.
- Empty `filters` with `clear_existing: true`: clears all installed filters.
- Empty `filters` with `clear_existing: false`: rejected as a usage error (almost certainly a mistake).

Per-filter conditions (the DAP `filterOptions` mechanism) are not yet exposed by this tool — only bare filter ids are accepted, even if `debug_capabilities_command` advertises `supports_condition: true` for some filters.

Example:
  {"filters": ["raised", "uncaught"], "clear_existing": true}"#
    )]
    async fn debug_set_exception_breakpoints_command(
        &self,
        request: Parameters<SessionTargeted<SetExceptionBreakpointsRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner:
                SetExceptionBreakpointsRequest {
                    filters,
                    clear_existing,
                },
        }) = request;

        // Strict empty-input validation (per design): empty + !clear is a
        // no-op, which is almost certainly a user/agent mistake. The
        // library layer (`ProxyClient::set_exception_breakpoints`) is
        // forgiving and silently no-ops; we reject here at the
        // user-facing surface so the LLM gets clear feedback.
        //
        // Intentionally validates *before* resolving the client so the
        // error message is the actionable one (about the missing filter)
        // rather than a confusing "no active session" — the caller can
        // fix the request shape regardless of session state.
        if filters.is_empty() && !clear_existing {
            return Ok(self.err(
                "specify at least one filter or set clear_existing: true to disable all exception breakpoints",
            ));
        }

        self.run_rendered(
            session_id.as_ref(),
            reason,
            "Error setting exception breakpoints",
            async |c| c.set_exception_breakpoints(&filters, clear_existing).await,
        )
        .await
    }

    #[tool(
        description = "Execute the `evaluate` command in the debugger. The `evaluate` command evaluates an expression in the REPL context and returns the result. Depending on the debugger, the input can be a debugger command or a valid expression in the debugged language. Optionally, a frame_id can be provided to evaluate the expression in the context of a specific stack frame."
    )]
    async fn debug_evaluate_command(
        &self,
        request: Parameters<SessionTargeted<EvaluateRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner:
                EvaluateRequest {
                    expression,
                    frame_id,
                },
        }) = request;
        self.run_rendered(
            session_id.as_ref(),
            reason,
            "Error evaluating expression",
            async |c| {
                Ok(ControlPlaneResult {
                    result: c
                        .eval_repl(&expression, frame_id, EvaluateContext::Repl)
                        .await?,
                    context: None,
                })
            },
        )
        .await
    }

    #[tool(
        description = "Stop the dapper proxy server. This command aborts the proxy server task, shutting down the dapper infrastructure for this debug session."
    )]
    async fn debug_stop_command(
        &self,
        request: Parameters<SessionTargeted<EmptyParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id, reason, ..
        }) = request;
        let (cached, client) = match self.client_for(session_id.as_ref(), reason) {
            Ok(c) => c,
            Err(e) => return Ok(e),
        };
        match client.stop().await {
            Ok(()) => {}
            Err(e) if is_transport_disconnect(&e) => {
                // Pre-drain proxies exit right after receiving `stop`, closing
                // the HTTP/2 stream before flushing the reply.
                tracing::debug!(error = %e, "Control plane disconnected during stop");
            }
            Err(e) => return Ok(self.client_err(&cached, "Error stopping session", &e)),
        }
        self.evict_cached_if_same(&cached);
        let result = ControlPlaneResult {
            result: "Dapper proxy server stopped.",
            context: None,
        };
        Ok(render_result(&result, &self.config))
    }

    #[tool(
        description = "List all active debug sessions. Returns session IDs, types (e.g. fb-lldb, fdb-debug/javadap), control ports, scope IDs, and other metadata. Call this to discover available sessions. When multiple sessions exist (e.g., dual-attach C++/Java debugging), pass the desired session_id to other debug commands to target a specific session."
    )]
    async fn debug_sessions_command(
        &self,
        _request: Parameters<Reasoned>,
    ) -> Result<CallToolResult, ErrorData> {
        let store = self.sessions.clone();
        let scope_id = self.scope_id.clone();
        let sessions: Vec<SessionInfo> = match tokio::task::spawn_blocking(move || {
            store.iter_active_sessions(scope_id).collect()
        })
        .await
        {
            Ok(sessions) => sessions,
            Err(e) => return Ok(self.err(format!("Error listing sessions: {e}"))),
        };
        let result = ControlPlaneResult {
            result: SessionsResult {
                sessions,
                scope_id: self.scope_id.clone(),
            },
            context: None,
        };
        Ok(render_result(&result, &self.config))
    }

    #[tool(
        description = "Get the debug session's launch/attach configuration and dapper settings. Returns the DAP launch/attach request arguments (debugger_args) and this MCP server's dapper configuration (output format, context settings, command defaults), not the proxy's. This is a lightweight command that reads session metadata — it does not interact with the debugger."
    )]
    async fn debug_config_command(
        &self,
        request: Parameters<SessionTargeted<EmptyParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted { session_id, .. }) = request;
        let handler = self.clone();
        let resolved =
            tokio::task::spawn_blocking(move || handler.resolve_session(session_id.as_ref())).await;
        Ok(match resolved {
            Ok(Ok(session)) => {
                record_proxy_session_id(&session.session_id);
                let output = serde_json::json!({
                    "debugger_args": session.debugger_args,
                    "dapper_config": self.config,
                });
                ok_text(format!("{:#}", output))
            }
            Ok(Err(e)) => self.err(format!("Error resolving session: {:#}", e)),
            Err(e) => self.err(format!("Error resolving session: {e}")),
        })
    }

    #[tool(
        description = "Query the debug adapter's capabilities. Returns which optional DAP features are supported (e.g., stepBack, dataBreakpoints, functionBreakpoints). Call this before using advanced commands to check if the adapter supports them."
    )]
    async fn debug_capabilities_command(
        &self,
        request: Parameters<SessionTargeted<EmptyParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id, reason, ..
        }) = request;
        self.run_rendered(
            session_id.as_ref(),
            reason,
            "Error querying capabilities",
            async |c| c.capabilities().await,
        )
        .await
    }

    #[tool(
        description = r#"Send any DAP (Debug Adapter Protocol) request to the debugger.

TYPICAL WORKFLOW:
  threads → stackTrace(threadId) → scopes(frameId) → variables(ref)
  Most inspection commands require the debuggee to be stopped (at a breakpoint or paused).

COMMANDS & ARGUMENTS (* = required, ? = optional):

Inspection (debuggee must be stopped):
- threads: {} → list all threads (start here to get threadIds)
- stackTrace: {*threadId, startFrame?, levels?} → stack frames (gives frameIds)
- scopes: {*frameId} → variable scopes (gives variablesReferences)
- variables: {*variablesReference, filter?: "indexed"|"named", count?} → child variables
- evaluate: {*expression, frameId?, context?: "repl"|"watch"|"hover"} → eval expression
- exceptionInfo: {*threadId} → details of current exception
- source: {sourceReference?, source?} → retrieve source code
- completions: {*text, *column, frameId?} → REPL tab-completions

Execution Control (use wait_for_event: true):
- continue: {*threadId} → resume execution
- pause: {*threadId} → pause a running thread
- next: {*threadId, granularity?: "statement"|"line"|"instruction"} → step over
- stepIn: {*threadId, targetId?, granularity?} → step into
- stepOut: {*threadId, granularity?} → step out of current frame
- stepBack: {*threadId, granularity?} → reverse step (rr/replay-style adapters)
- reverseContinue: {*threadId} → reverse continue (rr/replay-style adapters)
- goto: {*threadId, *targetId} → jump to location (get targetId from gotoTargets)
- restartFrame: {*frameId} → restart a stack frame

Breakpoints:
- setBreakpoints: {*source: {path}, *breakpoints: [{*line, condition?, logMessage?, hitCondition?}]}
- setFunctionBreakpoints: {*breakpoints: [{*name, condition?, hitCondition?}]}
- setExceptionBreakpoints: {*filters: ["uncaught", "raised", ...]}
- setDataBreakpoints: {*breakpoints: [{*dataId, condition?}]} (get dataId from dataBreakpointInfo)
- setInstructionBreakpoints: {*breakpoints: [{*instructionReference, offset?, condition?}]}
- breakpointLocations: {*source: {path}, *line, endLine?} → valid breakpoint positions
- dataBreakpointInfo: {*name, variablesReference?} → get dataId for data breakpoints

Modification (debuggee must be stopped):
- setVariable: {*variablesReference, *name, *value} → change a variable's value
- setExpression: {*expression, *value, frameId?} → set value via evaluateName

Targets (for multi-target commands):
- stepInTargets: {*frameId} → possible step-in targets when line has multiple calls
- gotoTargets: {*source: {path}, *line} → valid goto targets

Info:
- modules: {startModule?, moduleCount?} → loaded modules/libraries
- loadedSources: {} → all source files (may be slow on some adapters)

Memory (low-level):
- readMemory: {*memoryReference, *count, offset?} → read bytes (base64 encoded)
- writeMemory: {*memoryReference, *data, offset?, allowPartial?} → write bytes (base64)
- disassemble: {*memoryReference, *instructionCount, offset?, resolveSymbols?} → disassembly

Use wait_for_event: true for execution-affecting commands (continue, pause, step*, goto).
Response is JSON from the debug adapter."#
    )]
    async fn debug_dap_request(
        &self,
        request: Parameters<SessionTargeted<RawDapRequestParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner:
                RawDapRequestParams {
                    command,
                    arguments,
                    wait_for_event,
                    timeout_seconds,
                },
        }) = request;
        let (cached, client) = match self.client_for(session_id.as_ref(), reason) {
            Ok(c) => c,
            Err(e) => return Ok(e),
        };

        // Tolerate stringified-JSON arguments (LLM clients sometimes
        // double-encode); anything unparsable passes through verbatim.
        let arguments = match arguments {
            Some(serde_json::Value::String(s)) => {
                match serde_json::from_str::<serde_json::Value>(&s) {
                    Ok(parsed) => Some(parsed),
                    Err(_) => Some(serde_json::Value::String(s)),
                }
            }
            other => other,
        };

        Ok(
            match client
                .send_dap_request(
                    RequestCommand::from_raw(&command, arguments),
                    wait_for_event,
                    timeout_seconds,
                )
                .await
            {
                Ok(result) => {
                    flag_tool_call(ToolCallFlag::TimedOut, result.timed_out());
                    ok_text(Self::bounded_dap_text(result.to_string()).await)
                }
                Err(e) => self.client_err(&cached, &format!("DAP request '{command}' failed"), &e),
            },
        )
    }

    #[tool(
        description = "Read memory from the debugged process at a given address. Returns a formatted hex dump with addresses and ASCII sidebar. Use `debug_evaluate_command` to obtain memory references from expressions (e.g., `&myVariable`)."
    )]
    async fn debug_read_memory_command(
        &self,
        request: Parameters<SessionTargeted<ReadMemoryRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner:
                ReadMemoryRequest {
                    memory_reference,
                    count,
                    offset,
                },
        }) = request;
        let count = match ReadByteCount::try_new(count) {
            Ok(count) => count,
            Err(e) => return Ok(self.err(format!("{e:#}"))),
        };

        let (cached, client) = match self.client_for(session_id.as_ref(), reason) {
            Ok(c) => c,
            Err(e) => return Ok(e),
        };

        let request = RequestCommand::ReadMemory(ReadMemoryArguments {
            memory_reference,
            offset,
            count: count.get(),
            extra: Default::default(),
        });

        Ok(
            match client
                .send_dap_request(request, false, default_timeout())
                .await
            {
                Ok(result) => match &result.body {
                    ResponseBody::ReadMemory(Some(body)) => match format_memory_read(body) {
                        Ok(text) => ok_text(Self::bounded_dap_text(text).await),
                        Err(e) => self.err(format!("Error decoding memory response: {}", e)),
                    },
                    ResponseBody::ReadMemory(None) => {
                        ok_text("No memory data returned by the debug adapter.")
                    }
                    _ => ok_text(Self::bounded_dap_text(result.to_string()).await),
                },
                Err(e) => self.client_err(&cached, "Error reading memory", &e),
            },
        )
    }

    #[tool(
        description = "Write memory to the debugged process at a given address. WARNING: This directly modifies process memory and can crash the debuggee if misused. The data parameter is a hex string (e.g., \"48656C6C6F\" writes the bytes for \"Hello\")."
    )]
    async fn debug_write_memory_command(
        &self,
        request: Parameters<SessionTargeted<WriteMemoryRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner:
                WriteMemoryRequest {
                    memory_reference,
                    data,
                    offset,
                },
        }) = request;
        // Convert user-provided hex string to base64 for DAP protocol
        let raw_bytes = match hex_string_to_bytes(&data) {
            Ok(bytes) => bytes,
            Err(e) => {
                return Ok(self.err(format!("{e:#}")));
            }
        };

        let (cached, client) = match self.client_for(session_id.as_ref(), reason) {
            Ok(c) => c,
            Err(e) => return Ok(e),
        };

        let request = RequestCommand::WriteMemory(WriteMemoryArguments {
            memory_reference: memory_reference.clone(),
            offset,
            allow_partial: None,
            data: base64::engine::general_purpose::STANDARD.encode(&raw_bytes),
            extra: Default::default(),
        });

        Ok(
            match client
                .send_dap_request(request, false, default_timeout())
                .await
            {
                Ok(result) => match &result.body {
                    ResponseBody::WriteMemory(Some(body)) => {
                        let written = body.bytes_written.unwrap_or(raw_bytes.len() as i64);
                        ok_text(format!(
                            "Successfully wrote {} byte(s) to {}.",
                            written, memory_reference
                        ))
                    }
                    ResponseBody::WriteMemory(None) => {
                        ok_text(format!("Write completed to {}.", memory_reference))
                    }
                    _ => ok_text(Self::bounded_dap_text(result.to_string()).await),
                },
                Err(e) => self.client_err(&cached, "Error writing memory", &e),
            },
        )
    }

    #[tool(
        description = "Composite snapshot of all threads in the debugged process. Equivalent to calling debug_threads_command followed by debug_stack_trace_command for each thread, but parallelized and returned as a single structured JSON payload. Returns raw DAP data (thread id, name, stack frames) with no classification, filtering, or analysis — downstream callers (e.g. heal) layer those on top. Use this to avoid N+1 round-trips when inspecting all threads at once."
    )]
    async fn debug_thread_snapshot(
        &self,
        request: Parameters<SessionTargeted<ThreadSnapshotRequest>>,
    ) -> Result<CallToolResult, ErrorData> {
        use futures::stream::StreamExt;
        use futures::stream::{self};

        let Parameters(SessionTargeted {
            session_id,
            reason,
            inner: req,
        }) = request;
        let (cached, client) = match self.client_for(session_id.as_ref(), reason) {
            Ok(c) => c,
            Err(e) => return Ok(e),
        };

        // The snapshot fetches each stack itself and keeps only the frames,
        // so any expansion would be discarded.
        let threads_result = match client.threads(Expansion::NONE).await {
            Ok(r) => r.result,
            Err(e) => return Ok(self.client_err(&cached, "Error getting threads", &e)),
        };

        let (stack_depth, max_threads) = clamp_snapshot_limits(&req);

        let total_thread_count = threads_result.threads.len();
        let truncated = total_thread_count > max_threads;
        let visible_threads: Vec<_> = threads_result
            .threads
            .into_iter()
            .take(max_threads)
            .collect();

        let entries: Vec<serde_json::Value> = if req.include_stacks {
            let cached = &cached;
            stream::iter(visible_threads)
                .map(|thread| {
                    let client = client.clone();
                    async move {
                        let mut entry = serde_json::json!({
                            "id": thread.id.0,
                            "name": thread.name,
                        });
                        match client
                            .stack_trace(thread.id, None, Some(stack_depth), Expansion::NONE)
                            .await
                        {
                            Ok(st) => {
                                entry["stack_frames"] =
                                    serde_json::to_value(&st.result.stack_frames)
                                        .expect("StackFrame is plain serializable");
                            }
                            Err(e) => {
                                self.evict_on_mismatch(cached, &e);
                                tracing::warn!(
                                    thread_id = thread.id.0,
                                    error = %e,
                                    "stack_trace failed for thread; surfacing in stack_error",
                                );
                                entry["stack_error"] = serde_json::Value::String(e.to_string());
                            }
                        }
                        entry
                    }
                })
                .buffered(16)
                .collect()
                .await
        } else {
            visible_threads
                .into_iter()
                .map(|thread| {
                    serde_json::json!({
                        "id": thread.id.0,
                        "name": thread.name,
                    })
                })
                .collect()
        };

        let response = serde_json::json!({
            "thread_count": entries.len(),
            "total_thread_count": total_thread_count,
            "truncated": truncated,
            "threads": entries,
        });

        Ok(Self::finalize_thread_snapshot_response(response).await)
    }
}

impl ServerHandler for McpHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "DAP proxy server providing MCP clients access to active debugger sessions. Call debug_sessions_command to list available sessions. When multiple sessions exist (e.g., dual-attach C++/Java debugging), specify session_id in subsequent commands to target the correct session. Every tool also accepts an optional `reason`: one short line on what this call is trying to learn or change. Pass it on every call; it is recorded in Dapper's telemetry.",
        )
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool_name = request.name.clone();
        // Owned, because `ToolCallContext::new` consumes `request` below.
        let tool_reason = extract_reason(request.arguments.as_ref());
        let mcp_client_name = context
            .peer
            .peer_info()
            .map(|info| info.client_info.name.to_string())
            .unwrap_or_default();

        if !mcp_client_name.is_empty() {
            let _ = self.peer_name.set(mcp_client_name.clone());
        }
        let tcc = ToolCallContext::new(self, request, context);
        let span = tool_call_span();
        let started = Instant::now();
        let result = self.tool_router.call(tcc).instrument(span.clone()).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        // No `%`/`?` on `tool_reason`: a sigil formats the `Option` itself and
        // logs "None" where the bare value omits the field. Logged inside the
        // tool's span so the outcome flags and `proxy_session_id` it recorded
        // are attached. The `dapper_event` field is what telemetry selects on,
        // so the messages can change without breaking it.
        span.in_scope(|| match &result {
            Ok(CallToolResponse::Complete(r)) if r.is_error.unwrap_or(false) => {
                tracing::warn!(
                    dapper_event = %TelemetryEvent::ToolCallError,
                    mcp_tool_name = %tool_name,
                    mcp_client_name = %mcp_client_name,
                    tool_reason = tool_reason.as_deref(),
                    duration_ms,
                    "tool_call_error"
                );
            }
            Err(e) => {
                tracing::error!(
                    dapper_event = %TelemetryEvent::ToolCallFailed,
                    mcp_tool_name = %tool_name,
                    mcp_client_name = %mcp_client_name,
                    tool_reason = tool_reason.as_deref(),
                    duration_ms,
                    error = %e,
                    "tool_call_failed"
                );
            }
            Ok(_) => {
                tracing::info!(
                    dapper_event = %TelemetryEvent::ToolCallSuccess,
                    mcp_tool_name = %tool_name,
                    mcp_client_name = %mcp_client_name,
                    tool_reason = tool_reason.as_deref(),
                    duration_ms,
                    "tool_call"
                );
            }
        });

        result
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult {
            tools: self.tool_router.list_all(),
            ..Default::default()
        })
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool_router.get(name).cloned()
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        if let Some(peer_info) = context.peer.peer_info() {
            match serde_json::to_string(&*peer_info) {
                Ok(peer_info_json) => {
                    tracing::info!(
                        mcp_client_name = %peer_info.client_info.name,
                        client_version = %peer_info.client_info.version,
                        protocol_version = %peer_info.protocol_version,
                        peer_info = %peer_info_json,
                        "MCP client '{}' connected", peer_info.client_info.name
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        mcp_client_name = %peer_info.client_info.name,
                        error = %e,
                        "MCP client connected but failed to serialize peer info"
                    );
                }
            }
        } else {
            tracing::warn!("MCP client connected but peer info is not available");
        }
    }
}

#[cfg(test)]
mod tests;
