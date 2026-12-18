// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use dapper_control_api::AccessControl;
use dapper_control_api::CallGuard;
use dapper_control_api::ControlPlaneResult;
use dapper_control_api::ControlPlaneServer;
use dapper_control_api::DapperControlPlane;
use dapper_dap_protocol::data_types::FrameId;
use dapper_dap_protocol::data_types::SourceBreakpoint;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::data_types::VariablesReference;
use dapper_dap_protocol::enums::EvaluateContext;
use dapper_dap_protocol::protocol as dap;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_proxy_server::ControlPlaneStatus;
use dapper_proxy_server::DapperEvent;
use dapper_proxy_server::ProxyClient;
use dapper_proxy_server::RequestTimedOutError;
use dapper_session::CapabilitiesResult;
use dapper_session::Expansion;
use dapper_session::NavigationResult;
use dapper_session::NavigationType;
use dapper_session::Port;
use dapper_session::RawDapResult;
use dapper_session::ScopeId;
use dapper_session::ScopesResult;
use dapper_session::SessionId;
use dapper_session::SetBreakpointsResult;
use dapper_session::SetExceptionBreakpointsResult;
use dapper_session::SetVariableResult;
use dapper_session::StackTraceResult;
use dapper_session::StatusResult;
use dapper_session::ThreadsResult;
use dapper_session::VariablesResult;
use dapper_session::observation::CallKind;
use dapper_session::observation::Labels;

/// A hook that tears down child sessions before the parent proxy shuts down.
/// Kept generic (a boxed async closure) so this crate has no upward dependency
/// on the CLI's child supervisor.
pub type ChildTeardownHook =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Clone)]
struct DapperControlPlaneServiceImpl {
    proxy_server_abort: tokio::task::AbortHandle,
    proxy_client: ProxyClient,
    /// Optional hook to tear down child sessions before this proxy stops, so an
    /// MCP/CLI `stop` of the parent does not orphan its children.
    child_teardown: Option<ChildTeardownHook>,
}

impl DapperControlPlaneServiceImpl {
    fn structured<T>(&self, result: T) -> ControlPlaneResult<T> {
        let context = self.proxy_client.debug_session_tracker().response_context();
        ControlPlaneResult { result, context }
    }
}

#[async_trait]
impl DapperControlPlane for DapperControlPlaneServiceImpl {
    fn observation_enabled(&self) -> bool {
        self.proxy_client.observation_enabled()
    }

    fn observe_call(
        &self,
        kind: CallKind,
        labels: Labels,
        overridden: bool,
    ) -> Option<(Self, CallGuard)> {
        let (proxy_client, guard) = self.proxy_client.observe_call(kind, labels, overridden)?;
        let service = Self {
            proxy_client,
            child_teardown: self.child_teardown.clone(),
            proxy_server_abort: self.proxy_server_abort.clone(),
        };
        Some((service, guard.with_timeout_error::<RequestTimedOutError>()))
    }

    async fn eval_repl(
        &self,
        command: &str,
        frame_id: Option<FrameId>,
        context: EvaluateContext,
    ) -> anyhow::Result<String> {
        self.proxy_client
            .evaluate(command.to_owned(), frame_id, context)
            .await
    }

