// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::error::Error as _;
use std::result::Result;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use anyhow::Context;
use dapper_access::NotPermitted;
use dapper_access::OverrideToken;
use dapper_access::Policy;
use dapper_control_proto::CapabilitiesRequest;
use dapper_control_proto::CapabilitiesResponse;
use dapper_control_proto::EvalRequest;
use dapper_control_proto::EvalResponse;
use dapper_control_proto::Expansion as ProtoExpansion;
use dapper_control_proto::NavigateRequest;
use dapper_control_proto::NavigateResponse;
use dapper_control_proto::NavigationType;
use dapper_control_proto::RawDapRequest;
use dapper_control_proto::RawDapResponse;
use dapper_control_proto::ScopesRequest;
use dapper_control_proto::ScopesResponse;
use dapper_control_proto::SetBreakpointsRequest;
use dapper_control_proto::SetBreakpointsResponse;
use dapper_control_proto::SetExceptionBreakpointsRequest;
use dapper_control_proto::SetExceptionBreakpointsResponse;
use dapper_control_proto::SetVariableRequest;
use dapper_control_proto::SetVariableResponse;
use dapper_control_proto::StackTraceRequest;
use dapper_control_proto::StackTraceResponse;
use dapper_control_proto::StatusRequest;
use dapper_control_proto::StatusResponse;
use dapper_control_proto::StopRequest;
use dapper_control_proto::StopResponse;
use dapper_control_proto::ThreadsRequest;
use dapper_control_proto::ThreadsResponse;
use dapper_control_proto::VariablesRequest;
use dapper_control_proto::VariablesResponse;
use dapper_control_proto::dapper_control_plane_client;
use dapper_control_proto::dapper_control_plane_server;
use dapper_control_proto::dapper_control_plane_server::DapperControlPlaneServer;
use dapper_dap_protocol::data_types::FrameId;
use dapper_dap_protocol::data_types::SourceBreakpoint;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::data_types::VariablesReference;
use dapper_dap_protocol::enums::EvaluateContext;
use dapper_dap_protocol::protocol::DapRequestRejected;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_session::CapabilitiesResult;
use dapper_session::Expansion;
use dapper_session::Port;
use dapper_session::ScopeId;
use dapper_session::SessionId;
use dapper_session::SessionInfo;
use dapper_session::SessionStore;
use dapper_session::observation::CallKind;
use dapper_session::observation::CallOutcome;
use dapper_tracing::events::TelemetryEvent;
use strum::EnumString;
use strum::IntoStaticStr;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Code;
use tonic::ConnectError;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::TimeoutExpired;
use tonic::metadata::Ascii;
use tonic::metadata::BinaryMetadataValue;
use tonic::metadata::MetadataMap;
use tonic::metadata::MetadataValue;
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::transport::Endpoint;
use tonic::transport::Server;

use crate::CallGuard;
use crate::CallInfo;
use crate::ControlPlaneResult;
use crate::enforced::Enforced;
use crate::protocol::DapperControlPlane;

const EXPECTED_SESSION_KEY: &str = "dapper-expected-session-bin";

pub struct ControlPlaneServer {
    pub handle: JoinHandle<anyhow::Result<()>>,
    pub port: Port,
    shutdown_signal: oneshot::Sender<()>,
}

impl ControlPlaneServer {
    /// Stops accepting connections and waits up to `timeout` for the open ones
    /// to close, which lets calls in flight deliver their replies.
    pub async fn shutdown(self, timeout: Duration) {
        let _ = self.shutdown_signal.send(());
        if tokio::time::timeout(timeout, self.handle).await.is_err() {
            tracing::warn!("Control plane connections still open after {timeout:?}");
        }
    }
}

/// What callers of a control plane may do: its policy, and the token that
/// lets a call skip it.
#[derive(Debug, Clone)]
pub struct AccessControl {
    pub policy: Policy,
    /// The token a call carries to skip `policy`; without one, every call is
    /// held to it.
    pub override_token: Option<OverrideToken>,
}

impl From<Policy> for AccessControl {
    fn from(policy: Policy) -> Self {
        Self {
            policy,
            override_token: None,
        }
    }
}

/// Serve the control plane on port, refusing the calls `access` does not allow
pub async fn serve<T>(
    port: Option<Port>,
    control_plane: T,
    access: impl Into<AccessControl>,
) -> anyhow::Result<ControlPlaneServer>
where
    T: DapperControlPlane + 'static,
{
    serve_with_session(port, control_plane, access, None).await
}

/// Serve a proxy's control plane with its debug session identity so callers
/// can detect a port reused between discovery and dispatch.
pub async fn serve_with_session<T>(
    port: Option<Port>,
    control_plane: T,
    access: impl Into<AccessControl>,
    session_id: Option<SessionId>,
) -> anyhow::Result<ControlPlaneServer>
where
    T: DapperControlPlane + 'static,
{
    // Try to bind to the control plane port early
    let addr = format!("127.0.0.1:{}", port.map_or(0, |p| p.get()));
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind control plane to {addr}"))?;
    let bound_port = listener.local_addr()?.port();
    tracing::info!("Bound control plane port: {}", bound_port);
    let actual_port = Port::try_new(bound_port).context("bound port should be non-zero")?;

    let handler = DapperControlPlaneHandler::new(control_plane, access.into());
    let check_target = move |request: Request<()>| {
        // Port-only callers and clients predating this check send no ID.
        if let Some(actual) = &session_id
            && request
                .metadata()
                .get_all_bin(EXPECTED_SESSION_KEY)
                .iter()
                .any(|value| {
                    !value
                        .to_bytes()
                        .is_ok_and(|id| id == actual.as_str().as_bytes())
                })
        {
            return Err(ErrorKind::SessionMismatch
                .status("The control port belongs to a different debug session"));
        }
        Ok(request)
    };

    let (shutdown_signal, shutdown_requested) = oneshot::channel();
    let handle = tokio::spawn(async move {
        let incoming = TcpListenerStream::new(listener);
        Server::builder()
            .add_service(DapperControlPlaneServer::with_interceptor(
                handler,
                check_target,
            ))
            .serve_with_incoming_shutdown(incoming, async {
                // A dropped `ControlPlaneServer` keeps serving; only `shutdown` stops it.
                if shutdown_requested.await.is_err() {
                    std::future::pending::<()>().await;
                }
            })
            .await?;

        Ok(())
    });

    Ok(ControlPlaneServer {
        handle,
        port: actual_port,
        shutdown_signal,
    })
}

struct DapperControlPlaneHandler<T> {
    /// The control plane as a call without the override token sees it.
    enforced: Enforced<T>,
    /// The same control plane as a call with the override token sees it.
    overridden: Enforced<T>,
    override_token: Option<OverrideToken>,
}

impl<T> DapperControlPlaneHandler<T> {
    fn new(control_plane: T, access: AccessControl) -> Self {
        let AccessControl {
            policy,
            override_token,
        } = access;
        let control_plane = Arc::new(control_plane);
        Self {
            enforced: Enforced {
                inner: Arc::clone(&control_plane),
                policy,
                overridden: false,
            },
            overridden: Enforced {
                inner: control_plane,
                policy,
                overridden: true,
            },
            override_token,
        }
    }

    /// The control plane `request` reaches: past the policy only when it
    /// carries this session's override token. A token the session did not
    /// issue is logged, never its value.
    fn control_plane<M>(&self, request: &Request<M>) -> &Enforced<T> {
        let Some(presented) = request.metadata().get(OVERRIDE_TOKEN_KEY) else {
            return &self.enforced;
        };
        if let Some(token) = &self.override_token
            && presented
                .to_str()
                .is_ok_and(|presented| token.matches(presented))
        {
            return &self.overridden;
        }
        tracing::warn!(
            dapper_event = %TelemetryEvent::OverrideTokenRejected,
            "A control-plane call presented an override token this session did not issue; the access policy applies to it"
        );
        &self.enforced
    }
}

struct ObservedCall {
    guard: CallGuard,
    outcome: CallOutcome,
}

impl ObservedCall {
    fn start<T: DapperControlPlane>(
        plane: &Enforced<T>,
        kind: CallKind,
        metadata: &MetadataMap,
    ) -> Option<(Enforced<T>, Self)> {
        if !plane.inner.observation_enabled() {
            return None;
        }
        let labels = if kind.allows_labels(plane.policy, plane.overridden) {
            let info = CallInfo::from_metadata(metadata);
            kind.labels(
                plane.policy,
                plane.overridden,
                info.caller.as_deref(),
                info.reason.as_deref(),
            )
        } else {
            dapper_session::observation::Labels::Withheld
        };
        let (inner, guard) = plane.inner.observe_call(kind, labels, plane.overridden)?;
        let scoped = Enforced {
            inner: Arc::new(inner),
            ..*plane
        };
        let call = Self {
            guard,
            outcome: CallOutcome::Returned,
        };
        Some((scoped, call))
    }

    fn error_outcome(&self, error: &anyhow::Error) -> CallOutcome {
        if ErrorKind::of(error).is_some()
            || error.is::<RejectedByDebugger>()
            || error.is::<DeniedByAccessPolicy>()
        {
            CallOutcome::Rejected
        } else if self.guard.is_timeout(error)
            || error.chain().any(|cause| {
                cause.is::<tokio::time::error::Elapsed>()
                    || cause.is::<TimeoutExpired>()
                    || cause
                        .downcast_ref::<Status>()
                        .is_some_and(|status| status.code() == Code::DeadlineExceeded)
            })
        {
            CallOutcome::TimedOut
        } else {
            CallOutcome::Failed
        }
    }
}

impl<T: DapperControlPlane> DapperControlPlaneHandler<T> {
    async fn to_tonic<M, R>(
        &self,
        kind: CallKind,
        request: Request<M>,
        run: impl AsyncFnOnce(&Enforced<T>, M, Option<&mut ObservedCall>) -> anyhow::Result<R>,
    ) -> Result<Response<R>, Status> {
        let plane = self.control_plane(&request);
        let result = if let Some((scoped, mut call)) =
            ObservedCall::start(plane, kind, request.metadata())
        {
            let result = run(&scoped, request.into_inner(), Some(&mut call)).await;
            let outcome = match &result {
                Ok(_) => call.outcome,
                Err(error) => call.error_outcome(error),
            };
            call.guard.finish(outcome);
            result
        } else {
            run(plane, request.into_inner(), None).await
        };
        result
            .map(Response::new)
            .map_err(|error| error_status(&error))
    }
}