    async fn stop(&self) -> anyhow::Result<()> {
        let child_teardown = self.child_teardown.clone();
        let proxy_client = self.proxy_client.clone();
        let proxy_server_abort = self.proxy_server_abort.clone();

        // Run teardown on a detached task so a client disconnect or RPC timeout
        // cannot cancel child teardown, the DAP stop exchange, or proxy abort
        // mid-flight.
        let teardown_task = tokio::spawn(async move {
            // Tear down child sessions first (children-before-parent) so an MCP/CLI
            // `stop` of the parent doesn't orphan them.
            if let Some(teardown) = child_teardown {
                teardown().await;
            }
            let request = dap::Request::new(proxy_client.debug_session_tracker().stop_request());
            let timeout = proxy_client.config().stop.timeout();
            let deadline = tokio::time::Instant::now() + timeout;
            match proxy_client
                .send_message_with_timeout(request, timeout)
                .await
            {
                Ok(reply) => {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    match tokio::time::timeout(remaining, reply.response).await {
                        Ok(Ok(response)) if !response.success => {
                            tracing::warn!(
                                "DAP stop request rejected during control-plane stop: {}",
                                response.error_message()
                            );
                        }
                        Ok(Ok(_)) => {}
                        Ok(Err(_)) => {
                            tracing::debug!(
                                "Proxy closed before answering DAP stop request during control-plane stop"
                            );
                        }
                        Err(_) => {
                            tracing::warn!(
                                "Timed out waiting for DAP stop response after {timeout:?}"
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("DAP stop request failed during control-plane stop: {e:#}");
                }
            }

            proxy_server_abort.abort();
        });

        teardown_task
            .await
            .map_err(|e| anyhow::anyhow!("Control-plane stop task failed: {e}"))?;
        Ok(())
    }

    async fn threads(
        &self,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<ThreadsResult>> {
        let result = self.proxy_client.threads(expansion).await?;
        Ok(self.structured(result))
    }

    async fn stack_trace(
        &self,
        thread_id: ThreadId,
        start_frame: Option<i64>,
        levels: Option<i64>,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<StackTraceResult>> {
        let result = self
            .proxy_client
            .stack_trace(thread_id, start_frame, levels, expansion)
            .await?;
        Ok(self.structured(result))
    }

    async fn scopes(
        &self,
        frame_id: FrameId,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<ScopesResult>> {
        let result = self.proxy_client.scopes(frame_id, expansion).await?;
        Ok(self.structured(result))
    }

    async fn variables(
        &self,
        variables_reference: VariablesReference,
    ) -> anyhow::Result<ControlPlaneResult<VariablesResult>> {
        let result = self.proxy_client.variables(variables_reference).await?;
        Ok(self.structured(result))
    }

    async fn navigate(
        &self,
        navigation_type: NavigationType,
        thread_id: ThreadId,
        single_thread: Option<bool>,
    ) -> anyhow::Result<ControlPlaneResult<NavigationResult>> {
        let result = self
            .proxy_client
            .navigate(navigation_type, thread_id, single_thread)
            .await?;
        Ok(self.structured(result))
    }

    async fn set_variable(
        &self,
        variables_reference: VariablesReference,
        name: &str,
        value: &str,
    ) -> anyhow::Result<ControlPlaneResult<SetVariableResult>> {
        let result = self
            .proxy_client
            .set_variable(variables_reference, name, value)
            .await?;
        Ok(self.structured(result))
    }

    async fn set_breakpoints(
        &self,
        source_path: &str,
        clear_existing: bool,
        breakpoint_specs: &[SourceBreakpoint],
    ) -> anyhow::Result<ControlPlaneResult<SetBreakpointsResult>> {
        let result = self
            .proxy_client
            .set_breakpoints(source_path, clear_existing, breakpoint_specs)
            .await?;
        Ok(self.structured(result))
    }

    async fn set_exception_breakpoints(
        &self,
        filters: &[String],
        clear_existing: bool,
    ) -> anyhow::Result<ControlPlaneResult<SetExceptionBreakpointsResult>> {
        let result = self
            .proxy_client
            .set_exception_breakpoints(filters, clear_existing)
            .await?;
        Ok(self.structured(result))
    }

    async fn send_dap_request(
        &self,
        command: RequestCommand,
        wait_for_event: bool,
        timeout_seconds: u64,
    ) -> anyhow::Result<RawDapResult> {
        self.proxy_client
            .send_raw_dap_request(command, wait_for_event, timeout_seconds)
            .await
    }

    async fn capabilities(&self) -> anyhow::Result<ControlPlaneResult<CapabilitiesResult>> {
        let capabilities = self
            .proxy_client
            .debug_session_tracker()
            .adapter_capabilities();
        Ok(ControlPlaneResult {
            result: CapabilitiesResult(capabilities),
            context: None,
        })
    }

    async fn status(&self) -> anyhow::Result<ControlPlaneResult<StatusResult>> {
        Ok(self.structured(StatusResult::default()))
    }
}

fn send_dapper_event(
    proxy_client: ProxyClient,
    serve_result: &anyhow::Result<ControlPlaneServer>,
    session_id: SessionId,
) {
    let event = match serve_result.as_ref() {
        Ok(control_plane_server) => DapperEvent::ControlPlaneStatus(ControlPlaneStatus::success(
            session_id,
            control_plane_server.port,
        )),
        Err(err) => DapperEvent::ControlPlaneStatus(ControlPlaneStatus::failure(
            session_id,
            format!("{err:#}"),
        )),
    };

    let _ = proxy_client.send_dapper_event(event);
}

/// What [`start_control_plane`] needs to serve a proxy session's control plane.
pub struct ControlPlaneParams {
    /// The port to bind, or `None` for one the OS picks.
    pub port: Option<Port>,
    pub proxy_client: ProxyClient,
    /// Aborts the proxy server task when the control plane's `stop` runs.
    pub proxy_server_abort: tokio::task::AbortHandle,
    pub session_id: SessionId,
    pub scope_id: Option<ScopeId>,
    /// Tears down child sessions before `stop` stops this one.
    pub child_teardown: Option<ChildTeardownHook>,
    /// What control-plane callers may do.
    pub access: AccessControl,
}

pub async fn start_control_plane(params: ControlPlaneParams) -> anyhow::Result<ControlPlaneServer> {
    let ControlPlaneParams {
        port,
        proxy_client,
        proxy_server_abort,
        session_id,
        scope_id,
        child_teardown,
        access,
    } = params;
    let handler = DapperControlPlaneServiceImpl {
        proxy_server_abort,
        proxy_client: proxy_client.clone(),
        child_teardown,
    };

    let result =
        dapper_control_api::serve_with_session(port, handler, access, Some(session_id.clone()))
            .await;

    let port = result.as_ref().ok().map(|server| server.port);
    proxy_client
        .debug_session_tracker()
        .register_control_plane(port, scope_id);

    send_dapper_event(proxy_client, &result, session_id);

    result
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use dapper_config::DapperConfig;
    use dapper_dap_protocol::data_types::Seq;
    use dapper_dap_protocol::protocol::Message;
    use dapper_dap_protocol::protocol::Response;
    use dapper_dap_protocol::responses::ResponseBody;
    use dapper_proxy_server::Backend;
    use dapper_proxy_server::ClientId;
    use dapper_proxy_server::DuplexChannel;
    use dapper_proxy_server::ProxyServer;
    use tokio::net::TcpListener;
    use tokio::sync::Notify;
    use tokio::sync::oneshot;

    use super::*;

    mod observation;

    struct StopTestHarness {
        service: Arc<DapperControlPlaneServiceImpl>,
        adapter: DuplexChannel,
        main_client: DuplexChannel,
        proxy_handle: tokio::task::JoinHandle<anyhow::Result<()>>,
    }

    async fn setup_stop_harness(
        config: DapperConfig,
        child_teardown: Option<ChildTeardownHook>,
    ) -> StopTestHarness {
        setup_harness(config, child_teardown, None).await
    }

    async fn setup_harness(
        config: DapperConfig,
        child_teardown: Option<ChildTeardownHook>,
        watch: Option<AccessControl>,
    ) -> StopTestHarness {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, write) = stream.into_split();
            DuplexChannel::from_streams(Box::new(write), Box::new(read))
        });

        let backend = Backend::from_tcp("127.0.0.1", port).await.unwrap();
        let adapter = accept.await.unwrap();
        let mut proxy = ProxyServer::new(backend, config, None, SessionId::generate(), None);
        if let Some(access) = watch {
            proxy = proxy.with_observation(access.policy).unwrap();
        }
        let proxy_client = proxy.create_client(ClientId::new("control-plane"));
        let (main_server_side, main_client) = DuplexChannel::in_memory(4096);
        let proxy_handle = tokio::spawn(proxy.run(main_server_side));
        let service = Arc::new(DapperControlPlaneServiceImpl {
            proxy_server_abort: proxy_handle.abort_handle(),
            proxy_client,
            child_teardown,
        });

        StopTestHarness {
            service,
            adapter,
            main_client,
            proxy_handle,
        }
    }

    fn disconnect_response(request_seq: Seq) -> Message {
        Response {
            seq: Seq(1),
            request_seq,
            success: true,
            message: None,
            body: ResponseBody::Disconnect,
        }
        .into()
    }

    #[tokio::test]
    async fn stop_waits_for_adapters_disconnect_reply_before_aborting_proxy() {
        let mut harness = setup_stop_harness(DapperConfig::default(), None).await;
        let service = Arc::clone(&harness.service);
        let stop_handle = tokio::spawn(async move { service.stop().await });

        let Message::Request(req) = harness.adapter.recv().await.unwrap().unwrap() else {
            panic!("expected disconnect request");
        };
        assert!(matches!(req.command, RequestCommand::Disconnect(_)));

        // Proxy must stay alive while the adapter has not yet answered disconnect.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !harness.proxy_handle.is_finished(),
            "stop must wait for the adapter's disconnect reply before aborting the proxy"
        );
        assert!(
            !stop_handle.is_finished(),
            "stop must not return before the adapter answers disconnect"
        );

        harness
            .adapter
            .send(disconnect_response(req.seq))
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), stop_handle)
            .await
            .expect("stop should finish after disconnect reply")
            .unwrap()
            .expect("stop should return Ok");
        let join_err = tokio::time::timeout(Duration::from_secs(5), harness.proxy_handle)
            .await
            .expect("proxy handle should finish after stop aborts it")
            .expect_err("stop ends the proxy by aborting its task");
        assert!(join_err.is_cancelled());
    }

    #[tokio::test]
    async fn stop_completes_teardown_even_when_caller_future_is_cancelled() {
        let (started_tx, started_rx) = oneshot::channel();
        let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
        let release_child = Arc::new(Notify::new());
        let child_finished = Arc::new(AtomicBool::new(false));

        let hook: ChildTeardownHook = {
            let release_child = Arc::clone(&release_child);
            let child_finished = Arc::clone(&child_finished);
            Arc::new(move || {
                let started_tx = Arc::clone(&started_tx);
                let release_child = Arc::clone(&release_child);
                let child_finished = Arc::clone(&child_finished);
                Box::pin(async move {
                    if let Some(tx) = started_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    release_child.notified().await;
                    child_finished.store(true, Ordering::Release);
                })
            })
        };

        let mut harness = setup_stop_harness(DapperConfig::default(), Some(hook)).await;

        // Start `stop()`, wait until child teardown is in flight, then drop the
        // caller's future as tonic does when a gRPC client disconnects.
        {
            let stop_fut = harness.service.stop();
            tokio::pin!(stop_fut);
            tokio::select! {
                _ = &mut stop_fut => panic!("stop should still be blocked in child teardown"),
                _ = started_rx => {}
            }
        }

        // Unblock child teardown: the detached task must finish child teardown,
        // send disconnect, wait for its reply, and abort the proxy.
        release_child.notify_one();

        let Message::Request(req) =
            tokio::time::timeout(Duration::from_secs(5), harness.adapter.recv())
                .await
                .expect("detached stop task must still send disconnect")
                .unwrap()
                .unwrap()
        else {
            panic!("expected disconnect request");
        };
        assert!(matches!(req.command, RequestCommand::Disconnect(_)));
        assert!(
            child_finished.load(Ordering::Acquire),
            "child teardown must complete before disconnect is sent"
        );

        harness
            .adapter
            .send(disconnect_response(req.seq))
            .await
            .unwrap();

        let join_err = tokio::time::timeout(Duration::from_secs(5), harness.proxy_handle)
            .await
            .expect("detached stop task must still abort the proxy")
            .expect_err("stop ends the proxy by aborting its task");
        assert!(join_err.is_cancelled());
    }

    #[tokio::test]
    async fn stop_aborts_proxy_when_adapter_does_not_answer_within_timeout() {
        let mut config = DapperConfig::default();
        config.stop.timeout_seconds = 1;
        let mut harness = setup_stop_harness(config, None).await;
        let service = Arc::clone(&harness.service);
        let stop_handle = tokio::spawn(async move { service.stop().await });

        let Message::Request(req) = harness.adapter.recv().await.unwrap().unwrap() else {
            panic!("expected disconnect request");
        };
        assert!(matches!(req.command, RequestCommand::Disconnect(_)));

        // Deliberately never reply; stop must still finish and abort the proxy.
        tokio::time::timeout(Duration::from_secs(5), stop_handle)
            .await
            .expect("stop must bound its wait on an unresponsive adapter")
            .unwrap()
            .expect("stop should return Ok after timing out");
        let join_err = tokio::time::timeout(Duration::from_secs(5), harness.proxy_handle)
            .await
            .expect("proxy handle should finish after stop timeout")
            .expect_err("stop ends the proxy by aborting its task");
        assert!(join_err.is_cancelled());
    }
}