#[async_trait::async_trait]
impl<T> dapper_control_plane_server::DapperControlPlane for DapperControlPlaneHandler<T>
where
    T: DapperControlPlane + Send + Sync + 'static,
{
    async fn eval_repl(
        &self,
        request: Request<EvalRequest>,
    ) -> Result<Response<EvalResponse>, Status> {
        self.to_tonic(CallKind::Evaluate, request, async |plane, req, _| {
            let EvalRequest {
                command,
                frame_id,
                context,
            } = req;
            let response = plane
                .eval_repl(
                    &command,
                    frame_id.map(Into::into),
                    evaluate_context(context),
                )
                .await?;
            Ok(EvalResponse { response })
        })
        .await
    }

    async fn stop(&self, request: Request<StopRequest>) -> Result<Response<StopResponse>, Status> {
        self.to_tonic(CallKind::Stop, request, async |plane, _, _| {
            plane.stop().await?;
            Ok(StopResponse {})
        })
        .await
    }

    async fn threads(
        &self,
        request: Request<ThreadsRequest>,
    ) -> Result<Response<ThreadsResponse>, Status> {
        self.to_tonic(CallKind::Threads, request, async |plane, req, _| {
            let ThreadsRequest { expansion } = req;
            let cp_result = plane.threads(expansion_from_proto(expansion)).await?;
            let (result_json, context_json) = cp_result.to_json_fields()?;
            Ok(ThreadsResponse {
                result_json,
                context_json,
            })
        })
        .await
    }

    async fn stack_trace(
        &self,
        request: Request<StackTraceRequest>,
    ) -> Result<Response<StackTraceResponse>, Status> {
        self.to_tonic(CallKind::StackTrace, request, async |plane, req, _| {
            let StackTraceRequest {
                thread_id,
                start_frame,
                levels,
                expansion,
            } = req;
            let cp_result = plane
                .stack_trace(
                    thread_id.into(),
                    start_frame,
                    levels,
                    expansion_from_proto(expansion),
                )
                .await?;
            let (result_json, context_json) = cp_result.to_json_fields()?;
            Ok(StackTraceResponse {
                result_json,
                context_json,
            })
        })
        .await
    }

    async fn scopes(
        &self,
        request: Request<ScopesRequest>,
    ) -> Result<Response<ScopesResponse>, Status> {
        self.to_tonic(CallKind::Scopes, request, async |plane, req, _| {
            let ScopesRequest {
                frame_id,
                expansion,
            } = req;
            let cp_result = plane
                .scopes(frame_id.into(), expansion_from_proto(expansion))
                .await?;
            let (result_json, context_json) = cp_result.to_json_fields()?;
            Ok(ScopesResponse {
                result_json,
                context_json,
            })
        })
        .await
    }

    async fn variables(
        &self,
        request: Request<VariablesRequest>,
    ) -> Result<Response<VariablesResponse>, Status> {
        self.to_tonic(CallKind::Variables, request, async |plane, req, _| {
            let VariablesRequest {
                variables_reference,
            } = req;
            let cp_result = plane.variables(variables_reference.into()).await?;
            let (result_json, context_json) = cp_result.to_json_fields()?;
            Ok(VariablesResponse {
                result_json,
                context_json,
            })
        })
        .await
    }
    async fn navigate(
        &self,
        request: Request<NavigateRequest>,
    ) -> Result<Response<NavigateResponse>, Status> {
        self.to_tonic(CallKind::Navigate, request, async |plane, req, observed| {
            let NavigateRequest {
                thread_id,
                navigation_type,
                single_thread,
            } = req;
            let navigation_type_enum = NavigationType::try_from(navigation_type)
                .map(navigation_type_from_proto)
                .context("Invalid navigation type")?;
            let cp_result = plane
                .navigate(navigation_type_enum, thread_id.into(), single_thread)
                .await?;
            if let Some(call) = observed
                && cp_result.result.timed_out()
            {
                call.outcome = CallOutcome::TimedOut;
            }
            let (result_json, context_json) = cp_result.to_json_fields()?;
            Ok(NavigateResponse {
                result_json,
                context_json,
            })
        })
        .await
    }

    async fn set_variable(
        &self,
        request: Request<SetVariableRequest>,
    ) -> Result<Response<SetVariableResponse>, Status> {
        self.to_tonic(CallKind::SetVariable, request, async |plane, req, _| {
            let SetVariableRequest {
                variables_reference,
                name,
                value,
            } = req;
            let cp_result = plane
                .set_variable(variables_reference.into(), &name, &value)
                .await?;
            let (result_json, context_json) = cp_result.to_json_fields()?;
            Ok(SetVariableResponse {
                result_json,
                context_json,
            })
        })
        .await
    }

    async fn set_breakpoints(
        &self,
        request: Request<SetBreakpointsRequest>,
    ) -> Result<Response<SetBreakpointsResponse>, Status> {
        self.to_tonic(CallKind::SetBreakpoints, request, async |plane, req, _| {
            let SetBreakpointsRequest {
                source_path,
                clear_existing,
                breakpoints,
            } = req;
            let breakpoint_specs: Vec<SourceBreakpoint> = breakpoints
                .into_iter()
                .map(|bp| SourceBreakpoint {
                    line: bp.line,
                    column: bp.column,
                    condition: bp.condition,
                    hit_condition: bp.hit_condition,
                    log_message: bp.log_message,
                    mode: bp.mode,
                })
                .collect();
            let cp_result = plane
                .set_breakpoints(&source_path, clear_existing, &breakpoint_specs)
                .await?;
            let (result_json, context_json) = cp_result.to_json_fields()?;
            Ok(SetBreakpointsResponse {
                result_json,
                context_json,
            })
        })
        .await
    }

    async fn set_exception_breakpoints(
        &self,
        request: Request<SetExceptionBreakpointsRequest>,
    ) -> Result<Response<SetExceptionBreakpointsResponse>, Status> {
        self.to_tonic(
            CallKind::SetExceptionBreakpoints,
            request,
            async |plane, req, _| {
                let SetExceptionBreakpointsRequest {
                    filters,
                    clear_existing,
                } = req;
                let cp_result = plane
                    .set_exception_breakpoints(&filters, clear_existing)
                    .await?;
                let (result_json, context_json) = cp_result.to_json_fields()?;
                Ok(SetExceptionBreakpointsResponse {
                    result_json,
                    context_json,
                })
            },
        )
        .await
    }

    async fn send_dap_request(
        &self,
        request: Request<RawDapRequest>,
    ) -> Result<Response<RawDapResponse>, Status> {
        self.to_tonic(CallKind::Raw, request, async |plane, req, observed| {
            let RawDapRequest {
                command,
                arguments_json,
                wait_for_event,
                timeout_seconds,
            } = req;

            let arguments: Option<serde_json::Value> = if arguments_json.is_empty() {
                None
            } else {
                Some(serde_json::from_str(&arguments_json).context("Invalid JSON arguments")?)
            };

            match plane
                .send_dap_request(
                    RequestCommand::from_raw(&command, arguments),
                    wait_for_event,
                    timeout_seconds,
                )
                .await
            {
                Ok(raw_dap_result) => {
                    if let Some(call) = observed
                        && raw_dap_result.timed_out()
                    {
                        call.outcome = CallOutcome::TimedOut;
                    }
                    let response_json = serde_json::to_string(&raw_dap_result)
                        .context("Failed to serialize RawDapResult")?;
                    Ok(RawDapResponse {
                        success: true,
                        response_json,
                        error_message: String::new(),
                    })
                }
                // Classified errors fail the call itself so their
                // `dapper-error-kind` metadata reaches the client.
                Err(e) if ErrorKind::of(&e).is_some() => Err(e),
                Err(e) => {
                    if let Some(call) = observed {
                        call.outcome = call.error_outcome(&e);
                    }
                    Ok(RawDapResponse {
                        success: false,
                        response_json: String::new(),
                        error_message: format!("{:#}", e),
                    })
                }
            }
        })
        .await
    }

    async fn capabilities(
        &self,
        request: Request<CapabilitiesRequest>,
    ) -> Result<Response<CapabilitiesResponse>, Status> {
        self.to_tonic(CallKind::Capabilities, request, async |plane, _, _| {
            let result = plane.capabilities().await?;
            // Dual-write while older clients are still deployed: they only read
            // `capabilities_json`, and treat empty as "not yet available". Stop
            // populating it once every deployed dapper reads `result_json`.
            let capabilities_json = match &result.result.0 {
                Some(capabilities) => serde_json::to_string(capabilities)?,
                None => String::new(),
            };
            let (result_json, context_json) = result.to_json_fields()?;
            Ok(CapabilitiesResponse {
                capabilities_json,
                result_json,
                context_json,
            })
        })
        .await
    }

    async fn status(
        &self,
        request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        self.to_tonic(CallKind::Status, request, async |plane, _, _| {
            let cp_result = plane.status().await?;
            let (result_json, context_json) = cp_result.to_json_fields()?;
            Ok(StatusResponse {
                result_json,
                context_json,
            })
        })
        .await
    }
}

/// Metadata `to_tonic` attaches to an error status to classify it. Metadata,
/// not a distinct status code, so clients built before a kind existed still
/// read the error text unchanged.
const ERROR_KIND_KEY: &str = "dapper-error-kind";

/// Metadata carrying the override token, when a call presents one.
const OVERRIDE_TOKEN_KEY: &str = "dapper-override-token";

/// How `to_tonic` classifies an error, as its [`ERROR_KIND_KEY`] value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumString, IntoStaticStr)]
#[strum(serialize_all = "kebab-case")]
enum ErrorKind {
    /// The debug adapter rejected the request ([`DapRequestRejected`]).
    DapRequestRejected,
    /// The session's access policy does not allow the call ([`NotPermitted`]).
    OperationNotPermitted,
    SessionMismatch,
}

impl ErrorKind {
    fn status(self, message: impl Into<String>) -> Status {
        let code = match self {
            Self::SessionMismatch => Code::FailedPrecondition,
            Self::DapRequestRejected | Self::OperationNotPermitted => Code::Unknown,
        };
        let mut metadata = MetadataMap::new();
        metadata.insert(ERROR_KIND_KEY, MetadataValue::from_static(self.into()));
        Status::with_metadata(code, message, metadata)
    }

    fn from_status(status: &Status) -> Option<Self> {
        status
            .metadata()
            .get(ERROR_KIND_KEY)?
            .to_str()
            .ok()?
            .parse()
            .ok()
    }

    fn of(e: &anyhow::Error) -> Option<Self> {
        if e.is::<DapRequestRejected>() {
            Some(Self::DapRequestRejected)
        } else if e.is::<NotPermitted>() {
            Some(Self::OperationNotPermitted)
        } else {
            None
        }
    }
}

/// A control-plane call failed because the debug adapter rejected the request
/// it made ([`DapRequestRejected`] on the server side), so callers can tell
/// the debugger refusing a request apart from Dapper failing to answer it.
/// Displays the server's full error text.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct RejectedByDebugger(String);

/// A control-plane call failed because the session's access policy does not
/// allow it ([`NotPermitted`] on the server side). Displays the server's full
/// error text, which names what the call needs and what the policy allows.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DeniedByAccessPolicy(String);

const MAX_STATUS_MESSAGE_BYTES: usize = 8 * 1024;
const STATUS_TRUNCATION_SUFFIX: &str = "...";

/// Byte length of `b` after gRPC HTTP/2 `grpc-message` percent-encoding, where
/// printable ASCII bytes (`0x20..=0x7E`) except `%` pass through verbatim and
/// every other byte expands to `%XX` (3 bytes).
fn grpc_message_encoded_byte_len(b: u8) -> usize {
    if (0x20..=0x7E).contains(&b) && b != b'%' {
        1
    } else {
        3
    }
}

fn grpc_message_encoded_len(s: &str) -> usize {
    s.bytes().map(grpc_message_encoded_byte_len).sum()
}

fn cap_status_message(message: String) -> String {
    if grpc_message_encoded_len(&message) <= MAX_STATUS_MESSAGE_BYTES {
        return message;
    }
    let limit =
        MAX_STATUS_MESSAGE_BYTES.saturating_sub(grpc_message_encoded_len(STATUS_TRUNCATION_SUFFIX));
    let mut encoded = 0usize;
    let mut cut = 0usize;
    let mut buf = [0u8; 4];
    for (idx, ch) in message.char_indices() {
        let ch_encoded: usize = ch
            .encode_utf8(&mut buf)
            .bytes()
            .map(grpc_message_encoded_byte_len)
            .sum();
        if encoded + ch_encoded > limit {
            break;
        }
        encoded += ch_encoded;
        cut = idx + ch.len_utf8();
    }
    let mut capped = String::with_capacity(cut + STATUS_TRUNCATION_SUFFIX.len());
    capped.push_str(&message[..cut]);
    capped.push_str(STATUS_TRUNCATION_SUFFIX);
    capped
}

/// The `Unknown` status carrying `e`'s text (capped so long debugger errors
/// cannot overflow HTTP/2 trailer header limits), classified with
/// [`ERROR_KIND_KEY`] when it is of an [`ErrorKind`].
fn error_status(e: &anyhow::Error) -> Status {
    let message = cap_status_message(format!("{e:#}"));
    let Some(kind) = ErrorKind::of(e) else {
        return Status::unknown(message);
    };
    kind.status(message)
}

/// The evaluate context an `EvalRequest` names. A client that predates the
/// field sends none and gets the REPL, as it always did.
fn evaluate_context(name: Option<String>) -> EvaluateContext {
    let Some(name) = name else {
        return EvaluateContext::Repl;
    };
    serde_json::from_value(serde_json::Value::String(name))
        .expect("should parse any name: one DAP does not list is `Other`")
}

/// Unwraps the error text `to_tonic` sends as an `Unknown` status, as the
/// error type of its [`ErrorKind`] when it is classified as one. Any other
/// status (e.g. a local transport failure, which has a source) keeps tonic's
/// rendering.
fn status_error(status: Status) -> anyhow::Error {
    if status.code() != Code::Unknown || status.source().is_some() || status.message().is_empty() {
        return anyhow::Error::new(status);
    }
    let message = status.message().to_owned();
    match ErrorKind::from_status(&status) {
        Some(ErrorKind::DapRequestRejected) => anyhow::Error::new(RejectedByDebugger(message)),
        Some(ErrorKind::OperationNotPermitted) => anyhow::Error::new(DeniedByAccessPolicy(message)),
        Some(ErrorKind::SessionMismatch) | None => anyhow::Error::msg(message),
    }
}

/// Whether the proxy rejected the call because a different debug session owns the port.
pub fn is_session_mismatch(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Status>().is_some_and(|status| {
        status.code() == Code::FailedPrecondition
            && ErrorKind::from_status(status) == Some(ErrorKind::SessionMismatch)
    })
}

/// Whether `err` is a post-connect gRPC transport disconnect (e.g. a pre-drain
/// proxy that exited before flushing its `stop` reply), as distinct from a
/// policy refusal, debugger rejection, server-returned error, deadline/cancel
/// status, connect failure, or protocol error.
pub fn is_transport_disconnect(err: &anyhow::Error) -> bool {
    let Some(status) = err.chain().find_map(|cause| cause.downcast_ref::<Status>()) else {
        return false;
    };
    if !matches!(status.code(), Code::Unknown | Code::Unavailable) || status.source().is_none() {
        return false;
    }
    if err
        .chain()
        .any(|cause| cause.is::<ConnectError>() || cause.is::<TimeoutExpired>())
    {
        return false;
    }
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::UnexpectedEof
            )
        })
    })
}

/// Upper bound on a decoded control-plane response. Tonic's 4 MiB default
/// rejects legitimately large debugger output such as `thread backtrace all`.
const MAX_DECODING_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

type GrpcClient = dapper_control_plane_client::DapperControlPlaneClient<
    InterceptedService<Channel, CallMetadataInterceptor>,
>;

fn control_plane_client(channel: Channel, interceptor: CallMetadataInterceptor) -> GrpcClient {
    dapper_control_plane_client::DapperControlPlaneClient::with_interceptor(channel, interceptor)
        .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE)
}

/// Attaches the target identity, override token and call information to each RPC.
#[derive(Clone, Default)]
struct CallMetadataInterceptor {
    expected_session: Option<BinaryMetadataValue>,
    override_token: Option<MetadataValue<Ascii>>,
    call_info: crate::CallInfo,
}

impl CallMetadataInterceptor {
    fn with_override_token(mut self, token: &OverrideToken) -> Self {
        let mut value = MetadataValue::try_from(token.expose())
            .expect("an override token should be visible ASCII, which metadata accepts");
        value.set_sensitive(true);
        self.override_token = Some(value);
        self
    }

    fn with_call_info(mut self, call_info: crate::CallInfo) -> Self {
        self.call_info = call_info;
        self
    }
}

impl Interceptor for CallMetadataInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        if let Some(token) = &self.override_token {
            request
                .metadata_mut()
                .insert(OVERRIDE_TOKEN_KEY, token.clone());
        }
        if let Some(id) = &self.expected_session {
            request
                .metadata_mut()
                .insert_bin(EXPECTED_SESSION_KEY, id.clone());
        }
        self.call_info.attach(request.metadata_mut());
        Ok(request)
    }
}

struct CachedConnection {
    channel: Channel,
    port: u16,
}

/// Resolve a unique session from a list of candidates produced by auto-discovery.
///
/// On success, the returned `SessionInfo` has `control_plane_port == Some(_)`.
/// Errors when the list is empty (no active sessions), when the sole candidate
/// has no control port, or when more than one candidate remains (ambiguous —
/// same-scope multi-session like dual-attach). The caller is expected to
/// disambiguate explicitly via `--control-port` (deterministic) or a tighter
/// `--scope-id` filter.
///
/// `extra_hint`, when present and non-empty, is inserted into the ambiguity
/// message immediately before the candidate list so callers like the MCP
/// handler can mention call-site-specific disambiguation paths (e.g. per-call
/// `session_id`).
pub fn resolve_unique_session(
    sessions: Vec<SessionInfo>,
    scope_id: &Option<ScopeId>,
    extra_hint: Option<&str>,
) -> anyhow::Result<SessionInfo> {
    use std::fmt::Write as _;

    let scope_clause = ScopeId::clause(scope_id.as_ref());
    match sessions.len() {
        0 => Err(anyhow::anyhow!(
            "No active debug sessions found{}.",
            scope_clause
        )),
        1 => {
            let session = sessions.into_iter().next().expect("len == 1");
            if session.control_plane_port.is_none() {
                return Err(anyhow::anyhow!(
                    "Active debug session '{}'{} has no control port.",
                    session.session_id,
                    scope_clause
                ));
            }
            Ok(session)
        }
        n => {
            // Parent-preferring: a child session in the parent's scope must not
            // break zero-config auto-discovery, so target the unique root
            // (`parent_session_id == None`); children need an explicit
            // --control-port/session_id. Only "exactly one parentless session"
            // is checked, not that the others descend from it — fine in practice
            // (a child spawns into its parent's scope); fall through otherwise.
            if sessions
                .iter()
                .filter(|s| s.parent_session_id.is_none())
                .count()
                == 1
            {
                let root = sessions
                    .into_iter()
                    .find(|s| s.parent_session_id.is_none())
                    .expect("exactly one root session");
                if root.control_plane_port.is_none() {
                    return Err(anyhow::anyhow!(
                        "Root debug session '{}'{} has no control port.",
                        root.session_id,
                        scope_clause
                    ));
                }
                return Ok(root);
            }

            let scope_id_hint = if scope_id.is_none() {
                " (or --scope-id, if it narrows to one)"
            } else {
                ""
            };
            let extra = extra_hint
                .filter(|h| !h.is_empty())
                .map(|h| format!(" {h}"))
                .unwrap_or_default();
            let mut msg = format!(
                "Multiple active debug sessions found{scope_clause} ({n}); auto-discovery is ambiguous. \
                 Pass --control-port to target a specific session{scope_id_hint}.{extra} Active candidates:"
            );
            for session in &sessions {
                let port_str = session
                    .control_plane_port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let scope_str = session
                    .scope_id
                    .as_ref()
                    .map_or(String::new(), |s| format!(" scope='{}'", s));
                // Writing into a String is infallible.
                let _ = write!(
                    msg,
                    "\n  - session '{}' port={}{}",
                    session.session_id, port_str, scope_str
                );
            }
            Err(anyhow::anyhow!(msg))
        }
    }
}

/// Proto <-> domain conversions for `NavigationType`. Free functions: both
/// types are foreign to this crate (proto from dapper_control_proto, domain
/// from dapper_session), so `From` impls would violate the orphan rule.
fn navigation_type_from_proto(
    proto: dapper_control_proto::NavigationType,
) -> dapper_session::NavigationType {
    use dapper_control_proto::NavigationType as P;
    use dapper_session::NavigationType as N;
    match proto {
        P::StepIn => N::StepIn,
        P::StepOver => N::StepOver,
        P::StepOut => N::StepOut,
        P::Continue => N::Continue,
        P::Pause => N::Pause,
        P::StepBack => N::StepBack,
        P::ReverseContinue => N::ReverseContinue,
    }
}

fn navigation_type_to_proto(
    navigation_type: dapper_session::NavigationType,
) -> dapper_control_proto::NavigationType {
    use dapper_control_proto::NavigationType as P;
    use dapper_session::NavigationType as N;
    match navigation_type {
        N::StepIn => P::StepIn,
        N::StepOver => P::StepOver,
        N::StepOut => P::StepOut,
        N::Continue => P::Continue,
        N::Pause => P::Pause,
        N::StepBack => P::StepBack,
        N::ReverseContinue => P::ReverseContinue,
    }
}

/// Proto <-> domain conversions for `Expansion`, free functions for the same
/// orphan-rule reason. A gate the caller left unset, as a client predating it
/// does, allows the expansion.
fn expansion_from_proto(proto: Option<ProtoExpansion>) -> Expansion {
    let Some(proto) = proto else {
        return Expansion::ALL;
    };
    Expansion {
        stack_trace: proto.stack_trace.unwrap_or(true),
        scopes: proto.scopes.unwrap_or(true),
        locals: proto.locals.unwrap_or(true),
    }
}

fn expansion_to_proto(expansion: Expansion) -> ProtoExpansion {
    let Expansion {
        stack_trace,
        scopes,
        locals,
    } = expansion;
    ProtoExpansion {
        stack_trace: Some(stack_trace),
        scopes: Some(scopes),
        locals: Some(locals),
    }
}

/// How the client locates the control plane: an exact port, or discovery of
/// the unique active session from a store, re-resolved on each call.
#[derive(Debug, Clone)]
enum ClientTarget {
    Port {
        port: Port,
        session_id: Option<SessionId>,
    },
    Discover {
        store: SessionStore,
        scope_id: Option<ScopeId>,
    },
}

#[derive(Clone)]
pub struct DapperControlPlaneClient {
    target: ClientTarget,
    /// Cached gRPC channel for connection reuse. Invalidated when port changes.
    cached_connection: Arc<Mutex<Option<CachedConnection>>>,
    interceptor: CallMetadataInterceptor,
}

/// Connection timeout for control-plane gRPC endpoints.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

impl DapperControlPlaneClient {
    /// A client for the control plane listening on a known port.
    pub fn for_port(port: Port) -> Self {
        Self::with_target(ClientTarget::Port {
            port,
            session_id: None,
        })
    }

    /// Whether calls target just a port, without checking the debug session identity.
    pub fn is_port_only(&self) -> bool {
        matches!(
            self.target,
            ClientTarget::Port {
                session_id: None,
                ..
            }
        )
    }

    /// A client for a debug session resolved to `port`. A proxy supporting
    /// target checks rejects the call if another session has taken the port.
    pub fn for_session(port: Port, id: &SessionId) -> Self {
        Self::with_target(ClientTarget::Port {
            port,
            session_id: Some(id.clone()),
        })
    }

    /// A client that discovers the unique active session in `store`
    /// (optionally narrowed by `scope_id`) and targets its control plane.
    pub fn discover(store: SessionStore, scope_id: Option<ScopeId>) -> Self {
        Self::with_target(ClientTarget::Discover { store, scope_id })
    }

    fn with_target(target: ClientTarget) -> Self {
        Self {
            target,
            cached_connection: Arc::new(Mutex::new(None)),
            interceptor: CallMetadataInterceptor::default(),
        }
    }

    /// This client with every call carrying `token`, so the session's access
    /// policy does not apply to it.
    pub fn with_override_token(self, token: &OverrideToken) -> Self {
        Self {
            interceptor: self.interceptor.with_override_token(token),
            ..self
        }
    }

    /// A handle sharing this client's cached connection whose calls carry
    /// `info` in gRPC metadata.
    pub fn with_call_info(&self, info: crate::CallInfo) -> Self {
        Self {
            target: self.target.clone(),
            cached_connection: Arc::clone(&self.cached_connection),
            interceptor: self.interceptor.clone().with_call_info(info),
        }
    }

    fn discover_port(
        store: &SessionStore,
        scope_id: &Option<ScopeId>,
    ) -> anyhow::Result<(Port, Option<SessionId>)> {
        let sessions: Vec<SessionInfo> = store.iter_active_sessions(scope_id.clone()).collect();
        let session = resolve_unique_session(sessions, scope_id, None)?;
        let port = session
            .control_plane_port
            .expect("resolve_unique_session guarantees control_plane_port is Some");
        Ok((port, Some(session.session_id)))
    }

    #[cfg(test)]
    pub(crate) fn resolve_port(&self) -> anyhow::Result<(Port, Option<SessionId>)> {
        match &self.target {
            ClientTarget::Port { port, session_id } => Ok((*port, session_id.clone())),
            ClientTarget::Discover { store, scope_id } => Self::discover_port(store, scope_id),
        }
    }

    fn lock_cache(&self) -> MutexGuard<'_, Option<CachedConnection>> {
        self.cached_connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn get_client(&self) -> anyhow::Result<GrpcClient> {
        let (port, proxy_session_id) = match &self.target {
            ClientTarget::Port { port, session_id } => (*port, session_id.clone()),
            ClientTarget::Discover { store, scope_id } => {
                let store = store.clone();
                let scope_id = scope_id.clone();
                tokio::task::spawn_blocking(move || Self::discover_port(&store, &scope_id))
                    .await
                    .context("session discovery task failed")??
            }
        };

        // Check-and-insert under one lock so concurrent cold calls share a
        // single lazy Channel rather than racing to create duplicates.
        let (channel, created) = {
            let mut cache = self.lock_cache();
            if let Some(cached) = cache.as_ref()
                && cached.port == port.get()
            {
                (cached.channel.clone(), false)
            } else {
                let channel = Endpoint::try_from(format!("http://127.0.0.1:{}", port.get()))?
                    .connect_timeout(CONNECT_TIMEOUT)
                    .connect_lazy();
                *cache = Some(CachedConnection {
                    channel: channel.clone(),
                    port: port.get(),
                });
                (channel, true)
            }
        };

        if created {
            tracing::info!(
                port = port.get(),
                proxy_session_id = proxy_session_id.as_ref().map(|s| s.as_str()).unwrap_or(""),
                "Establishing gRPC connection to control plane"
            );
        }

        let mut interceptor = self.interceptor.clone();
        if let Some(id) = proxy_session_id {
            interceptor.expected_session =
                Some(BinaryMetadataValue::from_bytes(id.as_str().as_bytes()));
        }
        Ok(control_plane_client(channel, interceptor))
    }
}

#[async_trait::async_trait]
impl DapperControlPlane for DapperControlPlaneClient {
    async fn eval_repl(
        &self,
        command: &str,
        frame_id: Option<FrameId>,
        context: EvaluateContext,
    ) -> anyhow::Result<String> {
        let mut client = self.get_client().await?;
        let EvalResponse { response } = client
            .eval_repl(EvalRequest {
                command: command.to_owned(),
                frame_id: frame_id.map(Into::into),
                context: Some(context.to_string()),
            })
            .await
            .map_err(status_error)?
            .into_inner();
        Ok(response)
    }

    async fn stop(&self) -> anyhow::Result<()> {
        let mut client = self.get_client().await?;
        client.stop(StopRequest {}).await.map_err(status_error)?;
        Ok(())
    }

    async fn threads(
        &self,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<dapper_session::ThreadsResult>> {
        let mut client = self.get_client().await?;
        let resp = client
            .threads(ThreadsRequest {
                expansion: Some(expansion_to_proto(expansion)),
            })
            .await
            .map_err(status_error)?
            .into_inner();
        ControlPlaneResult::from_proto_fields(resp.result_json, resp.context_json)
    }

    async fn stack_trace(
        &self,
        thread_id: ThreadId,
        start_frame: Option<i64>,
        levels: Option<i64>,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<dapper_session::StackTraceResult>> {
        let mut client = self.get_client().await?;
        let resp = client
            .stack_trace(StackTraceRequest {
                thread_id: thread_id.into(),
                start_frame,
                levels,
                expansion: Some(expansion_to_proto(expansion)),
            })
            .await
            .map_err(status_error)?
            .into_inner();
        ControlPlaneResult::from_proto_fields(resp.result_json, resp.context_json)
    }

    async fn scopes(
        &self,
        frame_id: FrameId,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<dapper_session::ScopesResult>> {
        let mut client = self.get_client().await?;
        let resp = client
            .scopes(ScopesRequest {
                frame_id: frame_id.into(),
                expansion: Some(expansion_to_proto(expansion)),
            })
            .await
            .map_err(status_error)?
            .into_inner();
        ControlPlaneResult::from_proto_fields(resp.result_json, resp.context_json)
    }

    async fn variables(
        &self,
        variables_reference: VariablesReference,
    ) -> anyhow::Result<ControlPlaneResult<dapper_session::VariablesResult>> {
        let mut client = self.get_client().await?;
        let resp = client
            .variables(VariablesRequest {
                variables_reference: variables_reference.into(),
            })
            .await
            .map_err(status_error)?
            .into_inner();
        ControlPlaneResult::from_proto_fields(resp.result_json, resp.context_json)
    }

    async fn navigate(
        &self,
        navigation_type: dapper_session::NavigationType,
        thread_id: ThreadId,
        single_thread: Option<bool>,
    ) -> anyhow::Result<ControlPlaneResult<dapper_session::NavigationResult>> {
        let mut client = self.get_client().await?;
        let proto_navigation_type = navigation_type_to_proto(navigation_type);

        let resp = client
            .navigate(NavigateRequest {
                thread_id: thread_id.into(),
                navigation_type: proto_navigation_type as i32,
                single_thread,
            })
            .await
            .map_err(status_error)?
            .into_inner();
        ControlPlaneResult::from_proto_fields(resp.result_json, resp.context_json)
    }

    async fn set_variable(
        &self,
        variables_reference: VariablesReference,
        name: &str,
        value: &str,
    ) -> anyhow::Result<ControlPlaneResult<dapper_session::SetVariableResult>> {
        let mut client = self.get_client().await?;
        let resp = client
            .set_variable(SetVariableRequest {
                variables_reference: variables_reference.into(),
                name: name.to_owned(),
                value: value.to_owned(),
            })
            .await
            .map_err(status_error)?
            .into_inner();
        ControlPlaneResult::from_proto_fields(resp.result_json, resp.context_json)
    }

    async fn set_breakpoints(
        &self,
        source_path: &str,
        clear_existing: bool,
        breakpoint_specs: &[SourceBreakpoint],
    ) -> anyhow::Result<ControlPlaneResult<dapper_session::SetBreakpointsResult>> {
        let mut client = self.get_client().await?;
        let breakpoints: Vec<dapper_control_proto::SourceBreakpoint> = breakpoint_specs
            .iter()
            .map(|bp| dapper_control_proto::SourceBreakpoint {
                line: bp.line,
                condition: bp.condition.clone(),
                hit_condition: bp.hit_condition.clone(),
                log_message: bp.log_message.clone(),
                column: bp.column,
                mode: bp.mode.clone(),
            })
            .collect();
        let resp = client
            .set_breakpoints(SetBreakpointsRequest {
                source_path: source_path.to_owned(),
                clear_existing,
                breakpoints,
            })
            .await
            .map_err(status_error)?
            .into_inner();
        ControlPlaneResult::from_proto_fields(resp.result_json, resp.context_json)
    }

    async fn set_exception_breakpoints(
        &self,
        filters: &[String],
        clear_existing: bool,
    ) -> anyhow::Result<ControlPlaneResult<dapper_session::SetExceptionBreakpointsResult>> {
        let mut client = self.get_client().await?;
        let resp = client
            .set_exception_breakpoints(SetExceptionBreakpointsRequest {
                filters: filters.to_vec(),
                clear_existing,
            })
            .await
            .map_err(status_error)?
            .into_inner();
        ControlPlaneResult::from_proto_fields(resp.result_json, resp.context_json)
    }

    async fn send_dap_request(
        &self,
        command: RequestCommand,
        wait_for_event: bool,
        timeout_seconds: u64,
    ) -> anyhow::Result<dapper_session::RawDapResult> {
        let mut client = self.get_client().await?;

        let (command, arguments) = command
            .into_raw()
            .context("Failed to serialize the DAP request")?;
        let arguments_json = match arguments {
            Some(v) => v.to_string(),
            None => String::new(),
        };

        let RawDapResponse {
            success,
            response_json,
            error_message,
        } = client
            .send_dap_request(RawDapRequest {
                command,
                arguments_json,
                wait_for_event,
                timeout_seconds,
            })
            .await
            .map_err(status_error)?
            .into_inner();

        if success {
            serde_json::from_str(&response_json).context("Failed to deserialize RawDapResult")
        } else {
            Err(anyhow::anyhow!(error_message))
        }
    }

    async fn capabilities(&self) -> anyhow::Result<ControlPlaneResult<CapabilitiesResult>> {
        let mut client = self.get_client().await?;
        let CapabilitiesResponse {
            capabilities_json,
            result_json,
            context_json,
        } = client
            .capabilities(CapabilitiesRequest {})
            .await
            .map_err(status_error)?
            .into_inner();

        // A proxy predating `result_json` fills only the legacy field. An
        // adapter that has not initialized yet still yields a non-empty
        // `result_json` (`null`), so this only matches the older proxy.
        if result_json.is_empty() {
            let capabilities = match capabilities_json.is_empty() {
                true => None,
                false => Some(
                    serde_json::from_str(&capabilities_json)
                        .context("Failed to parse capabilities_json")?,
                ),
            };
            return Ok(ControlPlaneResult {
                result: CapabilitiesResult(capabilities),
                context: None,
            });
        }

        ControlPlaneResult::from_proto_fields(result_json, context_json)
    }

    async fn status(&self) -> anyhow::Result<ControlPlaneResult<dapper_session::StatusResult>> {
        let mut client = self.get_client().await?;
        let resp = client
            .status(StatusRequest {})
            .await
            .map_err(status_error)?
            .into_inner();
        ControlPlaneResult::from_proto_fields(resp.result_json, resp.context_json)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    use dapper_access::Operation;
    use dapper_access::Preset;
    use dapper_control_proto::dapper_control_plane_server::DapperControlPlane as _;
    use dapper_dap_protocol::data_types::Scope;
    use dapper_dap_protocol::data_types::StackFrame;
    use dapper_dap_protocol::data_types::Thread;
    use dapper_dap_protocol::data_types::Variable;
    use dapper_dap_protocol::enums::ScopePresentationHint;
    use dapper_dap_protocol::responses::ThreadsResponseBody;
    use dapper_session::SessionInfo;
    use dapper_session::observation::Labels;
    use enumset::EnumSet;
    use prost::Message;
    use tokio::sync::Notify;

    use super::*;
    use crate::test_log::logged_by;

    #[test]
    fn navigation_type_proto_round_trip_preserves_variants() {
        use dapper_session::NavigationType as N;
        for navigation_type in [
            N::StepIn,
            N::StepOver,
            N::StepOut,
            N::Continue,
            N::Pause,
            N::StepBack,
            N::ReverseContinue,
        ] {
            assert_eq!(
                navigation_type_from_proto(navigation_type_to_proto(navigation_type)),
                navigation_type,
                "proto round trip should preserve the variant"
            );
        }
    }

    const FAILING_EVAL_COMMAND: &str = "fail";
    const FAILING_EVAL_ERROR: &str = "evaluation failed\nNameError: name 'x' is not defined";
    const LARGE_EVAL_COMMAND: &str = "thread backtrace all";
    /// Larger than tonic's default 4 MiB decoding limit.
    const LARGE_EVAL_LEN: usize = 5 * 1024 * 1024;

    #[derive(Debug, PartialEq, Eq)]
    struct Observation {
        kind: CallKind,
        labels: Labels,
        overridden: bool,
        outcome: CallOutcome,
    }

    #[derive(Clone)]
    struct TestServer {
        observer: Option<mpsc::Sender<Observation>>,
        stop_was_called: Arc<AtomicBool>,
        breakpoint_specs: Arc<Mutex<Vec<SourceBreakpoint>>>,
        /// The `Expansion` each threads/stack_trace/scopes call received.
        expansions: Arc<Mutex<Vec<Expansion>>>,
        stop_gate: Option<StopGate>,
    }

    /// Holds a `stop` call open: it signals `entered`, then waits for `release`.
    #[derive(Clone, Default)]
    struct StopGate {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl TestServer {
        fn new(stop_was_called: Arc<AtomicBool>) -> Self {
            TestServer {
                observer: None,
                stop_was_called,
                breakpoint_specs: Arc::new(Mutex::new(Vec::new())),
                expansions: Arc::new(Mutex::new(Vec::new())),
                stop_gate: None,
            }
        }

        fn observing() -> (Self, mpsc::Receiver<Observation>) {
            let (tx, rx) = mpsc::channel();
            let server = Self {
                observer: Some(tx),
                ..Self::new(Arc::default())
            };
            (server, rx)
        }

        fn with_stop_gate(self, stop_gate: StopGate) -> Self {
            TestServer {
                stop_gate: Some(stop_gate),
                ..self
            }
        }

        fn record_expansion(&self, expansion: Expansion) {
            self.expansions
                .lock()
                .expect("expansion recorder mutex should not be poisoned")
                .push(expansion);
        }
    }
    #[async_trait::async_trait]
    impl DapperControlPlane for TestServer {
        fn observation_enabled(&self) -> bool {
            self.observer.is_some()
        }

        fn observe_call(
            &self,
            kind: CallKind,
            labels: Labels,
            overridden: bool,
        ) -> Option<(Self, CallGuard)> {
            let mut scoped = self.clone();
            let tx = scoped
                .observer
                .take()
                .expect("disabled calls must skip the hook");
            let guard = CallGuard::new(move |outcome| {
                tx.send(Observation {
                    kind,
                    labels,
                    overridden,
                    outcome,
                })
                .unwrap();
            });
            Some((scoped, guard))
        }

        async fn eval_repl(
            &self,
            command: &str,
            frame_id: Option<FrameId>,
            context: EvaluateContext,
        ) -> anyhow::Result<String> {
            if command == FAILING_EVAL_COMMAND {
                anyhow::bail!(FAILING_EVAL_ERROR);
            }
            if command == LARGE_EVAL_COMMAND {
                return Ok("x".repeat(LARGE_EVAL_LEN));
            }
            let context = match context {
                EvaluateContext::Repl => String::new(),
                other => format!(" in {other}"),
            };
            match frame_id {
                Some(fid) => Ok(format!("eval result for: {command} (frame {fid}){context}")),
                None => Ok(format!("eval result for: {command}{context}")),
            }
        }

        async fn stop(&self) -> anyhow::Result<()> {
            assert!(self.observer.is_none(), "must use the scoped control plane");
            self.stop_was_called.store(true, Ordering::Relaxed);
            if let Some(gate) = &self.stop_gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            Ok(())
        }

        async fn threads(
            &self,
            expansion: Expansion,
        ) -> anyhow::Result<ControlPlaneResult<dapper_session::ThreadsResult>> {
            self.record_expansion(expansion);
            Ok(ControlPlaneResult {
                result: dapper_session::ThreadsResult {
                    threads: vec![Thread {
                        id: 1.into(),
                        name: "MainThread".to_string(),
                    }],
                    ..Default::default()
                },
                context: Some(dapper_session::ResponseContext {
                    session: Some(SessionInfo {
                        session_id: "test-session".into(),
                        session_type: Some("debugpy".to_string()),
                        pid: 0,
                        control_plane_port: None,
                        started_at: 0,
                        command_line_args: vec![],
                        current_working_directory: None,
                        scope_id: None,
                        request_type: None,
                        program_path: None,
                        debuggee_process_id: None,
                        debugger_args: None,
                        parent_session_id: None,
                    }),
                    output: dapper_session::BufferedOutput {
                        head: vec![dapper_session::OutputEvent {
                            output: "charging card 4111\n".to_string(),
                            ..Default::default()
                        }],
                        total_count: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            })
        }

        async fn stack_trace(
            &self,
            thread_id: ThreadId,
            _start_frame: Option<i64>,
            _levels: Option<i64>,
            expansion: Expansion,
        ) -> anyhow::Result<ControlPlaneResult<dapper_session::StackTraceResult>> {
            self.record_expansion(expansion);
            Ok(ControlPlaneResult {
                result: dapper_session::StackTraceResult {
                    stack_frames: vec![StackFrame {
                        id: 10.into(),
                        name: "main_entry".to_string(),
                        ..Default::default()
                    }],
                    thread_id,
                    ..Default::default()
                },
                context: None,
            })
        }

        async fn scopes(
            &self,
            frame_id: FrameId,
            expansion: Expansion,
        ) -> anyhow::Result<ControlPlaneResult<dapper_session::ScopesResult>> {
            self.record_expansion(expansion);
            Ok(ControlPlaneResult {
                result: dapper_session::ScopesResult {
                    scopes: vec![Scope {
                        name: "Locals".to_string(),
                        presentation_hint: Some(ScopePresentationHint::Locals),
                        variables_reference: 10.into(),
                        ..Default::default()
                    }],
                    frame_id,
                    ..Default::default()
                },
                context: None,
            })
        }

        async fn variables(
            &self,
            variables_reference: VariablesReference,
        ) -> anyhow::Result<ControlPlaneResult<dapper_session::VariablesResult>> {
            Ok(ControlPlaneResult {
                result: dapper_session::VariablesResult {
                    variables: vec![Variable {
                        name: "x".to_string(),
                        value: "42".to_string(),
                        ..Default::default()
                    }],
                    variables_reference,
                    ..Default::default()
                },
                context: None,
            })
        }

        async fn navigate(
            &self,
            navigation_type: dapper_session::NavigationType,
            _thread_id: ThreadId,
            _single_thread: Option<bool>,
        ) -> anyhow::Result<ControlPlaneResult<dapper_session::NavigationResult>> {
            Ok(ControlPlaneResult {
                result: dapper_session::NavigationResult {
                    result: if navigation_type == dapper_session::NavigationType::Pause {
                        dapper_session::NavigateResult::TimedOut {
                            timeout_seconds: Some(1),
                        }
                    } else {
                        dapper_session::NavigateResult::CommandExecuted
                    },
                    navigation_type,
                    extra: Default::default(),
                },
                context: None,
            })
        }

        async fn set_variable(
            &self,
            _variables_reference: VariablesReference,
            name: &str,
            _value: &str,
        ) -> anyhow::Result<ControlPlaneResult<dapper_session::SetVariableResult>> {
            Ok(ControlPlaneResult {
                result: dapper_session::SetVariableResult {
                    name: name.to_string(),
                    ..Default::default()
                },
                context: None,
            })
        }

        async fn set_breakpoints(
            &self,
            source_path: &str,
            clear_existing: bool,
            breakpoint_specs: &[SourceBreakpoint],
        ) -> anyhow::Result<ControlPlaneResult<dapper_session::SetBreakpointsResult>> {
            *self
                .breakpoint_specs
                .lock()
                .expect("breakpoint recorder mutex should not be poisoned") =
                breakpoint_specs.to_vec();
            let breakpoints = breakpoint_specs
                .iter()
                .map(|bp| dapper_session::BreakpointInfo {
                    line: bp.line,
                    verified: true,
                    ..Default::default()
                })
                .collect::<Vec<_>>();
            let new_count = breakpoints.len();
            let existing_count = if clear_existing { 0 } else { 1 };
            Ok(ControlPlaneResult {
                result: dapper_session::SetBreakpointsResult {
                    source_path: source_path.to_string(),
                    breakpoints,
                    new_count,
                    existing_count,
                    ..Default::default()
                },
                context: None,
            })
        }

        async fn set_exception_breakpoints(
            &self,
            filters: &[String],
            _clear_existing: bool,
        ) -> anyhow::Result<ControlPlaneResult<dapper_session::SetExceptionBreakpointsResult>>
        {
            // Stateless mock: pretend nothing was previously installed.
            // Every requested filter is "new"; nothing was "existing". The
            // gRPC end-to-end test asserts these values against the
            // request shape, not against any stateful merge logic, and
            // intentionally doesn't model intra-request dedup either —
            // that contract is unit-tested in
            // `dapper_proxy_server::client::tests::merge_exception_filters_*`.
            let installed = filters
                .iter()
                .map(|f| dapper_session::ExceptionFilterEntry {
                    filter: f.clone(),
                    condition: None,
                })
                .collect::<Vec<_>>();
            let new_count = filters.len();
            let existing_count = 0;
            Ok(ControlPlaneResult {
                result: dapper_session::SetExceptionBreakpointsResult {
                    installed,
                    new_count,
                    existing_count,
                    ..Default::default()
                },
                context: None,
            })
        }

        async fn send_dap_request(
            &self,
            command: RequestCommand,
            wait_for_event: bool,
            timeout_seconds: u64,
        ) -> anyhow::Result<dapper_session::RawDapResult> {
            let body = match command {
                RequestCommand::Pause(_) => dapper_dap_protocol::responses::ResponseBody::Pause,
                RequestCommand::ReadMemory(args) if args.memory_reference == "0x0" => {
                    return Err(DapRequestRejected {
                        command: "readMemory".to_owned(),
                        message: "cannot read null address".to_owned(),
                    }
                    .into());
                }
                RequestCommand::Unknown(u) if u.command == "unclassifiedError" => {
                    anyhow::bail!("internal proxy failure");
                }
                RequestCommand::Threads => {
                    dapper_dap_protocol::responses::ResponseBody::Threads(ThreadsResponseBody {
                        threads: vec![Thread {
                            id: 1.into(),
                            name: "main".to_string(),
                        }],
                        ..Default::default()
                    })
                }
                other => {
                    let (command, arguments) = other.into_raw()?;
                    dapper_dap_protocol::responses::ResponseBody::Unknown(
                        dapper_dap_protocol::responses::UnknownResponseBody {
                            command,
                            body: arguments,
                            extra: Default::default(),
                        },
                    )
                }
            };

            Ok(dapper_session::RawDapResult {
                body,
                event: wait_for_event
                    .then_some(dapper_session::WaitedEvent::TimedOut { timeout_seconds }),
                extra: Default::default(),
            })
        }

        async fn capabilities(&self) -> anyhow::Result<ControlPlaneResult<CapabilitiesResult>> {
            Ok(ControlPlaneResult {
                result: CapabilitiesResult(Some(serde_json::from_str(
                    r#"{"supportsStepBack":true,"supportsSetVariable":true}"#,
                )?)),
                context: None,
            })
        }

        async fn status(&self) -> anyhow::Result<ControlPlaneResult<dapper_session::StatusResult>> {
            Ok(ControlPlaneResult {
                result: dapper_session::StatusResult::default(),
                context: None,
            })
        }
    }

    #[tokio::test]
    async fn denied_and_overridden_calls_withhold_labels() -> anyhow::Result<()> {
        let (server, calls) = TestServer::observing();
        let stopped = server.stop_was_called.clone();
        let token = OverrideToken::generate()?;
        let handler = DapperControlPlaneHandler::new(
            server,
            AccessControl {
                policy: Policy::try_new(Operation::Inspect | Operation::ReadValues)?,
                override_token: Some(token.clone()),
            },
        );
        let request = |token: &OverrideToken| {
            let mut request = Request::new(StopRequest {});
            request.metadata_mut().insert(
                OVERRIDE_TOKEN_KEY,
                MetadataValue::try_from(token.expose()).unwrap(),
            );
            request.metadata_mut().insert_bin(
                "dapper-reason-bin",
                BinaryMetadataValue::from_bytes(b"stop\nnow"),
            );
            request
        };
        let refusal = handler
            .stop(request(&OverrideToken::generate()?))
            .await
            .unwrap_err();
        assert_eq!(
            ErrorKind::from_status(&refusal),
            Some(ErrorKind::OperationNotPermitted)
        );
        assert!(!stopped.load(Ordering::Relaxed));
        handler.stop(request(&token)).await?;
        assert!(stopped.load(Ordering::Relaxed));
        for (overridden, outcome) in [
            (false, CallOutcome::Rejected),
            (true, CallOutcome::Returned),
        ] {
            assert_eq!(
                calls.try_recv()?,
                Observation {
                    kind: CallKind::Stop,
                    labels: Labels::Withheld,
                    overridden,
                    outcome,
                }
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn even_a_permitted_call_withholds_its_labels_under_override() -> anyhow::Result<()> {
        let (server, calls) = TestServer::observing();
        let token = OverrideToken::generate()?;
        let handler = DapperControlPlaneHandler::new(
            server,
            AccessControl {
                policy: Policy::UNRESTRICTED,
                override_token: Some(token.clone()),
            },
        );
        let status_request = || {
            let mut request = Request::new(StatusRequest {});
            request.metadata_mut().insert_bin(
                "dapper-caller-bin",
                BinaryMetadataValue::from_bytes(b"test\tclient"),
            );
            request.metadata_mut().insert_bin(
                "dapper-reason-bin",
                BinaryMetadataValue::from_bytes(b"check\nstatus"),
            );
            request
        };
        handler.status(status_request()).await?;
        assert_eq!(
            calls.try_recv()?.labels,
            Labels::Visible {
                caller: Some("test client".into()),
                reason: Some("check status".into()),
            }
        );
        let mut request = status_request();
        request
            .metadata_mut()
            .insert(OVERRIDE_TOKEN_KEY, MetadataValue::try_from(token.expose())?);
        handler.status(request).await?;
        assert_eq!(calls.try_recv()?.labels, Labels::Withheld);
        Ok(())
    }

    #[tokio::test]
    async fn dropping_an_in_flight_call_abandons_only_that_call() -> anyhow::Result<()> {
        let (server, calls) = TestServer::observing();
        let gate = StopGate::default();
        let handler = DapperControlPlaneHandler::new(
            server.with_stop_gate(gate.clone()),
            Policy::UNRESTRICTED.into(),
        );
        let mut pending = handler.stop(Request::new(StopRequest {}));
        tokio::select! {
            result = &mut pending => panic!("stop returned before release: {result:?}"),
            _ = gate.entered.notified() => {}
        }
        handler.status(Request::new(StatusRequest {})).await?;
        let completed = calls.try_recv()?;
        assert_eq!(
            (completed.kind, completed.outcome),
            (CallKind::Status, CallOutcome::Returned)
        );
        drop(pending);
        let cancelled = calls.try_recv()?;
        assert_eq!(
            (cancelled.kind, cancelled.outcome),
            (CallKind::Stop, CallOutcome::Abandoned)
        );
        Ok(())
    }

    #[tokio::test]
    async fn raw_observation_distinguishes_errors_from_a_failed_reply() -> anyhow::Result<()> {
        let (server, calls) = TestServer::observing();
        let handler = DapperControlPlaneHandler::new(server, Policy::UNRESTRICTED.into());
        let raw = |command: &str, arguments: &str| {
            handler.send_dap_request(Request::new(RawDapRequest {
                command: command.into(),
                arguments_json: arguments.into(),
                ..Default::default()
            }))
        };
        let failed = raw("unclassifiedError", "").await?.into_inner();
        assert!(!failed.success);
        assert_eq!(failed.error_message, "internal proxy failure");
        assert_eq!(calls.try_recv()?.outcome, CallOutcome::Failed);
        let rejected = raw("readMemory", r#"{"memoryReference":"0x0","count":1}"#)
            .await
            .unwrap_err();
        assert_eq!(
            ErrorKind::from_status(&rejected),
            Some(ErrorKind::DapRequestRejected)
        );
        assert_eq!(calls.try_recv()?.outcome, CallOutcome::Rejected);
        assert!(raw("threads", "{").await.is_err());
        assert_eq!(calls.try_recv()?.outcome, CallOutcome::Failed);
        Ok(())
    }

    #[tokio::test]
    async fn a_wait_timeout_is_still_returned_as_data() -> anyhow::Result<()> {
        let (server, calls) = TestServer::observing();
        let server = serve(None, server, Policy::UNRESTRICTED).await?;
        let client = DapperControlPlaneClient::for_port(server.port);
        let response = client
            .navigate(dapper_session::NavigationType::Pause, 1.into(), None)
            .await?;
        assert!(response.result.timed_out());
        let raw = client
            .send_dap_request(RequestCommand::Threads, true, 1)
            .await?;
        assert!(raw.timed_out());
        server.handle.abort();
        for kind in [CallKind::Navigate, CallKind::Raw] {
            let call = calls.try_recv()?;
            assert_eq!((call.kind, call.outcome), (kind, CallOutcome::TimedOut));
        }
        Ok(())
    }

    #[test]
    fn only_typed_deadlines_count_as_timeouts() {
        let call = ObservedCall {
            guard: CallGuard::new(|_| {}),
            outcome: CallOutcome::Returned,
        };
        let deadline = anyhow::Error::new(Status::deadline_exceeded("deadline")).context("RPC");
        assert_eq!(call.error_outcome(&deadline), CallOutcome::TimedOut);
        let disconnect = Status::from_error(Box::new(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        )));
        assert_eq!(call.error_outcome(&disconnect.into()), CallOutcome::Failed);
        assert_eq!(
            call.error_outcome(&anyhow::anyhow!("deadline exceeded")),
            CallOutcome::Failed
        );
    }

    async fn round_trip_breakpoint_specs(
        breakpoint_specs: &[SourceBreakpoint],
    ) -> anyhow::Result<Vec<SourceBreakpoint>> {
        let server = TestServer::new(Arc::new(AtomicBool::new(false)));
        let recorded_specs = Arc::clone(&server.breakpoint_specs);
        let control_plane_server = serve(None, server, Policy::UNRESTRICTED).await?;
        tokio::task::yield_now().await;

        let client = DapperControlPlaneClient::for_port(control_plane_server.port);
        let result = client
            .set_breakpoints("/path/to/file.py", true, breakpoint_specs)
            .await;
        control_plane_server.handle.abort();
        result?;

        let specs = recorded_specs
            .lock()
            .expect("breakpoint recorder mutex should not be poisoned")
            .clone();
        Ok(specs)
    }

    /// `EvalRequest` as proxies and clients released before `context` (field 3)
    /// know it: the wire shape a mixed-version pair must keep agreeing on.
    #[derive(Clone, PartialEq, prost::Message)]
    struct EvalRequestBeforeContext {
        #[prost(string, tag = "1")]
        command: String,
        #[prost(int64, optional, tag = "2")]
        frame_id: Option<i64>,
    }

    #[test]
    fn an_older_proxy_reads_a_newer_clients_eval_request_and_drops_its_context() {
        let newer = EvalRequest {
            command: "i".to_owned(),
            frame_id: Some(2),
            context: Some("watch".to_owned()),
        };

        let read = EvalRequestBeforeContext::decode(newer.encode_to_vec().as_slice())
            .expect("an older proxy should decode a request carrying a field it does not know");

        assert_eq!(
            read,
            EvalRequestBeforeContext {
                command: "i".to_owned(),
                frame_id: Some(2),
            },
            "the command and frame must survive; the unknown context is skipped, so it evaluates in the REPL"
        );
    }

    #[test]
    fn a_newer_proxy_reads_an_older_clients_eval_request_as_the_repl() {
        let older = EvalRequestBeforeContext {
            command: "step".to_owned(),
            frame_id: None,
        };

        let read = EvalRequest::decode(older.encode_to_vec().as_slice())
            .expect("a newer proxy should decode a request without the context field");

        assert_eq!(read.command, "step");
        assert_eq!(read.context, None, "an older client never sets field 3");
        assert_eq!(
            evaluate_context(read.context),
            EvaluateContext::Repl,
            "an older client's eval must keep evaluating in the REPL"
        );
    }

    #[tokio::test]
    async fn an_older_clients_eval_without_a_context_is_answered_from_the_repl()
    -> anyhow::Result<()> {
        let server = TestServer::new(Arc::new(AtomicBool::new(false)));
        let control_plane_server = serve(None, server, Policy::UNRESTRICTED).await?;
        let channel = Endpoint::try_from(format!(
            "http://127.0.0.1:{}",
            control_plane_server.port.get()
        ))?
        .connect_lazy();

        let answer = control_plane_client(channel, CallMetadataInterceptor::default())
            .eval_repl(EvalRequest {
                command: "step".to_owned(),
                frame_id: None,
                context: None,
            })
            .await;
        control_plane_server.handle.abort();

        assert_eq!(
            answer?.into_inner().response,
            "eval result for: step",
            "a request with no context, as an older client sends it, must reach the server as the REPL"
        );
        Ok(())
    }

    #[test]
    fn an_eval_request_without_a_context_evaluates_in_the_repl() {
        assert_eq!(evaluate_context(None), EvaluateContext::Repl);
        assert_eq!(
            evaluate_context(Some("watch".to_owned())),
            EvaluateContext::Watch
        );
        assert_eq!(
            evaluate_context(Some("repl".to_owned())),
            EvaluateContext::Repl
        );
        assert_eq!(
            evaluate_context(Some("someAdapterContext".to_owned())),
            EvaluateContext::Other("someAdapterContext".to_owned()),
            "a context DAP does not list still reaches the adapter"
        );
    }

    #[tokio::test]
    async fn expansion_survives_the_grpc_round_trip() -> anyhow::Result<()> {
        let server = TestServer::new(Arc::new(AtomicBool::new(false)));
        let recorded = Arc::clone(&server.expansions);
        let control_plane_server = serve(None, server, Policy::UNRESTRICTED).await?;
        tokio::task::yield_now().await;

        let client = DapperControlPlaneClient::for_port(control_plane_server.port);
        let no_locals = Expansion {
            locals: false,
            ..Expansion::ALL
        };
        let no_scopes = Expansion {
            scopes: false,
            ..Expansion::ALL
        };
        client.threads(Expansion::NONE).await?;
        client.stack_trace(1.into(), None, None, no_scopes).await?;
        client.scopes(2.into(), no_locals).await?;
        control_plane_server.handle.abort();

        let recorded = recorded
            .lock()
            .expect("expansion recorder mutex should not be poisoned")
            .clone();
        assert_eq!(
            recorded,
            vec![Expansion::NONE, no_scopes, no_locals],
            "each call should reach the server with the gates the client sent"
        );
        Ok(())
    }

    #[test]
    fn unset_expansion_gates_allow_expansion() {
        assert_eq!(
            expansion_from_proto(None),
            Expansion::ALL,
            "a client predating `Expansion` sends none and keeps today's behavior"
        );
        assert_eq!(
            expansion_from_proto(Some(ProtoExpansion {
                stack_trace: None,
                scopes: Some(false),
                locals: None,
            })),
            Expansion {
                scopes: false,
                ..Expansion::ALL
            },
            "only the gate that was set should close"
        );
    }

    #[tokio::test]
    async fn set_breakpoints_grpc_preserves_source_breakpoint_metadata() -> anyhow::Result<()> {
        let expected = SourceBreakpoint {
            line: 42,
            column: Some(7),
            condition: Some("x > 0".into()),
            hit_condition: Some("3".into()),
            log_message: Some("hit {x}".into()),
            mode: Some("hardware".into()),
        };

        let recorded = round_trip_breakpoint_specs(std::slice::from_ref(&expected)).await?;
        assert_eq!(recorded, vec![expected]);
        Ok(())
    }

    #[tokio::test]
    async fn set_breakpoints_grpc_preserves_present_empty_strings() -> anyhow::Result<()> {
        let expected = SourceBreakpoint {
            line: 42,
            condition: Some(String::new()),
            hit_condition: Some(String::new()),
            log_message: Some(String::new()),
            mode: Some(String::new()),
            ..Default::default()
        };

        let recorded = round_trip_breakpoint_specs(std::slice::from_ref(&expected)).await?;
        assert_eq!(recorded, vec![expected]);
        Ok(())
    }

    #[test]
    fn shutdown_delivers_a_reply_still_in_flight() -> anyhow::Result<()> {
        let server_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let client_runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let gate = StopGate::default();
        let server = TestServer::new(Arc::new(AtomicBool::new(false))).with_stop_gate(gate.clone());
        let control_plane_server =
            server_runtime.block_on(serve(None, server, Policy::UNRESTRICTED))?;
        let port = control_plane_server.port;
        let stop_call = client_runtime
            .spawn(async move { DapperControlPlaneClient::for_port(port).stop().await });

        server_runtime.block_on(gate.entered.notified());
        gate.release.notify_one();
        server_runtime.block_on(control_plane_server.shutdown(Duration::from_secs(30)));
        // Ends the connection tasks the way process exit does; without it the
        // reply arrives even when `shutdown` returns early.
        drop(server_runtime);

        client_runtime
            .block_on(stop_call)?
            .context("the stop call should get its reply before the server goes away")
    }

    #[test]
    fn is_transport_disconnect_distinguishes_mid_rpc_drop_from_other_errors() -> anyhow::Result<()>
    {
        let server_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let client_runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let gate = StopGate::default();
        let server = TestServer::new(Arc::new(AtomicBool::new(false))).with_stop_gate(gate.clone());
        let control_plane_server =
            server_runtime.block_on(serve(None, server, Policy::UNRESTRICTED))?;
        let port = control_plane_server.port;
        let stop_call = client_runtime
            .spawn(async move { DapperControlPlaneClient::for_port(port).stop().await });

        server_runtime.block_on(gate.entered.notified());
        // Drop the server runtime without replying, simulating a pre-drain
        // proxy that exits while the `stop` RPC is in flight.
        drop(server_runtime);

        let mid_rpc_err = client_runtime
            .block_on(stop_call)?
            .expect_err("dropping the server mid-RPC must fail the stop call");
        assert!(
            is_transport_disconnect(&mid_rpc_err),
            "mid-RPC server drop should classify as a transport disconnect: {mid_rpc_err:?}"
        );

        let closed_port = client_runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let port = Port::try_new(listener.local_addr()?.port()).expect("non-zero port");
            drop(listener);
            Ok::<_, anyhow::Error>(port)
        })?;
        let refused_err = client_runtime
            .block_on(DapperControlPlaneClient::for_port(closed_port).stop())
            .expect_err("dialing a closed port must fail");
        assert!(
            !is_transport_disconnect(&refused_err),
            "ConnectionRefused must not classify as a shutdown disconnect: {refused_err:?}"
        );

        #[derive(Debug, thiserror::Error)]
        #[error("h2 protocol error")]
        struct NonIoError;

        let mut cancelled_with_source = Status::cancelled("cancelled");
        cancelled_with_source.set_source(Arc::new(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "pipe closed",
        )));
        let mut deadline_with_source = Status::deadline_exceeded("deadline exceeded");
        deadline_with_source.set_source(Arc::new(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "pipe closed",
        )));

        for (label, err) in [
            (
                "DeniedByAccessPolicy",
                anyhow::Error::new(DeniedByAccessPolicy("stop refused".to_owned())),
            ),
            (
                "RejectedByDebugger",
                anyhow::Error::new(RejectedByDebugger("cannot detach".to_owned())),
            ),
            (
                "server Unknown",
                status_error(Status::unknown("backend unavailable")),
            ),
            (
                "server Internal",
                status_error(Status::internal("internal failure")),
            ),
            (
                "non-IO sourced status",
                status_error(Status::from_error(Box::new(NonIoError))),
            ),
            (
                "unlisted IO kind",
                status_error(Status::from_error(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                )))),
            ),
            (
                "connect-phase reset",
                status_error(Status::from_error(Box::new(ConnectError(Box::new(
                    std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset"),
                ))))),
            ),
            (
                "timeout expired",
                status_error(Status::from_error(Box::new(TimeoutExpired(())))),
            ),
            ("sourced Cancelled", status_error(cancelled_with_source)),
            (
                "sourced DeadlineExceeded",
                status_error(deadline_with_source),
            ),
        ] {
            assert!(
                !is_transport_disconnect(&err),
                "{label} must not classify as a transport disconnect: {err:?}"
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn a_dropped_control_plane_server_keeps_serving() -> anyhow::Result<()> {
        let server = TestServer::new(Arc::new(AtomicBool::new(false)));
        let port = serve(None, server, Policy::UNRESTRICTED).await?.port;
        // Lets the server observe the drop before the call.
        tokio::task::yield_now().await;

        DapperControlPlaneClient::for_port(port)
            .stop()
            .await
            .context("a dropped `ControlPlaneServer` should keep serving")
    }

    #[test]
    fn an_untagged_failed_precondition_is_not_a_session_mismatch() {
        let error = status_error(Status::failed_precondition(
            "The control port belongs to a different debug session",
        ));
        assert!(!is_session_mismatch(&error));
    }

    #[tokio::test]
    async fn a_reused_port_cannot_redirect_an_id_targeted_stop() -> anyhow::Result<()> {
        let stopped = Arc::new(AtomicBool::new(false));
        let server = serve_with_session(
            None,
            TestServer::new(stopped.clone()),
            Policy::UNRESTRICTED,
            Some(SessionId::from("replacement")),
        )
        .await?;
        let dir = tempfile::tempdir()?;
        let store = SessionStore::at(dir.path());
        let mut session =
            SessionInfo::generate("original".into(), Some(server.port), None, None, None);
        store.save(&session)?;
        let pinned = crate::SessionTarget::Session {
            id: session.session_id.clone(),
            scope: None,
        }
        .client(&store)?;
        let discovery = DapperControlPlaneClient::discover(store.clone(), None);
        for client in [&pinned, &discovery] {
            let error = client.stop().await.unwrap_err();
            assert!(is_session_mismatch(&error));
            assert_eq!(
                error.downcast_ref::<Status>().unwrap().code(),
                Code::FailedPrecondition
            );
            assert!(!stopped.load(Ordering::Relaxed));
        }
        store.delete(&session)?;
        session.session_id = SessionId::from("replacement");
        store.save(&session)?;
        discovery.stop().await?;
        assert!(stopped.load(Ordering::Relaxed));
        DapperControlPlaneClient::for_port(server.port)
            .status()
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn client_calls_server() -> anyhow::Result<()> {
        let stop_was_called = Arc::new(AtomicBool::new(false));

        let stop_was_called_for_server = Arc::clone(&stop_was_called);
        let server = TestServer::new(stop_was_called_for_server);
        let control_plane_server = serve(None, server, Policy::UNRESTRICTED).await?;

        // give the server task a chance to run
        tokio::task::yield_now().await;

        let client = DapperControlPlaneClient::for_port(control_plane_server.port);

        client.stop().await?;
        assert!(stop_was_called.load(Ordering::Relaxed));

        let eval_result = client
            .eval_repl("step", None, EvaluateContext::Repl)
            .await?;
        assert_eq!(eval_result, "eval result for: step");

        let eval_with_frame_result = client
            .eval_repl("step", Some(2.into()), EvaluateContext::Repl)
            .await?;
        assert_eq!(eval_with_frame_result, "eval result for: step (frame 2)");

        let watch_result = client
            .eval_repl("i", Some(2.into()), EvaluateContext::Watch)
            .await?;
        assert_eq!(
            watch_result, "eval result for: i (frame 2) in watch",
            "the evaluate context should reach the server"
        );

        let (threads, threads_ctx) = client.threads(Expansion::ALL).await?.into_parts();
        assert_eq!(threads.threads.len(), 1);
        assert_eq!(threads.threads[0].name, "MainThread");
        let ctx = threads_ctx.expect("expected context");
        let session = ctx.session.expect("expected session");
        assert_eq!(session.session_id.as_str(), "test-session");
        assert_eq!(session.session_type.as_deref(), Some("debugpy"));

        let (stack_trace, _) = client
            .stack_trace(1.into(), None, None, Expansion::ALL)
            .await?
            .into_parts();
        assert_eq!(stack_trace.stack_frames.len(), 1);
        assert_eq!(stack_trace.stack_frames[0].name, "main_entry");
        assert_eq!(stack_trace.thread_id, 1.into());

        let (scopes, _) = client.scopes(2.into(), Expansion::ALL).await?.into_parts();
        assert_eq!(scopes.scopes.len(), 1);
        assert_eq!(scopes.scopes[0].name, "Locals");
        assert_eq!(scopes.frame_id, 2.into());

        let (variables, _) = client.variables(7.into()).await?.into_parts();
        assert_eq!(variables.variables.len(), 1);
        assert_eq!(variables.variables[0].name, "x");
        assert_eq!(variables.variables[0].value, "42");
        assert_eq!(variables.variables_reference, 7.into());

        let (navigate, _) = client
            .navigate(dapper_session::NavigationType::StepOver, 1.into(), None)
            .await?
            .into_parts();
        assert_eq!(
            navigate.navigation_type,
            dapper_session::NavigationType::StepOver
        );
        assert!(matches!(
            navigate.result,
            dapper_session::NavigateResult::CommandExecuted
        ));

        let (set_var, _) = client
            .set_variable(7.into(), "x", "100")
            .await?
            .into_parts();
        assert_eq!(set_var.name, "x");

        let (bp_append, _) = client
            .set_breakpoints(
                "/path/to/file.py",
                false,
                &[SourceBreakpoint {
                    line: 42,
                    ..Default::default()
                }],
            )
            .await?
            .into_parts();
        assert_eq!(bp_append.source_path, "/path/to/file.py");
        assert_eq!(bp_append.breakpoints.len(), 1);
        assert_eq!(bp_append.breakpoints[0].line, 42);
        assert_eq!(bp_append.new_count, 1);
        assert_eq!(bp_append.existing_count, 1);

        let (bp_clear, _) = client
            .set_breakpoints(
                "/path/to/file.py",
                true,
                &[
                    SourceBreakpoint {
                        line: 10,
                        ..Default::default()
                    },
                    SourceBreakpoint {
                        line: 20,
                        ..Default::default()
                    },
                ],
            )
            .await?
            .into_parts();
        assert_eq!(bp_clear.source_path, "/path/to/file.py");
        assert_eq!(bp_clear.breakpoints.len(), 2);
        assert_eq!(bp_clear.new_count, 2);
        assert_eq!(bp_clear.existing_count, 0);

        // The stateless TestServer mock pretends nothing was previously
        // installed, so both calls report the requested filters as new.
        // The point of this test is to exercise the proto/serialization
        // round-trip; the real merge accounting is unit-tested separately
        // in `dapper_proxy_server::client::tests`.
        let (exc_append, _) = client
            .set_exception_breakpoints(&["uncaught".to_string()], false)
            .await?
            .into_parts();
        assert_eq!(exc_append.installed.len(), 1);
        assert_eq!(exc_append.installed[0].filter, "uncaught");
        assert_eq!(exc_append.new_count, 1);
        assert_eq!(exc_append.existing_count, 0);

        let (exc_clear, _) = client
            .set_exception_breakpoints(&["raised".to_string()], true)
            .await?
            .into_parts();
        assert_eq!(exc_clear.installed.len(), 1);
        assert_eq!(exc_clear.installed[0].filter, "raised");
        assert_eq!(exc_clear.new_count, 1);
        assert_eq!(exc_clear.existing_count, 0);

        let dap_request_result = client
            .send_dap_request(
                RequestCommand::from_raw("pause", Some(serde_json::json!({"threadId": 1}))),
                false,
                60,
            )
            .await?;
        assert!(
            matches!(
                dap_request_result.body,
                dapper_dap_protocol::responses::ResponseBody::Pause
            ),
            "a request that parses on the client should reach the server typed"
        );
        assert!(dap_request_result.event.is_none());

        let dap_request_no_args = client
            .send_dap_request(RequestCommand::Threads, false, 60)
            .await?;
        assert!(matches!(
            dap_request_no_args.body,
            dapper_dap_protocol::responses::ResponseBody::Threads(_)
        ));
        assert!(dap_request_no_args.event.is_none());

        let custom_arguments = serde_json::json!({"a": [1, "two"]});
        let custom = client
            .send_dap_request(
                RequestCommand::from_raw("customCommand", Some(custom_arguments.clone())),
                false,
                60,
            )
            .await?;
        let dapper_dap_protocol::responses::ResponseBody::Unknown(custom) = custom.body else {
            panic!("the server should answer an unknown command as unknown");
        };
        assert_eq!(custom.command, "customCommand");
        assert_eq!(
            custom.body,
            Some(custom_arguments),
            "an unknown command's arguments should reach the server verbatim"
        );

        // The blob crosses the wire byte for byte, so a caller that forwards it
        // verbatim sees the key order the adapter chose.
        let caps = client.capabilities().await?;
        assert_eq!(
            serde_json::to_string(&caps.result)?,
            r#"{"supportsStepBack":true,"supportsSetVariable":true}"#
        );

        Ok(())
    }

    #[tokio::test]
    async fn client_error_is_the_server_error_text() -> anyhow::Result<()> {
        let control_plane_server = serve(
            None,
            TestServer::new(Arc::new(AtomicBool::new(false))),
            Policy::UNRESTRICTED,
        )
        .await?;
        let client = DapperControlPlaneClient::for_port(control_plane_server.port);
        let result = client
            .eval_repl(FAILING_EVAL_COMMAND, None, EvaluateContext::Repl)
            .await;
        control_plane_server.handle.abort();

        let err = result.expect_err("the server's eval_repl should fail");
        assert_eq!(format!("{err:#}"), FAILING_EVAL_ERROR);
        Ok(())
    }

    #[tokio::test]
    async fn client_receives_responses_larger_than_the_tonic_default() -> anyhow::Result<()> {
        let control_plane_server = serve(
            None,
            TestServer::new(Arc::new(AtomicBool::new(false))),
            Policy::UNRESTRICTED,
        )
        .await?;
        let client = DapperControlPlaneClient::for_port(control_plane_server.port);
        let large = client
            .eval_repl(LARGE_EVAL_COMMAND, None, EvaluateContext::Repl)
            .await;
        let cached = client
            .eval_repl(LARGE_EVAL_COMMAND, None, EvaluateContext::Repl)
            .await;
        control_plane_server.handle.abort();

        assert_eq!(large?.len(), LARGE_EVAL_LEN);
        assert_eq!(
            cached?.len(),
            LARGE_EVAL_LEN,
            "a client built from the cached channel must keep the limit"
        );
        Ok(())
    }

    #[tokio::test]
    async fn navigate_names_the_rejected_navigation_type() -> anyhow::Result<()> {
        let control_plane_server = serve(
            None,
            TestServer::new(Arc::new(AtomicBool::new(false))),
            Policy::UNRESTRICTED,
        )
        .await?;
        let channel = Endpoint::try_from(format!(
            "http://127.0.0.1:{}",
            control_plane_server.port.get()
        ))?
        .connect_lazy();
        let result = dapper_control_plane_client::DapperControlPlaneClient::new(channel)
            .navigate(NavigateRequest {
                thread_id: 1,
                navigation_type: 99,
                single_thread: None,
            })
            .await;
        control_plane_server.handle.abort();

        let status = result.expect_err("an unknown navigation type should be rejected");
        assert!(
            status
                .message()
                .starts_with("Invalid navigation type: unknown enumeration value 99"),
            "got: {}",
            status.message()
        );
        Ok(())
    }

    #[tokio::test]
    async fn serve_names_the_address_it_failed_to_bind() -> anyhow::Result<()> {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = occupied.local_addr()?.port();

        let server = TestServer::new(Arc::new(AtomicBool::new(false)));
        let Err(err) = serve(Port::try_new(port), server, Policy::UNRESTRICTED).await else {
            panic!("binding an occupied port should fail");
        };
        let message = format!("{err:#}");
        assert!(
            message.contains(&format!("127.0.0.1:{port}")),
            "got: {message}"
        );
        Ok(())
    }

    #[test]
    fn status_error_keeps_tonic_rendering_for_other_statuses() {
        for status in [
            Status::unavailable("tcp connect error"),
            Status::unknown(""),
        ] {
            let rendered = status.to_string();
            assert_eq!(status_error(status).to_string(), rendered);
        }
    }

    #[test]
    fn a_rejected_dap_request_crosses_the_wire_as_rejected_by_debugger() {
        let rejected = anyhow::Error::new(DapRequestRejected {
            command: "evaluate".to_owned(),
            message: "error: invalid address".to_owned(),
        })
        .context("Error evaluating expression");

        let err = status_error(error_status(&rejected));

        assert!(
            err.is::<RejectedByDebugger>(),
            "the classification must survive the round trip; got {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "Error evaluating expression: evaluate request failed: error: invalid address",
            "the text must be the server's full error chain, as before"
        );
    }

    #[test]
    fn a_refused_call_crosses_the_wire_as_denied_by_access_policy() {
        let refused = anyhow::Error::new(NotPermitted {
            call: "eval_repl".to_owned(),
            missing: Operation::Evaluate.into(),
            allowed: Operation::Inspect | Operation::ReadValues,
        });

        let err = status_error(error_status(&refused));

        assert!(
            err.is::<DeniedByAccessPolicy>(),
            "the classification must survive the round trip; got {err:?}"
        );
        assert!(!err.is::<RejectedByDebugger>());
        assert_eq!(
            err.to_string(),
            "`eval_repl` needs evaluate, which this session's access policy does not allow; \
             it allows inspect, read_values",
            "the text must be the server's, as clients without the kind show it"
        );
    }

    #[test]
    fn error_status_caps_overlong_messages_on_utf8_boundary_and_keeps_metadata() {
        let ch = "\u{2501}";
        let long_msg = ch.repeat(MAX_STATUS_MESSAGE_BYTES);
        let rejected = anyhow::Error::new(DapRequestRejected {
            command: "evaluate".to_owned(),
            message: long_msg,
        });

        let status = error_status(&rejected);
        let encoded_len = grpc_message_encoded_len(status.message());
        assert!(
            encoded_len <= MAX_STATUS_MESSAGE_BYTES,
            "percent-encoded grpc-message length {encoded_len} exceeded cap {MAX_STATUS_MESSAGE_BYTES}"
        );
        assert!(status.message().ends_with(STATUS_TRUNCATION_SUFFIX));
        assert_eq!(
            status
                .metadata()
                .get(ERROR_KIND_KEY)
                .and_then(|v| v.to_str().ok()),
            Some("dap-request-rejected"),
            "error kind metadata must survive message truncation"
        );

        // `%` and control bytes also expand 3x in `grpc-message`.
        let pct_msg = "%\n".repeat(MAX_STATUS_MESSAGE_BYTES / 2);
        let pct_status = error_status(&anyhow::anyhow!("{pct_msg}"));
        assert!(
            grpc_message_encoded_len(pct_status.message()) <= MAX_STATUS_MESSAGE_BYTES,
            "percent-encoded length {} exceeded cap {}",
            grpc_message_encoded_len(pct_status.message()),
            MAX_STATUS_MESSAGE_BYTES
        );
        assert!(pct_status.message().ends_with(STATUS_TRUNCATION_SUFFIX));

        let short = anyhow::anyhow!("short error");
        assert_eq!(error_status(&short).message(), "short error");
    }

    #[tokio::test]
    async fn discover_client_offloads_store_scan_and_caches_channel() -> anyhow::Result<()> {
        let server = serve(
            None,
            TestServer::new(Arc::new(AtomicBool::new(false))),
            Policy::UNRESTRICTED,
        )
        .await?;
        let dir = tempfile::tempdir()?;
        let store = SessionStore::at(dir.path());
        let session =
            SessionInfo::generate("discover-test".into(), Some(server.port), None, None, None);
        store.save(&session)?;

        let client = Arc::new(DapperControlPlaneClient::discover(store, None));
        let (r1, r2) = tokio::join!(client.status(), client.status());
        r1?;
        r2?;

        assert_eq!(
            client.lock_cache().as_ref().map(|c| c.port),
            Some(server.port.get())
        );

        server.shutdown(Duration::from_secs(1)).await;
        Ok(())
    }

    #[test]
    fn a_kind_a_client_does_not_know_keeps_the_text() {
        let mut metadata = MetadataMap::new();
        metadata.insert(
            ERROR_KIND_KEY,
            MetadataValue::from_static("from-the-future"),
        );
        let err = status_error(Status::with_metadata(
            Code::Unknown,
            "a newer proxy refused this",
            metadata,
        ));

        assert!(!err.is::<DeniedByAccessPolicy>(), "got {err:?}");
        assert!(!err.is::<RejectedByDebugger>(), "got {err:?}");
        assert_eq!(err.to_string(), "a newer proxy refused this");
    }

    /// A control-plane client for a [`TestServer`] served under `policy`, and
    /// whether the server's `stop` ran.
    async fn served_under(
        access: impl Into<AccessControl>,
    ) -> anyhow::Result<(
        ControlPlaneServer,
        DapperControlPlaneClient,
        Arc<AtomicBool>,
    )> {
        let stop_was_called = Arc::new(AtomicBool::new(false));
        let server = serve(None, TestServer::new(Arc::clone(&stop_was_called)), access).await?;
        let client = DapperControlPlaneClient::for_port(server.port);
        Ok((server, client, stop_was_called))
    }

    fn assert_refused(result: anyhow::Result<()>, refusal: &str) {
        let err = result.expect_err(refusal);
        assert!(
            err.is::<DeniedByAccessPolicy>(),
            "`{refusal}` should be a refusal; got {err:?}"
        );
        assert!(
            err.to_string().starts_with(refusal),
            "the refusal should start with `{refusal}`; got: {err}"
        );
    }

    #[tokio::test]
    async fn a_policy_that_allows_nothing_refuses_every_call_that_needs_something()
    -> anyhow::Result<()> {
        let (_server, client, stop_was_called) =
            served_under(Policy::try_new(EnumSet::empty())?).await?;
        let breakpoint = SourceBreakpoint {
            line: 1,
            ..Default::default()
        };

        for (result, refusal) in [
            (
                client
                    .eval_repl("x", None, EvaluateContext::Repl)
                    .await
                    .map(drop),
                "`eval_repl` needs evaluate,",
            ),
            (client.stop().await, "`stop` needs stop,"),
            (
                client.threads(Expansion::ALL).await.map(drop),
                "`threads` needs inspect,",
            ),
            (
                client
                    .stack_trace(1.into(), None, None, Expansion::ALL)
                    .await
                    .map(drop),
                "`stack_trace` needs inspect,",
            ),
            (
                client.scopes(1.into(), Expansion::ALL).await.map(drop),
                "`scopes` needs inspect,",
            ),
            (
                client.variables(1.into()).await.map(drop),
                "`variables` needs read_values,",
            ),
            (
                client
                    .navigate(dapper_session::NavigationType::Continue, 1.into(), None)
                    .await
                    .map(drop),
                "`navigate` needs navigate,",
            ),
            (
                client.set_variable(1.into(), "x", "1").await.map(drop),
                "`set_variable` needs set_variable,",
            ),
            (
                client
                    .set_breakpoints("/src/a.py", false, std::slice::from_ref(&breakpoint))
                    .await
                    .map(drop),
                "`set_breakpoints` needs breakpoints,",
            ),
            (
                client
                    .set_exception_breakpoints(&["uncaught".to_owned()], false)
                    .await
                    .map(drop),
                "`set_exception_breakpoints` needs breakpoints,",
            ),
            (
                client
                    .send_dap_request(RequestCommand::Threads, false, 60)
                    .await
                    .map(drop),
                "`threads` needs inspect,",
            ),
        ] {
            assert_refused(result, refusal);
        }
        assert!(
            !stop_was_called.load(Ordering::Relaxed),
            "a refused call must not reach the control plane"
        );

        client.status().await?;
        client.capabilities().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_policy_lets_through_calls_that_need_only_what_it_allows() -> anyhow::Result<()> {
        let (_server, client, stop_was_called) =
            served_under(Policy::try_new(Preset::Standard.operations())?).await?;

        client.threads(Expansion::ALL).await?;
        client
            .send_dap_request(RequestCommand::Threads, false, 60)
            .await?;
        client
            .set_breakpoints(
                "/src/a.py",
                false,
                &[SourceBreakpoint {
                    line: 1,
                    condition: Some("x > 1".to_owned()),
                    ..Default::default()
                }],
            )
            .await?;
        client.stop().await?;
        assert!(stop_was_called.load(Ordering::Relaxed));

        assert_refused(
            client
                .eval_repl("x", None, EvaluateContext::Repl)
                .await
                .map(drop),
            "`eval_repl` needs evaluate,",
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_policy_without_read_values_expands_no_locals() -> anyhow::Result<()> {
        for (preset, reveals_values) in [(Preset::Structure, false), (Preset::Minimal, true)] {
            let server = TestServer::new(Arc::new(AtomicBool::new(false)));
            let recorded = Arc::clone(&server.expansions);
            let control_plane_server =
                serve(None, server, Policy::try_new(preset.operations())?).await?;
            let client = DapperControlPlaneClient::for_port(control_plane_server.port);

            client.threads(Expansion::ALL).await?;

            assert_eq!(
                recorded
                    .lock()
                    .expect("expansion recorder mutex should not be poisoned")
                    .as_slice(),
                [Expansion {
                    locals: reveals_values,
                    ..Expansion::ALL
                }],
                "under {preset}, locals should be expanded only with read_values"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_policy_without_read_values_keeps_values_out_of_answers() -> anyhow::Result<()> {
        for (preset, reveals_values) in [(Preset::Structure, false), (Preset::Minimal, true)] {
            let (_server, client, _) = served_under(Policy::try_new(preset.operations())?).await?;

            let (_, context) = client.threads(Expansion::ALL).await?.into_parts();

            let context = context.expect("the test server answers threads with a context");
            assert_eq!(
                context.output.is_empty(),
                !reveals_values,
                "under {preset}, the program's output should be shown only with read_values"
            );
            assert!(
                context.session.is_some(),
                "under {preset}, the session stays: it is not the program's data"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn status_reports_the_policy_in_force() -> anyhow::Result<()> {
        for policy in [
            Policy::try_new(Preset::Structure.operations())?,
            Policy::UNRESTRICTED,
        ] {
            let (_server, client, _) = served_under(policy).await?;
            let (status, _) = client.status().await?.into_parts();
            assert_eq!(
                status.access.map(|report| report.known_operations()),
                Some(policy.allowed())
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_override_token_lets_a_call_past_the_policy() -> anyhow::Result<()> {
        let structure = Policy::try_new(Preset::Structure.operations())?;
        let token = OverrideToken::generate()?;
        let (server, client, stop_was_called) = served_under(AccessControl {
            policy: structure,
            override_token: Some(token.clone()),
        })
        .await?;

        assert_refused(client.stop().await, "`stop` needs stop,");
        let wrong = OverrideToken::generate()?;
        assert_refused(
            DapperControlPlaneClient::for_port(server.port)
                .with_override_token(&wrong)
                .stop()
                .await,
            "`stop` needs stop,",
        );
        assert!(!stop_was_called.load(Ordering::Relaxed));

        let overriding =
            DapperControlPlaneClient::for_port(server.port).with_override_token(&token);
        overriding.stop().await?;
        assert!(
            stop_was_called.load(Ordering::Relaxed),
            "the token should let `stop` through"
        );
        let (_, context) = overriding.threads(Expansion::ALL).await?.into_parts();
        assert!(
            !context
                .expect("the test server answers threads with a context")
                .output
                .is_empty(),
            "the token should let the program's output through"
        );
        let (status, _) = overriding.status().await?.into_parts();
        assert_eq!(
            status.access.map(|report| report.known_operations()),
            Some(structure.allowed()),
            "status should report the session's policy, not the override"
        );
        Ok(())
    }

    #[test]
    fn an_override_token_the_session_did_not_issue_is_logged() {
        let issued = OverrideToken::generate().expect("the OS should provide randomness");
        let other = OverrideToken::generate().expect("the OS should provide randomness");
        let structure =
            Policy::try_new(Preset::Structure.operations()).expect("a preset is a whole policy");
        let with_token = DapperControlPlaneHandler::new(
            TestServer::new(Arc::new(AtomicBool::new(false))),
            AccessControl {
                policy: structure,
                override_token: Some(issued.clone()),
            },
        );
        let without_token = DapperControlPlaneHandler::new(
            TestServer::new(Arc::new(AtomicBool::new(false))),
            AccessControl::from(structure),
        );
        let presenting = |token: &OverrideToken| {
            let mut request = Request::new(StopRequest {});
            request.metadata_mut().insert(
                OVERRIDE_TOKEN_KEY,
                MetadataValue::try_from(token.expose()).expect("a token is valid metadata"),
            );
            request
        };

        let logged = logged_by(|| {
            assert!(
                !with_token
                    .control_plane(&Request::new(StopRequest {}))
                    .overridden
            );
            assert!(with_token.control_plane(&presenting(&issued)).overridden);
            assert!(!with_token.control_plane(&presenting(&other)).overridden);
            assert!(!without_token.control_plane(&presenting(&issued)).overridden);
        });

        assert_eq!(
            logged
                .lines()
                .filter(|line| line.contains("dapper_event=override_token_rejected"))
                .count(),
            2,
            "a wrong token and a token for a session without one should be logged: {logged}"
        );
        assert!(
            !logged.contains(issued.expose()) && !logged.contains(other.expose()),
            "the log should hold no token: {logged}"
        );
    }

    #[tokio::test]
    async fn a_session_without_an_override_token_takes_none() -> anyhow::Result<()> {
        let (server, _, stop_was_called) =
            served_under(Policy::try_new(Preset::Structure.operations())?).await?;

        let presented = OverrideToken::generate()?;
        assert_refused(
            DapperControlPlaneClient::for_port(server.port)
                .with_override_token(&presented)
                .stop()
                .await,
            "`stop` needs stop,",
        );
        assert!(!stop_was_called.load(Ordering::Relaxed));
        Ok(())
    }

    #[tokio::test]
    async fn a_rejected_raw_dap_request_reaches_the_client_as_rejected_by_debugger()
    -> anyhow::Result<()> {
        let (_server, client, _) = served_under(Policy::UNRESTRICTED).await?;

        let err = client
            .send_dap_request(
                RequestCommand::from_raw(
                    "readMemory",
                    Some(serde_json::json!({"memoryReference": "0x0", "count": 4})),
                ),
                false,
                60,
            )
            .await
            .expect_err("a rejected readMemory request must fail");
        assert!(
            err.is::<RejectedByDebugger>(),
            "DapRequestRejected must cross send_dap_request as RejectedByDebugger; got {err:?}"
        );
        assert!(!err.is::<DeniedByAccessPolicy>());
        assert_eq!(
            err.to_string(),
            "readMemory request failed: cannot read null address"
        );

        let err = client
            .send_dap_request(
                RequestCommand::from_raw("unclassifiedError", None),
                false,
                60,
            )
            .await
            .expect_err("an unclassified raw DAP error must still fail");
        assert!(
            !err.is::<RejectedByDebugger>() && !err.is::<DeniedByAccessPolicy>(),
            "unclassified errors must stay unclassified; got {err:?}"
        );
        assert_eq!(err.to_string(), "internal proxy failure");
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_raw_request_fails_the_call() -> anyhow::Result<()> {
        let (_server, client, _) =
            served_under(Policy::try_new(Preset::Standard.operations())?).await?;

        let result = client
            .send_dap_request(
                RequestCommand::from_raw(
                    "writeMemory",
                    Some(serde_json::json!({"memoryReference": "0x10", "data": "AA=="})),
                ),
                false,
                60,
            )
            .await
            .map(drop);

        assert_refused(result, "`writeMemory` needs write_memory,");
        Ok(())
    }

    #[test]
    fn other_errors_are_not_rejected_by_debugger() {
        let err = status_error(error_status(&anyhow::anyhow!(
            "Failed to send message from client to the server"
        )));

        assert!(!err.is::<RejectedByDebugger>(), "got {err:?}");
        assert_eq!(
            err.to_string(),
            "Failed to send message from client to the server"
        );
    }

    fn fake_session(id: &str, port: Option<u16>, scope: Option<&str>) -> SessionInfo {
        SessionInfo {
            session_id: id.into(),
            pid: 0,
            control_plane_port: port.and_then(Port::try_new),
            started_at: 0,
            command_line_args: vec![],
            current_working_directory: None,
            scope_id: scope.map(Into::into),
            request_type: None,
            session_type: None,
            program_path: None,
            debuggee_process_id: None,
            debugger_args: None,
            parent_session_id: None,
        }
    }

    #[test]
    fn lock_cache_recovers_from_poison() {
        let client = DapperControlPlaneClient::for_port(Port::try_new(4321).unwrap());
        // Poison the mutex: panic while holding the guard on another thread.
        let cached = client.cached_connection.clone();
        assert!(
            std::thread::spawn(move || {
                let _guard = cached.lock().unwrap();
                panic!("poison the mutex");
            })
            .join()
            .is_err()
        );
        // The helper must recover the poisoned lock, not propagate the error.
        assert!(client.lock_cache().is_none());
    }

    #[test]
    fn resolve_unique_session_empty() {
        let err = resolve_unique_session(vec![], &None, None).unwrap_err();
        assert!(
            err.to_string().contains("No active debug sessions"),
            "got: {err}"
        );
    }

    #[test]
    fn resolve_unique_session_empty_with_scope() {
        let err = resolve_unique_session(vec![], &Some("vscode-1".into()), None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("No active debug sessions"), "got: {msg}");
        assert!(msg.contains("scope 'vscode-1'"), "got: {msg}");
    }

    #[test]
    fn resolve_unique_session_single() {
        let sessions = vec![fake_session("only", Some(12345), None)];
        let session = resolve_unique_session(sessions, &None, None).unwrap();
        assert_eq!(session.control_plane_port.unwrap().get(), 12345);
        assert_eq!(session.session_id, "only".into());
    }

    #[test]
    fn resolve_unique_session_ambiguous_no_scope() {
        let sessions = vec![
            fake_session("a", Some(11111), None),
            fake_session("b", Some(22222), None),
        ];
        let err = resolve_unique_session(sessions, &None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Multiple active debug sessions"), "got: {msg}");
        assert!(msg.contains("--control-port"), "got: {msg}");
        assert!(msg.contains("--scope-id"), "got: {msg}");
        assert!(msg.contains("session 'a' port=11111"), "got: {msg}");
        assert!(msg.contains("session 'b' port=22222"), "got: {msg}");
    }

    #[test]
    fn resolve_unique_session_ambiguous_same_scope() {
        // Same-scope multi-session (e.g. dual-attach C++/Java) is the canonical
        // case where --scope-id alone cannot disambiguate.
        let sessions = vec![
            fake_session("cpp", Some(11111), Some("vscode-7")),
            fake_session("java", Some(22222), Some("vscode-7")),
        ];
        let err = resolve_unique_session(sessions, &Some("vscode-7".into()), None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Multiple active debug sessions"), "got: {msg}");
        assert!(msg.contains("scope 'vscode-7'"), "got: {msg}");
        assert!(msg.contains("--control-port"), "got: {msg}");
        // When scope is already set, the hint should NOT recommend --scope-id again.
        assert!(
            !msg.contains("if it narrows to one"),
            "scope-id hint should be suppressed when scope is already set; got: {msg}"
        );
        assert!(msg.contains("session 'cpp' port=11111"), "got: {msg}");
        assert!(msg.contains("session 'java' port=22222"), "got: {msg}");
    }

    #[test]
    fn resolve_unique_session_ambiguous_with_extra_hint() {
        let sessions = vec![
            fake_session("a", Some(11111), None),
            fake_session("b", Some(22222), None),
        ];
        let err = resolve_unique_session(
            sessions,
            &None,
            Some("MCP tool calls also accept a session_id argument."),
        )
        .unwrap_err();
        let msg = err.to_string();
        // Hint must appear before the candidate list so the message reads
        // coherently end-to-end.
        let hint_pos = msg
            .find("MCP tool calls also accept a session_id argument.")
            .expect("extra hint missing");
        let candidates_pos = msg
            .find("Active candidates:")
            .expect("candidate header missing");
        assert!(
            hint_pos < candidates_pos,
            "extra hint should come before the candidate list; got: {msg}"
        );
    }

    #[test]
    fn resolve_unique_session_single_no_port() {
        let err = resolve_unique_session(vec![fake_session("noport", None, None)], &None, None)
            .unwrap_err();
        assert!(err.to_string().contains("no control port"), "got: {err}");
    }

    #[test]
    fn resolve_unique_session_prefers_root_over_child() {
        // A child session appearing in the parent's scope must not break
        // zero-config targeting: the unique root (no parent) is preferred.
        let sessions = vec![
            fake_session("parent", Some(11111), Some("vscode-7")),
            fake_session("child", Some(22222), Some("vscode-7"))
                .with_parent_session_id(Some("parent".into())),
        ];
        let session = resolve_unique_session(sessions, &Some("vscode-7".into()), None).unwrap();
        assert_eq!(
            session.session_id,
            "parent".into(),
            "should resolve to the root, not the child"
        );
        assert_eq!(session.control_plane_port.unwrap().get(), 11111);
    }

    #[test]
    fn resolve_unique_session_prefers_root_over_multiple_children() {
        let sessions = vec![
            fake_session("parent", Some(11111), None),
            fake_session("child1", Some(22222), None).with_parent_session_id(Some("parent".into())),
            fake_session("child2", Some(33333), None).with_parent_session_id(Some("parent".into())),
        ];
        let session = resolve_unique_session(sessions, &None, None).unwrap();
        assert_eq!(session.session_id, "parent".into());
    }

    #[test]
    fn resolve_unique_session_two_roots_still_ambiguous() {
        // Two roots (no children) remain ambiguous — there is no unique root to
        // prefer, so the user must disambiguate explicitly.
        let sessions = vec![
            fake_session("root-a", Some(11111), None),
            fake_session("root-b", Some(22222), None),
        ];
        let err = resolve_unique_session(sessions, &None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Multiple active debug sessions"), "got: {msg}");
        // The error must render the candidate list so the user can pick one.
        assert!(
            msg.contains("root-a"),
            "candidates should be listed, got: {msg}"
        );
        assert!(
            msg.contains("root-b"),
            "candidates should be listed, got: {msg}"
        );
    }

    #[test]
    fn resolve_unique_session_children_only_is_ambiguous() {
        // No root in scope (only children of parents elsewhere): there is no
        // unique root to prefer, so it stays ambiguous — targeting a child
        // requires an explicit --control-port or session_id.
        let sessions = vec![
            fake_session("child1", Some(11111), None).with_parent_session_id(Some("p1".into())),
            fake_session("child2", Some(22222), None).with_parent_session_id(Some("p2".into())),
        ];
        let err = resolve_unique_session(sessions, &None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Multiple active debug sessions"), "got: {msg}");
        assert!(
            msg.contains("child1"),
            "candidates should be listed, got: {msg}"
        );
        assert!(
            msg.contains("child2"),
            "candidates should be listed, got: {msg}"
        );
    }

    #[test]
    fn resolve_unique_session_root_no_port_errors() {
        // The unique root is preferred, but if it has no control port we report
        // the root-specific error rather than falling through to ambiguity.
        let sessions = vec![
            fake_session("parent", None, Some("vscode-7")),
            fake_session("child", Some(22222), Some("vscode-7"))
                .with_parent_session_id(Some("parent".into())),
        ];
        let err = resolve_unique_session(sessions, &Some("vscode-7".into()), None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("has no control port"), "got: {msg}");
        assert!(
            !msg.contains("Multiple active debug sessions"),
            "should not fall through to ambiguity; got: {msg}"
        );
    }

    #[tokio::test]
    async fn client_with_call_info_sends_metadata_headers_over_grpc() -> anyhow::Result<()> {
        struct CaptureMetadata {
            captured: Arc<Mutex<Option<(crate::CallInfo, bool)>>>,
        }

        #[async_trait::async_trait]
        impl dapper_control_plane_server::DapperControlPlane for CaptureMetadata {
            async fn eval_repl(
                &self,
                request: Request<EvalRequest>,
            ) -> Result<Response<EvalResponse>, Status> {
                let info = crate::CallInfo::from_metadata(request.metadata());
                let has_token = request.metadata().get(OVERRIDE_TOKEN_KEY).is_some();
                *self.captured.lock().unwrap() = Some((info, has_token));
                Ok(Response::new(EvalResponse {
                    response: "ok".to_owned(),
                }))
            }
            async fn stop(
                &self,
                _: Request<StopRequest>,
            ) -> Result<Response<StopResponse>, Status> {
                unimplemented!()
            }
            async fn threads(
                &self,
                _: Request<ThreadsRequest>,
            ) -> Result<Response<ThreadsResponse>, Status> {
                unimplemented!()
            }
            async fn stack_trace(
                &self,
                _: Request<StackTraceRequest>,
            ) -> Result<Response<StackTraceResponse>, Status> {
                unimplemented!()
            }
            async fn scopes(
                &self,
                _: Request<ScopesRequest>,
            ) -> Result<Response<ScopesResponse>, Status> {
                unimplemented!()
            }
            async fn variables(
                &self,
                _: Request<VariablesRequest>,
            ) -> Result<Response<VariablesResponse>, Status> {
                unimplemented!()
            }
            async fn set_variable(
                &self,
                _: Request<SetVariableRequest>,
            ) -> Result<Response<SetVariableResponse>, Status> {
                unimplemented!()
            }
            async fn set_breakpoints(
                &self,
                _: Request<SetBreakpointsRequest>,
            ) -> Result<Response<SetBreakpointsResponse>, Status> {
                unimplemented!()
            }
            async fn set_exception_breakpoints(
                &self,
                _: Request<SetExceptionBreakpointsRequest>,
            ) -> Result<Response<SetExceptionBreakpointsResponse>, Status> {
                unimplemented!()
            }
            async fn navigate(
                &self,
                _: Request<NavigateRequest>,
            ) -> Result<Response<NavigateResponse>, Status> {
                unimplemented!()
            }
            async fn send_dap_request(
                &self,
                _: Request<RawDapRequest>,
            ) -> Result<Response<RawDapResponse>, Status> {
                unimplemented!()
            }
            async fn capabilities(
                &self,
                _: Request<CapabilitiesRequest>,
            ) -> Result<Response<CapabilitiesResponse>, Status> {
                unimplemented!()
            }
            async fn status(
                &self,
                _: Request<StatusRequest>,
            ) -> Result<Response<StatusResponse>, Status> {
                unimplemented!()
            }
        }

        let captured = Arc::new(Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = Port::try_new(listener.local_addr()?.port()).expect("non-zero port");
        let service = dapper_control_plane_server::DapperControlPlaneServer::new(CaptureMetadata {
            captured: captured.clone(),
        });
        let server_task = tokio::spawn(async move {
            let _ = Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await;
        });

        let token = OverrideToken::generate()?;
        let info = crate::CallInfo {
            caller: Some("claude-code".to_owned()),
            reason: Some("vérifier le total / 合計確認".to_owned()),
        };
        let base = DapperControlPlaneClient::for_port(port).with_override_token(&token);
        let client = base.with_call_info(info.clone());
        let response = client
            .eval_repl("1 + 1", None, EvaluateContext::Repl)
            .await?;
        assert_eq!(response, "ok");

        let (received_info, has_token) = captured
            .lock()
            .unwrap()
            .take()
            .expect("server should have captured metadata");
        assert_eq!(received_info, info);
        assert!(
            has_token,
            "with_call_info must preserve an existing override token"
        );

        server_task.abort();
        Ok(())
    }
}
