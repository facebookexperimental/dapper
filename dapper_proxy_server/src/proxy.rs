// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use dapper_config::DapperConfig;
use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::events::EventKind;
use dapper_dap_protocol::protocol as dap;
use dapper_dap_protocol::protocol::Message;
use dapper_dap_protocol::protocol::ProtocolError;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_session::SessionId;
use dapper_session::SessionStore;
use dapper_tracing::events::TelemetryEvent;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use crate::backend::Backend;
use crate::client::ClientId;
use crate::client::Dispatch;
use crate::client::EventChannel;
use crate::client::PendingReply;
use crate::client::ProxyClient;
use crate::client::ProxyRequest;
use crate::debug_session_tracker::BreakpointDiff;
use crate::debug_session_tracker::ClientType;
use crate::debug_session_tracker::DebugSessionTracker;
use crate::observation::Origin;
use crate::session_stamp;
use crate::transport::DuplexChannel;
use crate::transport::ReadChannel;
use crate::transport::WriteChannel;

/// How long `ProxyServer::run` waits for a spawned adapter process to exit
/// after closing its stdin before killing it.
const ADAPTER_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
enum MainClient {
    External,
    Headless,
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub struct ClientSeq(Seq);
#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub struct BackendSeq(Seq);

#[derive(Debug, Default)]
struct MessageRemapperInner {
    pub forward: HashMap<ClientSeq, BackendSeq>,
    pub reverse: HashMap<BackendSeq, ClientSeq>,
}

#[derive(Debug, Clone)]
pub struct MessageRemapper {
    inner: Arc<Mutex<MessageRemapperInner>>,
}

impl MessageRemapper {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MessageRemapperInner::default())),
        }
    }

    /// Acquire the lock, recovering from poisoning. Refusing the state
    /// after a panic would drop every subsequent mapping — a client would
    /// never receive its response — while recovery risks at most the one
    /// mapping a panicking writer had in flight.
    fn locked(&self) -> std::sync::MutexGuard<'_, MessageRemapperInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn map(&self, client_seq: ClientSeq, backend_seq: BackendSeq) -> BackendSeq {
        let mut inner = self.locked();
        if let Some(old_backend_seq) = inner.forward.insert(client_seq, backend_seq) {
            inner.reverse.remove(&old_backend_seq);
        }
        inner.reverse.insert(backend_seq, client_seq);
        backend_seq
    }

    pub fn unmap(&self, backend_seq: BackendSeq) -> Option<ClientSeq> {
        let mut inner = self.locked();
        let client_seq = inner.reverse.remove(&backend_seq);
        if let Some(client_seq) = client_seq {
            inner.forward.remove(&client_seq);
        }
        client_seq
    }

    /// Read-only forward lookup: client seq → backend seq.
    ///
    /// Used to translate references inside other messages (e.g. `cancel`'s
    /// `requestId`) without consuming the mapping — the referenced request is
    /// still in flight and its response will trigger the eventual `unmap`.
    pub fn lookup_backend(&self, client_seq: ClientSeq) -> Option<BackendSeq> {
        self.locked().forward.get(&client_seq).copied()
    }
}

/// Translate a `cancel` request's `requestId` from the client's seq frame to
/// the backend's. On a lookup miss (usually the response already arrived) the
/// `requestId` is dropped: the client's number could name an unrelated adapter
/// request, while a cancel without one cancels no request.
///
/// IMPORTANT: only call from the main-client → backend path. Secondary
/// clients (control plane / agents) already produce `requestId` values in
/// the backend's seq frame and must bypass this translation — invoking it
/// on that path would silently double-translate.
fn translate_cancel(request: &mut dap::Request, remapper: &MessageRemapper) {
    let RequestCommand::Cancel(Some(args)) = &mut request.command else {
        return;
    };
    let Some(referenced_client_seq) = args.request_id else {
        return;
    };
    let referenced = ClientSeq(Seq::from(referenced_client_seq));
    args.request_id = remapper
        .lookup_backend(referenced)
        .map(|backend| i64::from(backend.0));
    if args.request_id.is_none() {
        tracing::debug!(
            client_request_id = referenced_client_seq,
            "cancel references unknown client request_id (response may have already arrived); dropping it"
        );
    }
}

/// Hands the adapter's replies to the secondary clients waiting for them:
/// each response by its request's backend seq, and the next stopped, exited
/// or terminated event to every request sent before it. A reply waits for its
/// client however much other traffic the adapter sends meanwhile.
#[derive(Clone, Default)]
struct PendingReplies {
    inner: Arc<Mutex<PendingRepliesInner>>,
}

#[derive(Default)]
struct PendingRepliesInner {
    responses: HashMap<BackendSeq, oneshot::Sender<dap::Response>>,
    stops: Vec<oneshot::Sender<dap::Event>>,
}

impl PendingReplies {
    fn locked(&self) -> std::sync::MutexGuard<'_, PendingRepliesInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Call before the request is written, so its reply can't arrive first.
    fn register(
        &self,
        tracker: &DebugSessionTracker,
        request: &dap::Request,
        origin: Origin,
        expected_parent: Option<Seq>,
    ) -> (
        oneshot::Receiver<dap::Response>,
        oneshot::Receiver<dap::Event>,
    ) {
        let (response_tx, response) = oneshot::channel();
        let (stop_tx, stop) = oneshot::channel();
        let mut inner = self.locked();
        // A session that never stops again would otherwise keep a dead stop
        // waiter for every request.
        inner.responses.retain(|_, waiter| !waiter.is_closed());
        inner.stops.retain(|waiter| !waiter.is_closed());
        tracker.track_dispatch(request, origin, expected_parent);
        inner.responses.insert(BackendSeq(request.seq), response_tx);
        inner.stops.push(stop_tx);
        (response, stop)
    }

    fn track_event(
        &self,
        tracker: &DebugSessionTracker,
        event: &dap::Event,
        source: MessageSource,
    ) -> Vec<oneshot::Sender<dap::Event>> {
        // Match registration and stop tracking under the same lock: a request
        // dispatched after this stop must not receive it. Wake callers outside.
        let mut stops = matches!(
            event.event,
            EventKind::Stopped(_) | EventKind::Exited(_) | EventKind::Terminated(_)
        )
        .then(|| self.locked());
        if source == MessageSource::Backend {
            tracker.track_event_from_backend(event);
        }
        stops
            .as_mut()
            .map(|inner| std::mem::take(&mut inner.stops))
            .unwrap_or_default()
    }

    fn route(
        &self,
        message: &Message,
        tracker: &DebugSessionTracker,
        source: MessageSource,
    ) -> Option<(String, BreakpointDiff)> {
        match message {
            Message::Response(response) => {
                let changes = if source == MessageSource::Backend {
                    tracker.track_response_from_backend(response)
                } else {
                    None
                };
                let waiter = self
                    .locked()
                    .responses
                    .remove(&BackendSeq(response.request_seq));
                if let Some(waiter) = waiter {
                    let _ = waiter.send(response.clone());
                }
                changes
            }
            Message::Event(event) => {
                for waiter in self.track_event(tracker, event, source) {
                    let _ = waiter.send(event.clone());
                }
                None
            }
            _ => None,
        }
    }
}

/// Records when the proxy last received a message from the debug adapter,
/// including secondary-client responses not forwarded to the main client.
#[derive(Clone, Debug)]
pub struct BackendActivity {
    origin: tokio::time::Instant,
    last_activity_ms: Arc<AtomicU64>,
}

impl Default for BackendActivity {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendActivity {
    pub fn new() -> Self {
        Self {
            origin: tokio::time::Instant::now(),
            last_activity_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn record(&self) {
        let elapsed_ms = u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_activity_ms.store(elapsed_ms, Ordering::Release);
    }

    pub(crate) fn last_activity(&self) -> tokio::time::Instant {
        self.origin + Duration::from_millis(self.last_activity_ms.load(Ordering::Acquire))
    }
}

struct BackendToClient {
    backend_read: ReadChannel,
    event_channel_rx: mpsc::UnboundedReceiver<Message>,
    main_client: WriteChannel,
    pending_replies: PendingReplies,
    remapper: MessageRemapper,
    debug_session_tracker: DebugSessionTracker,
    session_stamp: Option<SessionId>,
    backend_activity: BackendActivity,
}

/// Shared backend writer that allows both the main client (VS Code) and
/// secondary clients (control plane) to write to the debug adapter.
///
/// Uses `tokio::sync::Mutex` so the lock can be held across `.await` points
/// (the `send` method flushes the underlying writer). In the common case
/// only one task is writing at a time, so the lock is uncontended and cheap.
type SharedBackendWriter = Arc<tokio::sync::Mutex<WriteChannel>>;

/// Where a message passing through the proxy originated.
///
/// Proxy-generated events must not feed back into the tracker.
#[derive(strum::Display, Clone, Copy, PartialEq, Eq, Debug)]
enum MessageSource {
    MainClient,
    ControlPlane,
    Backend,
    EventChannel,
}

pub struct ProxyServer {
    backend: Backend,
    /// Requests from secondary clients; the main client writes to the backend directly.
    to_backend_rx: mpsc::UnboundedReceiver<ProxyRequest>,
    /// This sender will be cloned and passed to the client
    to_backend_tx: mpsc::UnboundedSender<ProxyRequest>,
    /// EventChannel for proxy-generated events (cloned for each client)
    event_channel: EventChannel,
    /// Receiver for EventChannel messages to reach the main client
    event_channel_rx: mpsc::UnboundedReceiver<Message>,
    /// Tracks debug session state including breakpoints
    debug_session_tracker: DebugSessionTracker,
    /// Dapper configuration
    config: DapperConfig,
    /// Session id stamped onto launch/attach payloads; `None` when disabled.
    session_stamp: Option<SessionId>,
    /// Shared by every client so their breakpoint updates don't interleave.
    breakpoint_update_lock: Arc<tokio::sync::Mutex<()>>,
    /// Tracks when the backend adapter last sent any DAP message.
    backend_activity: BackendActivity,
}

impl ProxyServer {
    pub fn new(
        backend: Backend,
        config: DapperConfig,
        sessions: Option<SessionStore>,
        session_id: SessionId,
        parent_session_id: Option<SessionId>,
    ) -> Self {
        let (to_backend_tx, to_backend_rx) = mpsc::unbounded_channel();

        let (event_channel, event_channel_rx) = EventChannel::new_pair();

        let session_stamp = config.protocol.stamp_session_id.then(|| session_id.clone());
        let debug_session_tracker = DebugSessionTracker::new(session_id, config.clone(), sessions)
            .with_parent_session_id(parent_session_id)
            .with_adapter(backend.adapter().map(str::to_owned));

        Self {
            backend,
            to_backend_rx,
            to_backend_tx,
            event_channel,
            event_channel_rx,
            debug_session_tracker,
            config,
            session_stamp,
            breakpoint_update_lock: Arc::default(),
            backend_activity: BackendActivity::new(),
        }
    }

    /// Opt in before creating any clients. A preexisting client would miss
    /// call attribution, including whether a request used a policy override.
    pub fn with_observation(mut self, policy: dapper_access::Policy) -> anyhow::Result<Self> {
        self.debug_session_tracker.enable_observation(policy)?;
        Ok(self)
    }

    pub fn backend_activity(&self) -> BackendActivity {
        self.backend_activity.clone()
    }

    pub fn create_client(&self, id: ClientId) -> ProxyClient {
        let event_channel = self.event_channel.clone();
        ProxyClient::new(
            id,
            self.to_backend_tx.clone(),
            event_channel,
            self.debug_session_tracker.clone(),
            self.config.clone(),
            self.breakpoint_update_lock.clone(),
        )
    }

    pub async fn run(self, main_client: DuplexChannel) -> anyhow::Result<()> {
        self.run_with_client(main_client, MainClient::External)
            .await
    }

    /// Run with a `SessionInitializer`, whose final disconnect is only a fallback.
    pub async fn run_headless(self, main_client: DuplexChannel) -> anyhow::Result<()> {
        self.run_with_client(main_client, MainClient::Headless)
            .await
    }

    async fn run_with_client(
        self,
        main_client: DuplexChannel,
        kind: MainClient,
    ) -> anyhow::Result<()> {
        let (main_client_read, main_client_write) = main_client.into_channels();

        let remapper = MessageRemapper::new();

        let (backend_read, backend_write) = self.backend.duplex.into_channels();
        let shared_backend_write: SharedBackendWriter =
            Arc::new(tokio::sync::Mutex::new(backend_write));

        // Shared sequence counter so the main-client path and the
        // secondary-client path never collide on backend seq numbers.
        let backend_seq = Arc::new(AtomicI64::new(1));
        let pending_replies = PendingReplies::default();

        // The main client writes directly to the backend via the shared
        // writer, bypassing the mpsc→oneshot round-trip that secondary
        // clients (control plane) use. This eliminates the per-message
        // task context-switch that was serialising all VS Code requests
        // and causing visible latency on every F10/F11 step.
        let client_to_backend_task = Self::main_client_to_backend(
            main_client_read,
            kind,
            shared_backend_write.clone(),
            remapper.clone(),
            self.debug_session_tracker.clone(),
            backend_seq.clone(),
            self.session_stamp.clone(),
        );

        let backend_to_main_client_and_listeners_task =
            Self::backend_to_main_client_and_listeners(BackendToClient {
                backend_read,
                event_channel_rx: self.event_channel_rx,
                main_client: main_client_write,
                pending_replies: pending_replies.clone(),
                remapper,
                debug_session_tracker: self.debug_session_tracker.clone(),
                session_stamp: self.session_stamp,
                backend_activity: self.backend_activity,
            });

        let client_requests_task = Self::handle_client_requests(
            self.to_backend_rx,
            shared_backend_write,
            pending_replies,
            backend_seq,
            self.debug_session_tracker.clone(),
        );

        // The first task to finish (normally the main client disconnecting)
        // tears the whole proxy down. A `select!` over spawned JoinHandles
        // would leak the losing tasks: `handle_client_requests` keeps a
        // clone of the shared backend writer alive, so the adapter's stdin
        // never closes and the `backend.handle` await below can hang
        // forever. A JoinSet lets us abort the survivors.
        let mut tasks = JoinSet::new();
        tasks.spawn(async move { ("Client to backend", client_to_backend_task.await) });
        tasks.spawn(async move {
            (
                "Backend to main client and listeners",
                backend_to_main_client_and_listeners_task.await,
            )
        });
        tasks.spawn(async move { ("Client requests", client_requests_task.await) });

        let pipeline_result = match tasks.join_next().await {
            Some(Ok((task_name, result))) => Self::handle_task_completion(task_name, Ok(result)),
            Some(Err(e)) => Self::handle_task_completion("Proxy pipeline", Err(e)),
            None => Ok(()),
        };

        // Abort the remaining tasks and wait for them to finish so the
        // shared backend writer is dropped before waiting on the adapter.
        tasks.shutdown().await;

        if let Some(handle) = self.backend.handle {
            handle.wait_or_kill(ADAPTER_EXIT_TIMEOUT).await?;
        }

        pipeline_result
    }

    async fn handle_client_requests(
        mut to_backend_rx: mpsc::UnboundedReceiver<ProxyRequest>,
        backend_write: SharedBackendWriter,
        pending_replies: PendingReplies,
        backend_seq: Arc<AtomicI64>,
        debug_session_tracker: DebugSessionTracker,
    ) -> anyhow::Result<()> {
        while let Some(ProxyRequest {
            origin,
            expected_parent,
            client_id,
            mut request,
            dispatch,
            result,
        }) = to_backend_rx.recv().await
        {
            // A timeout cancel still targets an in-flight request even when
            // the bounded wait for the proxy to send it has expired.
            let mut writer = backend_write.lock().await;
            if dispatch == Dispatch::WhileWaiting && result.is_closed() {
                continue;
            }
            tracing::debug!("Forwarding message to backend from client {client_id:?}: {request:?}");

            let seq = Seq(backend_seq.fetch_add(1, SeqCst));
            request.seq = seq;

            // Secondary clients see backend seqs directly via
            // `PendingReply { seq, .. }` from previous requests they made and
            // are required to build any seq references (e.g.
            // `cancel.requestId`) using those backend-frame values. There is
            // no type-level enforcement: do NOT forward `requestId` values
            // from any external source (e.g. an MCP tool input piping a
            // user-specified seq) through this path without translation. See
            // the doc on `translate_cancel` for the matching invariant.
            let (response, stop) =
                pending_replies.register(&debug_session_tracker, &request, origin, expected_parent);
            let msg: Message = request.into();
            debug_session_tracker.track_message_from_client(&msg, ClientType::Secondary);
            tracing::trace!(target: "dap", source = %MessageSource::ControlPlane, message = ?msg);
            writer.send(msg).await?;
            drop(writer);

            let reply = PendingReply {
                seq,
                response,
                stop,
            };
            if let Err(r) = result.send(reply)
                && dispatch == Dispatch::WhileWaiting
            {
                tracing::error!("Client disconnected before receiving result: {r:?}");
            }
        }

        Ok(())
    }

    async fn backend_to_main_client_and_listeners(args: BackendToClient) -> anyhow::Result<()> {
        let BackendToClient {
            backend_read,
            mut event_channel_rx,
            mut main_client,
            pending_replies,
            remapper,
            debug_session_tracker,
            session_stamp,
            backend_activity,
        } = args;
        let mut event_seq_counter: i64 = 1;
        // `Message::read` is not cancel-safe: restarting it whenever an injected
        // event wins the `select!` would drop a half-read adapter message.
        let mut backend_recv = pin!(recv_owned(backend_read));

        loop {
            let (mut message, source) = tokio::select! {
                // Messages from backend process (debugger)
                (read, result) = &mut backend_recv => {
                    backend_recv.set(recv_owned(read));
                    match result {
                        Ok(Some(msg)) => {
                            backend_activity.record();
                            (msg, MessageSource::Backend)
                        }
                        Ok(None) => break, // Backend closed
                        Err(ProtocolError::MessageTooLarge(dropped)) => {
                            backend_activity.record();
                            tracing::warn!(
                                dapper_event = %TelemetryEvent::DapMessageDropped,
                                length = dropped.length,
                                kind = %dropped.kind,
                                "Dropped {dropped} from the debug adapter: it was over the size limit"
                            );
                            debug_session_tracker.observe_dropped(&dropped.kind);
                            let Some(response) = dropped.failed_response() else {
                                continue;
                            };
                            (response.into(), MessageSource::Backend)
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                // Messages from EventChannel
                Some(msg) = event_channel_rx.recv() => (msg, MessageSource::EventChannel),
            };

            tracing::trace!(target: "dap", source = %source, message = ?message);

            if let Some((path, diff)) =
                pending_replies.route(&message, &debug_session_tracker, source)
            {
                // A subsequent adapter event may already remove one of these breakpoints.
                for mut event in diff.events(&path) {
                    event.seq = Seq(event_seq_counter);
                    event_seq_counter += 1;
                    main_client.send(event.into()).await?;
                }
                continue;
            }

            // Assign sequence numbers for main client display
            let next_seq = Seq(event_seq_counter);
            event_seq_counter += 1;
            match &mut message {
                Message::Event(event) => {
                    event.seq = next_seq;
                }
                Message::Response(response) => {
                    response.seq = next_seq;
                }
                _ => {}
            }

            // After routing the replies above, so secondary clients keep
            // observing what the adapter actually sent and only the main
            // client sees the id.
            session_stamp::stamp(&mut message, session_stamp.as_ref());

            // Remap sequence numbers and send to main client.
            // Responses are only sent if they match a request from the main client.
            // Track before sending to avoid cloning (send consumes the message).
            match &mut message {
                Message::Response(resp) => {
                    let backend_seq = BackendSeq(resp.request_seq);
                    if let Some(client_seq) = remapper.unmap(backend_seq) {
                        resp.request_seq = client_seq.0;
                        debug_session_tracker.track_message_metadata_to_client(&message);
                        main_client.send(message).await?;
                    }
                }
                _ => {
                    if source == MessageSource::Backend {
                        debug_session_tracker.track_message_metadata_to_client(&message);
                    }
                    main_client.send(message).await?;
                }
            }
        }

        Ok(())
    }

    /// Reads messages from the main VS Code client and writes them directly
    /// to the backend debug adapter. Unlike secondary clients, it needs no
    /// [`PendingReply`]: its responses are routed back through the seq
    /// remapper.
    async fn main_client_to_backend(
        mut main_client: ReadChannel,
        kind: MainClient,
        backend_write: SharedBackendWriter,
        remapper: MessageRemapper,
        debug_session_tracker: DebugSessionTracker,
        backend_seq: Arc<AtomicI64>,
        session_stamp: Option<SessionId>,
    ) -> anyhow::Result<()> {
        while let Some(message) = main_client.recv().await? {
            let client_seq = ClientSeq(message.seq());

            match message {
                Message::Request(mut request) => {
                    let mut writer = backend_write.lock().await;
                    // A control-plane disconnect may have won the writer since
                    // the initializer checked. It already waits for that reply.
                    if kind == MainClient::Headless
                        && debug_session_tracker.is_redundant_disconnect(&request)
                    {
                        continue;
                    }
                    let seq = Seq(backend_seq.fetch_add(1, SeqCst));
                    request.seq = seq;

                    // Translate before mapping this request: a malformed cancel
                    // naming its own seq would otherwise find its own mapping.
                    translate_cancel(&mut request, &remapper);

                    // Map after translation so the response reader can find
                    // the mapping when the backend's response arrives.
                    remapper.map(client_seq, BackendSeq(seq));
                    debug_session_tracker.track_execution_request_to_backend(&request);
                    let mut msg: Message = request.into();
                    debug_session_tracker.track_message_from_client(&msg, ClientType::Main);
                    session_stamp::stamp(&mut msg, session_stamp.as_ref());
                    tracing::trace!(target: "dap", source = %MessageSource::MainClient, message = ?msg);
                    writer.send(msg).await?;
                }
                Message::Response(response) => {
                    let msg: Message = response.into();
                    tracing::trace!(target: "dap", source = %MessageSource::MainClient, message = ?msg);
                    let mut writer = backend_write.lock().await;
                    writer.send(msg).await?;
                }
                other => {
                    tracing::warn!(
                        message_type = ?other.message_type(),
                        "Unexpected message type from main client, ignoring"
                    );
                }
            }
        }

        Ok(())
    }

    /// Logs task completion and propagates errors and panics while treating
    /// graceful closes and shutdown cancellations as `Ok(())`.
    fn handle_task_completion(
        task_name: &str,
        result: Result<anyhow::Result<()>, tokio::task::JoinError>,
    ) -> anyhow::Result<()> {
        match result {
            Ok(Ok(())) => {
                tracing::info!("{} task completed (connection closed)", task_name);
                Ok(())
            }
            Ok(Err(e)) => {
                tracing::error!("{} task failed with error: {:#}", task_name, e);
                Err(e.context(format!("{task_name} task failed")))
            }
            Err(e) if e.is_cancelled() => {
                tracing::debug!("{} task was cancelled", task_name);
                Ok(())
            }
            Err(e) if e.is_panic() => {
                tracing::error!("{} task panicked: {:#}", task_name, e);
                Err(anyhow::anyhow!("{task_name} task panicked: {e:#}"))
            }
            Err(e) => {
                tracing::error!("{} task error: {:#}", task_name, e);
                Err(anyhow::anyhow!("{task_name} task error: {e:#}"))
            }
        }
    }
}

async fn recv_owned(
    mut read: ReadChannel,
) -> (ReadChannel, Result<Option<Message>, ProtocolError>) {
    let result = read.recv().await;
    (read, result)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Once;
    use std::task::Context;
    use std::task::Waker;
    use std::time::Duration;

    use dapper_dap_protocol::capabilities::Capabilities;
    use dapper_dap_protocol::data_types::Breakpoint;
    use dapper_dap_protocol::data_types::BreakpointId;
    use dapper_dap_protocol::data_types::ExceptionBreakpointsFilter;
    use dapper_dap_protocol::data_types::Source;
    use dapper_dap_protocol::data_types::SourceBreakpoint;
    use dapper_dap_protocol::data_types::Thread;
    use dapper_dap_protocol::data_types::ThreadId;
    use dapper_dap_protocol::enums::BreakpointEventReason;
    use dapper_dap_protocol::enums::StoppedReason;
    use dapper_dap_protocol::events::BreakpointEventBody;
    use dapper_dap_protocol::events::EventKind;
    use dapper_dap_protocol::events::OutputEventBody;
    use dapper_dap_protocol::events::StoppedEventBody;
    use dapper_dap_protocol::protocol::Event;
    use dapper_dap_protocol::protocol::MAX_DAP_MESSAGE_SIZE;
    use dapper_dap_protocol::protocol::Request;
    use dapper_dap_protocol::protocol::Response;
    use dapper_dap_protocol::requests::ContinueArguments;
    use dapper_dap_protocol::requests::DisconnectArguments;
    use dapper_dap_protocol::requests::EvaluateArguments;
    use dapper_dap_protocol::requests::InitializeRequestArguments;
    use dapper_dap_protocol::requests::LaunchRequestArguments;
    use dapper_dap_protocol::requests::RequestCommand;
    use dapper_dap_protocol::requests::ReverseContinueArguments;
    use dapper_dap_protocol::responses::ContinueResponseBody;
    use dapper_dap_protocol::responses::EvaluateResponseBody;
    use dapper_dap_protocol::responses::ResponseBody;
    use dapper_dap_protocol::responses::SetBreakpointsResponseBody;
    use dapper_dap_protocol::responses::ThreadsResponseBody;
    use dapper_session::NavigateResult;
    use dapper_session::NavigationType;
    use dapper_session::Port;
    use dapper_session::WaitedEvent;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::backend::Backend;
    use crate::client::ClientId;
    use crate::dapper_event::ControlPlaneStatus;
    use crate::dapper_event::DapperEvent;
    use crate::debug_session_tracker::BreakpointInfo;
    use crate::transport::DuplexChannel;

    /// A helper that creates a ProxyServer wired to in-memory channels,
    /// spawns the proxy, and returns the client-side and backend-side
    /// endpoints for driving messages in tests.
    struct TestProxy {
        /// The "VS Code" side — send requests here, read responses from here
        main_client: DuplexChannel,
        /// The "debug adapter" side — read forwarded requests here, send responses here
        mock_backend: DuplexChannel,
        /// A secondary client (control plane) connected to the proxy
        proxy_client: ProxyClient,
        /// Handle to the spawned proxy task
        handle: tokio::task::JoinHandle<anyhow::Result<()>>,
    }

    impl TestProxy {
        fn new() -> Self {
            let (backend_server_side, mock_backend) = DuplexChannel::in_memory(4096);
            let (main_client, proxy_client, handle) = spawn_proxy(backend_server_side);

            Self {
                main_client,
                mock_backend,
                proxy_client,
                handle,
            }
        }

        async fn expect_backend_request(&mut self) -> Request {
            match self.mock_backend.recv().await.unwrap().unwrap() {
                Message::Request(request) => request,
                other => panic!("expected Request, got {:?}", other.message_type()),
            }
        }
    }

    fn spawn_proxy(
        backend: DuplexChannel,
    ) -> (
        DuplexChannel,
        ProxyClient,
        tokio::task::JoinHandle<anyhow::Result<()>>,
    ) {
        let (main_client_server_side, main_client) = DuplexChannel::in_memory(4096);

        let backend = Backend {
            duplex: backend,
            handle: None,
            process_id: None,
            exit_status: None,
            adapter: None,
        };
        let config = DapperConfig::default();
        let sessions = dapper_session::SessionStore::at(
            dapper_session::get_user_temp_dir().join("proxy_test_sessions"),
        );
        let proxy_server = ProxyServer::new(
            backend,
            config,
            Some(sessions),
            SessionId::from("test-session"),
            None,
        );

        let proxy_client = proxy_server.create_client(ClientId::new("test-control"));

        let handle = tokio::spawn(proxy_server.run(main_client_server_side));

        (main_client, proxy_client, handle)
    }

    fn make_threads_request(seq: i64) -> Message {
        let mut req = Request::new(RequestCommand::Threads);
        req.seq = Seq(seq);
        req.into()
    }

    fn ok_response(request_seq: Seq, body: ResponseBody) -> Message {
        Response {
            seq: Seq(0), // Overwritten by the proxy; value here is arbitrary
            request_seq,
            success: true,
            message: None,
            body,
        }
        .into()
    }

    fn make_threads_response(request_seq: Seq) -> Message {
        ok_response(
            request_seq,
            ResponseBody::Threads(ThreadsResponseBody {
                threads: vec![Thread {
                    id: ThreadId(1),
                    name: "main".to_string(),
                }],
                ..Default::default()
            }),
        )
    }

    fn make_stopped_event() -> Message {
        Event::new(EventKind::Stopped(StoppedEventBody {
            reason: StoppedReason::Breakpoint,
            thread_id: Some(ThreadId(1)),
            all_threads_stopped: Some(true),
            ..Default::default()
        }))
        .into()
    }

    /// A dapper `controlPlaneStatus` event as an inner dapper proxy would emit
    /// once its control plane binds.
    fn make_control_plane_status_event(success: bool) -> Message {
        let status = if success {
            ControlPlaneStatus::success(
                SessionId::from("inner-session"),
                Port::try_new(5005).expect("valid port"),
            )
        } else {
            ControlPlaneStatus::failure(SessionId::from("inner-session"), "bind failed".to_string())
        };
        let kind: EventKind = DapperEvent::ControlPlaneStatus(status)
            .try_into()
            .expect("DapperEvent converts to an event kind");
        Event::new(kind).into()
    }

    #[tokio::test]
    async fn concurrent_calls_keep_their_origins_after_cancellation() {
        use dapper_access::Policy;
        use dapper_session::observation::CallId;
        use dapper_session::observation::CallKind;
        use dapper_session::observation::CallOutcome;
        use dapper_session::observation::Labels;

        use crate::observation::Evidence;
        use crate::observation::Observation;

        let (duplex, mut adapter) = DuplexChannel::in_memory(4096);
        let (server, mut main) = DuplexChannel::in_memory(4096);
        let backend = Backend {
            duplex,
            handle: None,
            process_id: None,
            exit_status: None,
            adapter: None,
        };
        let proxy = ProxyServer::new(
            backend,
            DapperConfig::default(),
            None,
            SessionId::generate(),
            None,
        )
        .with_observation(Policy::UNRESTRICTED)
        .unwrap();
        let root = proxy.create_client(ClientId::new("test"));
        let reader = root.debug_session_tracker().observation_reader().unwrap();
        let before = reader.latest().await;
        let task = tokio::spawn(proxy.run_headless(server));
        adapter.send(make_stopped_event()).await.unwrap();
        assert!(matches!(
            main.recv().await.unwrap(),
            Some(Message::Event(_))
        ));
        let labels = Labels::Visible {
            caller: Some("agent".into()),
            reason: Some("inspect threads".into()),
        };
        let (a, abandoned) = root
            .observe_call(CallKind::Threads, labels.clone(), false)
            .unwrap();
        let (b, returned) = root
            .observe_call(CallKind::Threads, labels.clone(), true)
            .unwrap();
        let mut send = async |client: &ProxyClient| {
            let pending = client
                .send_message(Request::new(RequestCommand::Threads))
                .await
                .unwrap();
            let Some(Message::Request(request)) = adapter.recv().await.unwrap() else {
                panic!("missing request")
            };
            assert_eq!(request.seq, pending.seq);
            pending
        };
        let first = send(&a).await;
        let overridden = send(&b).await;
        let wait_for_active = async |count| {
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut live = reader.latest().await;
                while live.current.active.len() != count {
                    assert!(!live.closed);
                    live = reader.changed(&live).await;
                }
                assert!(!live.closed);
            })
            .await
            .expect("active calls must update before proxy shutdown");
        };
        wait_for_active(2).await;
        let live = reader.latest().await;
        let active_labels: Vec<_> = live
            .current
            .active
            .iter()
            .filter_map(|entry| match &entry.observation {
                Observation::Started { labels, .. } => Some(labels),
                _ => None,
            })
            .collect();
        assert_eq!(active_labels, [&labels, &Labels::Withheld]);
        drop(abandoned);
        let last = send(&a.clone()).await;
        let (_, unpolled) = root
            .observe_call(CallKind::Status, Labels::Withheld, false)
            .unwrap();
        drop(async move { unpolled.finish(CallOutcome::Returned) });
        let late_seq = first.seq;
        drop(first);
        adapter
            .send(make_threads_response(overridden.seq))
            .await
            .unwrap();
        overridden.response.await.unwrap();
        returned.finish(CallOutcome::Returned);
        wait_for_active(0).await;
        let page = reader.after(&before.position, 100, 65536).await.unwrap();
        let outcomes: Vec<_> = page
            .iter()
            .filter_map(|entry| match &entry.observation {
                Observation::Finished { id, outcome } => Some((*id, *outcome)),
                _ => None,
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                (CallId(1), CallOutcome::Abandoned),
                (CallId(3), CallOutcome::Abandoned),
                (CallId(2), CallOutcome::Returned)
            ]
        );
        adapter.send(make_threads_response(late_seq)).await.unwrap();
        adapter.send(make_threads_response(last.seq)).await.unwrap();
        last.response.await.unwrap();
        drop((a, b, root, main, adapter));
        task.await.unwrap().unwrap();
        let mut snapshot = before.clone();
        while !snapshot.closed {
            snapshot = reader.changed(&snapshot).await;
        }
        let entries = reader.after(&before.position, 100, 65536).await.unwrap();
        let calls: Vec<_> = entries
            .iter()
            .filter_map(|e| match &e.observation {
                Observation::Dispatch {
                    origin: Origin::Call { id, .. },
                    ..
                } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(calls, [CallId(1), CallId(2), CallId(1)]);
        let replies: Vec<_> = entries
            .iter()
            .filter_map(|e| match &e.observation {
                Observation::Reply { seq, evidence, .. } => {
                    Some((*seq, matches!(evidence, Evidence::Read(_))))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            replies,
            [(overridden.seq, false), (late_seq, true), (last.seq, true)]
        );
        assert!(snapshot.current.active.is_empty());
    }

    #[tokio::test]
    async fn detects_backend_control_plane_status_as_dapper() {
        let mut tp = TestProxy::new();
        assert!(!tp.proxy_client.debug_session_tracker().backend_is_dapper());

        tp.mock_backend
            .send(make_control_plane_status_event(true))
            .await
            .unwrap();

        // The event is still forwarded to the main client; observing it there
        // means the detection path in the loop has run.
        let forwarded = tp.main_client.recv().await.unwrap().unwrap();
        assert!(matches!(forwarded, Message::Event(_)));

        assert!(
            tp.proxy_client.debug_session_tracker().backend_is_dapper(),
            "a successful controlPlaneStatus event from the backend should mark it as a dapper"
        );
    }

    #[tokio::test]
    async fn does_not_mark_dapper_on_failed_control_plane() {
        let mut tp = TestProxy::new();

        tp.mock_backend
            .send(make_control_plane_status_event(false))
            .await
            .unwrap();
        let _ = tp.main_client.recv().await.unwrap().unwrap();

        assert!(
            !tp.proxy_client.debug_session_tracker().backend_is_dapper(),
            "a failed control-plane bind means the backend is not a relay candidate"
        );
    }

    async fn assert_secondary_execution_response_updates_state(
        command: RequestCommand,
        response_body: ResponseBody,
    ) {
        let mut tp = TestProxy::new();

        tp.mock_backend.send(make_stopped_event()).await.unwrap();
        tp.main_client.recv().await.unwrap().unwrap();
        assert!(tp.proxy_client.debug_session_tracker().is_stopped());

        let reply = tp
            .proxy_client
            .send_message(Request::new(command))
            .await
            .unwrap();
        let forwarded_seq = tp.expect_backend_request().await.seq;

        tp.mock_backend
            .send(ok_response(forwarded_seq, response_body))
            .await
            .unwrap();
        reply.response.await.unwrap();

        let execution_state = tp
            .proxy_client
            .debug_session_tracker()
            .get_execution_state();
        assert!(execution_state.is_all_running());
        assert!(execution_state.pending_execution_requests.is_empty());
    }

    #[tokio::test]
    async fn secondary_continue_response_updates_execution_state() {
        assert_secondary_execution_response_updates_state(
            RequestCommand::Continue(ContinueArguments {
                thread_id: ThreadId(1),
                ..Default::default()
            }),
            ResponseBody::Continue(ContinueResponseBody {
                all_threads_continued: Some(true),
                ..Default::default()
            }),
        )
        .await;
    }

    #[tokio::test]
    async fn secondary_reverse_continue_response_updates_execution_state() {
        assert_secondary_execution_response_updates_state(
            RequestCommand::ReverseContinue(ReverseContinueArguments {
                thread_id: ThreadId(1),
                single_thread: None,
                ..Default::default()
            }),
            ResponseBody::ReverseContinue,
        )
        .await;
    }

    #[tokio::test]
    async fn raw_continue_request_updates_execution_state() {
        let mut tp = TestProxy::new();
        tp.mock_backend.send(make_stopped_event()).await.unwrap();
        tp.main_client.recv().await.unwrap().unwrap();

        let proxy_client = tp.proxy_client.clone();
        let raw = tokio::spawn(async move {
            proxy_client
                .send_raw_dap_request(
                    RequestCommand::from_raw("continue", Some(serde_json::json!({"threadId": 1}))),
                    false,
                    0,
                )
                .await
        });
        let request_seq = tp.expect_backend_request().await.seq;
        tp.mock_backend
            .send(ok_response(
                request_seq,
                ResponseBody::Continue(ContinueResponseBody {
                    all_threads_continued: Some(true),
                    ..Default::default()
                }),
            ))
            .await
            .unwrap();
        raw.await.unwrap().expect("the raw continue should succeed");

        assert!(
            tp.proxy_client
                .debug_session_tracker()
                .get_execution_state()
                .is_all_running()
        );
    }

    #[tokio::test]
    async fn launch_is_stamped_with_the_session_id_in_both_directions() {
        let mut tp = TestProxy::new();

        let launch = Request::new(RequestCommand::Launch(LaunchRequestArguments::default()));
        tp.main_client.send(launch.into()).await.unwrap();

        let request = tp.expect_backend_request().await;
        let RequestCommand::Launch(args) = &request.command else {
            panic!("expected a launch request, got {:?}", request.command);
        };
        assert_eq!(
            args.extra.get(session_stamp::SESSION_ID_FIELD),
            Some(&serde_json::json!("test-session")),
            "the adapter should see the session the request came from"
        );

        tp.mock_backend
            .send(ok_response(request.seq, ResponseBody::Launch))
            .await
            .unwrap();

        match tp.main_client.recv().await.unwrap().unwrap() {
            Message::Response(response) => {
                let ResponseBody::Unknown(body) = &response.body else {
                    panic!("expected a stamped body, got {:?}", response.body);
                };
                assert_eq!(
                    body.body
                        .as_ref()
                        .and_then(|body| body.get(session_stamp::SESSION_ID_FIELD)),
                    Some(&serde_json::json!("test-session")),
                    "the client should see the session that answered it"
                );
            }
            other => panic!("expected Response, got {:?}", other.message_type()),
        }
    }

    #[tokio::test]
    async fn main_and_secondary_execution_sequences_do_not_collide() {
        let mut tp = TestProxy::new();
        tp.mock_backend.send(make_stopped_event()).await.unwrap();
        tp.main_client.recv().await.unwrap().unwrap();

        let secondary_request = Request::new(RequestCommand::Continue(ContinueArguments {
            thread_id: ThreadId(1),
            ..Default::default()
        }));
        let secondary_reply = tp
            .proxy_client
            .send_message(secondary_request)
            .await
            .unwrap();
        let secondary_seq = tp.expect_backend_request().await.seq;

        let mut main_request = Request::new(RequestCommand::Continue(ContinueArguments {
            thread_id: ThreadId(2),
            ..Default::default()
        }));
        main_request.seq = secondary_seq;
        tp.main_client.send(main_request.into()).await.unwrap();
        let main_backend_seq = tp.expect_backend_request().await.seq;

        tp.mock_backend
            .send(
                Response {
                    seq: Seq(0),
                    request_seq: main_backend_seq,
                    success: false,
                    message: Some("rejected".to_string()),
                    body: ResponseBody::Continue(ContinueResponseBody::default()),
                }
                .into(),
            )
            .await
            .unwrap();
        tp.main_client.recv().await.unwrap().unwrap();

        tp.mock_backend
            .send(ok_response(
                secondary_seq,
                ResponseBody::Continue(ContinueResponseBody {
                    all_threads_continued: Some(true),
                    ..Default::default()
                }),
            ))
            .await
            .unwrap();
        secondary_reply.response.await.unwrap();

        let state = tp
            .proxy_client
            .debug_session_tracker()
            .get_execution_state();
        assert!(state.is_all_running());
        assert!(state.pending_execution_requests.is_empty());
    }

    fn make_cancel_request(seq: i64, request_id: Option<i64>) -> Request {
        let mut req = Request::new(RequestCommand::Cancel(Some(
            dapper_dap_protocol::requests::CancelArguments {
                request_id,
                ..Default::default()
            },
        )));
        req.seq = Seq(seq);
        req
    }

    #[tokio::test]
    async fn test_main_client_request_response_roundtrip() {
        let mut tp = TestProxy::new();

        // Main client sends a Threads request with seq=10
        tp.main_client.send(make_threads_request(10)).await.unwrap();

        // Mock backend receives the forwarded request (seq is remapped)
        let forwarded_req = tp.expect_backend_request().await;
        // The backend sees a remapped seq (starting from 1)
        assert_ne!(forwarded_req.seq, Seq(10), "seq should be remapped");

        // Mock backend sends a response matching the forwarded request's seq
        tp.mock_backend
            .send(make_threads_response(forwarded_req.seq))
            .await
            .unwrap();

        // Main client receives the response with request_seq remapped back to 10
        let response = tp.main_client.recv().await.unwrap().unwrap();
        let resp = match response {
            Message::Response(r) => r,
            other => panic!("Expected Response, got {:?}", other.message_type()),
        };
        assert_eq!(
            resp.request_seq,
            Seq(10),
            "request_seq should be remapped back to client's original seq"
        );
        assert!(resp.success);
    }

    /// Regression test: when a real DAP client is attached (non-headless), the
    /// proxy must forward an adapter-originated `startDebugging` reverse request
    /// verbatim to the client and the client's response verbatim back to the
    /// adapter — it must never intercept it. (Headless interception lives in
    /// `SessionInitializer`, not the proxy.)
    #[tokio::test]
    async fn test_reverse_request_forwarded_to_main_client_verbatim() {
        let mut tp = TestProxy::new();

        // The adapter (backend) issues a `startDebugging` reverse request.
        let reverse_request: Message = serde_json::from_value(serde_json::json!({
            "type": "request",
            "seq": 77,
            "command": "startDebugging",
            "arguments": { "request": "launch", "configuration": { "name": "child" } }
        }))
        .unwrap();
        tp.mock_backend.send(reverse_request).await.unwrap();

        // It reaches the client unchanged (same seq, same command) — not intercepted.
        let forwarded = tp.main_client.recv().await.unwrap().unwrap();
        match forwarded {
            Message::Request(r) => {
                assert_eq!(
                    r.seq,
                    Seq(77),
                    "reverse request seq must be forwarded verbatim"
                );
                assert!(
                    matches!(r.command, RequestCommand::StartDebugging(_)),
                    "expected a startDebugging reverse request"
                );
            }
            other => panic!("expected forwarded Request, got {:?}", other.message_type()),
        }

        // The client answers; the response is forwarded verbatim back to the adapter.
        let client_response: Message = serde_json::from_value(serde_json::json!({
            "type": "response",
            "seq": 1,
            "request_seq": 77,
            "success": true,
            "command": "startDebugging"
        }))
        .unwrap();
        tp.main_client.send(client_response).await.unwrap();

        let back = tp.mock_backend.recv().await.unwrap().unwrap();
        match back {
            Message::Response(r) => {
                assert_eq!(
                    r.request_seq,
                    Seq(77),
                    "response request_seq must reach the adapter unchanged"
                );
                assert!(r.success);
                assert!(matches!(r.body, ResponseBody::StartDebugging));
            }
            other => panic!(
                "expected forwarded Response, got {:?}",
                other.message_type()
            ),
        }
    }

    /// End-to-end proof that `cancel.requestId` is translated through the live
    /// `main_client_to_backend` task. The main client sends a normal request
    /// (client seq 5), the mock backend observes the remapped seq, and a
    /// follow-up cancel referencing client seq 5 must arrive at the backend
    /// with `request_id` rewritten to the same backend seq.
    #[tokio::test]
    async fn test_main_client_cancel_request_id_is_remapped() {
        let mut tp = TestProxy::new();

        // 1. Main client sends a Threads request with client seq=5.
        tp.main_client.send(make_threads_request(5)).await.unwrap();

        // 2. Mock backend observes the forwarded request with a remapped seq.
        let forwarded_req = tp.expect_backend_request().await;
        let backend_threads_seq = forwarded_req.seq;
        assert_ne!(
            backend_threads_seq,
            Seq(5),
            "original request seq should be remapped"
        );

        // 3. Main client sends a cancel referencing client seq=5.
        tp.main_client
            .send(make_cancel_request(6, Some(5)).into())
            .await
            .unwrap();

        // 4. Mock backend observes the forwarded cancel. Its outer seq is
        //    remapped (standard request flow) and its inner request_id is
        //    rewritten to the backend seq of the original threads request.
        let forwarded_cancel_req = tp.expect_backend_request().await;
        assert_ne!(
            forwarded_cancel_req.seq,
            Seq(6),
            "cancel's outer seq should be remapped like any other request"
        );
        match &forwarded_cancel_req.command {
            RequestCommand::Cancel(Some(args)) => {
                assert_eq!(
                    args.request_id,
                    Some(i64::from(backend_threads_seq)),
                    "cancel's request_id should be rewritten to the backend seq \
                     of the original request (client seq 5 → backend seq {:?})",
                    backend_threads_seq
                );
            }
            other => panic!("Expected Cancel command, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_main_client_cancel_after_response_drops_request_id() {
        let mut tp = TestProxy::new();

        // 1. Standard request → response round-trip. After this, the (5 → backend_seq)
        //    mapping has been consumed by `unmap` when the response was forwarded.
        tp.main_client.send(make_threads_request(5)).await.unwrap();
        let backend_threads_seq = tp.expect_backend_request().await.seq;
        tp.mock_backend
            .send(make_threads_response(backend_threads_seq))
            .await
            .unwrap();
        // Drain the response on the main-client side so we know the
        // proxy has had a chance to call `unmap`.
        let response = tp.main_client.recv().await.unwrap().unwrap();
        assert!(matches!(response, Message::Response(_)));

        // 2. Now send a cancel referencing the same client seq=5. The mapping
        //    is gone, so the cancel's `request_id` must be dropped.
        tp.main_client
            .send(make_cancel_request(6, Some(5)).into())
            .await
            .unwrap();

        let forwarded_cancel_req = tp.expect_backend_request().await;
        match &forwarded_cancel_req.command {
            RequestCommand::Cancel(Some(args)) => {
                assert_eq!(
                    args.request_id, None,
                    "cancel after response must not forward the client's request_id"
                );
            }
            other => panic!("Expected Cancel command, got {:?}", other),
        }
    }

    /// Pins the translate-before-map order in `main_client_to_backend`: mapping
    /// first would rewrite `request_id` to the cancel's own backend seq.
    #[tokio::test]
    async fn test_main_client_self_referencing_cancel_drops_request_id() {
        let mut tp = TestProxy::new();

        // A cancel whose requestId equals its own client seq.
        let self_referencing_seq = 99;
        tp.main_client
            .send(make_cancel_request(self_referencing_seq, Some(self_referencing_seq)).into())
            .await
            .unwrap();

        let forwarded_req = tp.expect_backend_request().await;
        // The outer seq is remapped (standard request flow).
        assert_ne!(forwarded_req.seq, Seq(self_referencing_seq));
        // No earlier request used that client seq, so the lookup misses.
        match &forwarded_req.command {
            RequestCommand::Cancel(Some(args)) => {
                assert_eq!(
                    args.request_id, None,
                    "self-referencing cancel must not name any request"
                );
            }
            other => panic!("Expected Cancel command, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_secondary_client_request_not_forwarded_to_main() {
        let mut tp = TestProxy::new();

        // Secondary client sends a Threads request through the ProxyClient
        let req = Request::new(RequestCommand::Threads);
        let reply = tp.proxy_client.send_message(req).await.unwrap();

        // Mock backend receives the forwarded request
        let forwarded_seq = tp.expect_backend_request().await.seq;

        // Mock backend sends a response
        tp.mock_backend
            .send(make_threads_response(forwarded_seq))
            .await
            .unwrap();

        // Secondary client receives the response through its pending reply
        let response = reply.response.await.unwrap();
        assert!(response.success);

        // Main client should NOT receive this response (it wasn't from the main client)
        let timeout_result =
            tokio::time::timeout(std::time::Duration::from_millis(50), tp.main_client.recv()).await;
        assert!(
            timeout_result.is_err(),
            "Main client should not receive the secondary client's response"
        );
    }

    fn over_the_message_limit() -> String {
        "x".repeat(usize::try_from(MAX_DAP_MESSAGE_SIZE + 1).unwrap())
    }

    fn make_oversized_evaluate_response(request_seq: Seq) -> Message {
        ok_response(
            request_seq,
            ResponseBody::Evaluate(EvaluateResponseBody {
                result: over_the_message_limit(),
                ..Default::default()
            }),
        )
    }

    fn make_evaluate_request(seq: i64) -> Request {
        let mut request = Request::new(RequestCommand::Evaluate(EvaluateArguments {
            expression: "image dump objfile".to_owned(),
            ..Default::default()
        }));
        request.seq = Seq(seq);
        request
    }

    #[tokio::test]
    async fn an_oversized_response_fails_its_control_plane_request() {
        let mut tp = TestProxy::new();
        let reply = tp
            .proxy_client
            .send_message(make_evaluate_request(0))
            .await
            .unwrap();
        let forwarded_seq = tp.expect_backend_request().await.seq;

        tp.mock_backend
            .send(make_oversized_evaluate_response(forwarded_seq))
            .await
            .unwrap();

        let response = tokio::time::timeout(Duration::from_secs(10), reply.response)
            .await
            .expect("the request should fail at once instead of waiting for the dropped answer")
            .unwrap();
        assert!(!response.success, "got {response:?}");
        assert!(
            response.error_message().contains("so dapper dropped it"),
            "the failure should say why, got: {}",
            response.error_message()
        );
    }

    #[tokio::test]
    async fn an_oversized_response_fails_its_main_client_request_and_the_session_goes_on() {
        let mut tp = TestProxy::new();
        tp.main_client
            .send(make_evaluate_request(10).into())
            .await
            .unwrap();
        let forwarded_seq = tp.expect_backend_request().await.seq;

        tp.mock_backend
            .send(make_oversized_evaluate_response(forwarded_seq))
            .await
            .unwrap();
        tp.mock_backend.send(make_stopped_event()).await.unwrap();

        let Message::Response(failed) = tp.main_client.recv().await.unwrap().unwrap() else {
            panic!("expected the failed evaluate response first");
        };
        assert_eq!(failed.request_seq, Seq(10));
        assert!(!failed.success, "got {failed:?}");
        let Message::Event(next) = tp.main_client.recv().await.unwrap().unwrap() else {
            panic!("expected the adapter's next message");
        };
        assert_eq!(
            next.event_name(),
            "stopped",
            "the proxy should keep forwarding after dropping a message"
        );
    }

    thread_local! {
        static CAPTURED_EVENTS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    struct ThreadCaptureLayer;

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ThreadCaptureLayer {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Visitor<'a>(&'a mut String);
            impl tracing::field::Visit for Visitor<'_> {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    use std::fmt::Write;
                    let _ = write!(self.0, "{}={:?} ", field.name(), value);
                }
            }

            CAPTURED_EVENTS.with_borrow_mut(|captured| {
                if let Some(captured) = captured {
                    let mut rendered = String::new();
                    event.record(&mut Visitor(&mut rendered));
                    captured.push(rendered);
                }
            });
        }
    }

    // A global subscriber, not `set_default`: with a single scoped subscriber,
    // tracing caches a callsite's interest from whichever thread reaches it
    // first, so a parallel test hitting the same `warn!` can silence it here.
    fn start_capturing_events() {
        static GLOBAL_SUBSCRIBER: Once = Once::new();
        GLOBAL_SUBSCRIBER.call_once(|| {
            use tracing_subscriber::layer::SubscriberExt as _;
            tracing::subscriber::set_global_default(
                tracing_subscriber::registry().with(ThreadCaptureLayer),
            )
            .expect("no other test in this crate sets a global subscriber");
            // A callsite another thread registers while the default is being
            // installed caches `never`, which would hide its events from the capture.
            tracing::callsite::rebuild_interest_cache();
        });
        CAPTURED_EVENTS.set(Some(Vec::new()));
    }

    fn captured_events_contain(needles: &[&str]) -> bool {
        CAPTURED_EVENTS.with_borrow(|captured| {
            captured
                .iter()
                .flatten()
                .any(|event| needles.iter().all(|needle| event.contains(needle)))
        })
    }

    // Events are captured per thread, so the proxy's spawned tasks must run on this one.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_message_is_logged_with_its_length_and_kind() {
        start_capturing_events();
        let mut tp = TestProxy::new();
        tp.main_client
            .send(make_evaluate_request(10).into())
            .await
            .unwrap();
        let forwarded_seq = tp.expect_backend_request().await.seq;

        tp.mock_backend
            .send(make_oversized_evaluate_response(forwarded_seq))
            .await
            .unwrap();
        tp.main_client.recv().await.unwrap().unwrap();

        assert!(captured_events_contain(&[
            "dapper_event=dap_message_dropped",
            "kind=`evaluate` response",
            "length=",
        ]));
    }

    #[tokio::test]
    async fn an_oversized_event_is_dropped_and_the_session_goes_on() {
        let mut tp = TestProxy::new();
        let oversized = Event::new(EventKind::Output(OutputEventBody {
            output: over_the_message_limit(),
            ..Default::default()
        }));

        tp.mock_backend.send(oversized.into()).await.unwrap();
        tp.mock_backend.send(make_stopped_event()).await.unwrap();

        let Message::Event(next) = tp.main_client.recv().await.unwrap().unwrap() else {
            panic!("expected the adapter's next event");
        };
        assert_eq!(
            next.event_name(),
            "stopped",
            "the proxy should drop the oversized event and keep forwarding"
        );
    }

    #[tokio::test]
    async fn test_event_forwarded_to_main_client() {
        let mut tp = TestProxy::new();

        // Mock backend sends a Stopped event
        tp.mock_backend.send(make_stopped_event()).await.unwrap();

        // Main client receives the event
        let msg = tp.main_client.recv().await.unwrap().unwrap();
        match msg {
            Message::Event(event) => {
                assert!(
                    matches!(event.event, EventKind::Stopped(_)),
                    "Expected Stopped event"
                );
            }
            other => panic!("Expected Event, got {:?}", other.message_type()),
        }
    }

    fn make_output_event(output: String) -> Message {
        Event::new(EventKind::Output(OutputEventBody {
            output,
            ..Default::default()
        }))
        .into()
    }

    #[tokio::test]
    async fn only_a_stop_event_completes_the_stop_wait() {
        let mut tp = TestProxy::new();
        let reply = tp
            .proxy_client
            .send_message(Request::new(RequestCommand::Threads))
            .await
            .unwrap();
        tp.expect_backend_request().await;

        tp.mock_backend
            .send(make_output_event("not a stop\n".to_owned()))
            .await
            .unwrap();
        tp.mock_backend.send(make_stopped_event()).await.unwrap();

        let stop = tokio::time::timeout(Duration::from_secs(10), reply.stop)
            .await
            .expect("the stop should arrive within 10s")
            .unwrap();
        assert!(
            matches!(stop.event, EventKind::Stopped(_)),
            "the output event before the stop must be skipped, got {stop:?}"
        );
    }

    /// A shared buffer of adapter messages would overflow under this burst
    /// and lose the replies; each reply must still reach its client however
    /// late the client reads it.
    #[tokio::test]
    async fn replies_survive_any_amount_of_adapter_traffic() {
        const BURST: usize = 10_000;
        let mut tp = TestProxy::new();
        let reply = tp
            .proxy_client
            .send_message(Request::new(RequestCommand::Continue(ContinueArguments {
                thread_id: ThreadId(1),
                ..Default::default()
            })))
            .await
            .unwrap();
        let forwarded_seq = tp.expect_backend_request().await.seq;

        let mut main_client = tp.main_client;
        let main_client_reader = tokio::spawn(async move {
            for _ in 0..=BURST {
                main_client.recv().await.unwrap().unwrap();
            }
        });
        tp.mock_backend
            .send(ok_response(
                forwarded_seq,
                ResponseBody::Continue(ContinueResponseBody::default()),
            ))
            .await
            .unwrap();
        for line in 0..BURST {
            tp.mock_backend
                .send(make_output_event(format!("line {line}\n")))
                .await
                .unwrap();
        }
        tp.mock_backend.send(make_stopped_event()).await.unwrap();
        main_client_reader
            .await
            .expect("the main client should get every event");

        let response = reply
            .response
            .await
            .expect("the response should wait for its client");
        assert_eq!(response.request_seq, forwarded_seq);
        let stop = reply
            .stop
            .await
            .expect("the stop should wait for its client");
        assert!(matches!(stop.event, EventKind::Stopped(_)));
    }

    fn enqueue(
        tx: &mpsc::UnboundedSender<ProxyRequest>,
        command: RequestCommand,
    ) -> oneshot::Receiver<PendingReply> {
        let (result, reply) = oneshot::channel();
        tx.send(ProxyRequest {
            origin: Origin::Secondary,
            expected_parent: None,
            client_id: ClientId::new("blocked"),
            request: Request::new(command),
            dispatch: Dispatch::WhileWaiting,
            result,
        })
        .unwrap();
        reply
    }

    #[tokio::test]
    async fn a_cancelled_request_is_not_sent_when_the_writer_becomes_available() {
        let (backend, mut adapter) = DuplexChannel::in_memory(4096);
        let writer = Arc::new(tokio::sync::Mutex::new(backend.into_channels().1));
        let guard = writer.lock().await;
        let tracker =
            DebugSessionTracker::new(SessionId::from("cancel"), DapperConfig::default(), None);
        let (tx, rx) = mpsc::unbounded_channel();
        let cancelled = enqueue(
            &tx,
            RequestCommand::Continue(ContinueArguments {
                thread_id: ThreadId(1),
                ..Default::default()
            }),
        );
        let sentinel = enqueue(&tx, RequestCommand::Threads);
        drop(tx);
        let mut forward = pin!(ProxyServer::handle_client_requests(
            rx,
            writer.clone(),
            PendingReplies::default(),
            Arc::new(AtomicI64::new(1)),
            tracker.clone(),
        ));
        assert!(
            forward
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        drop(cancelled);
        drop(guard);
        forward.await.unwrap();
        assert_eq!(sentinel.await.unwrap().seq, Seq(1));
        assert_eq!(
            adapter.recv().await.unwrap().unwrap(),
            make_threads_request(1)
        );
        assert_eq!(tracker.reply_stamp().resume_generation, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_cleanup_outlives_its_bounded_handoff() {
        let (backend, mut adapter) = DuplexChannel::in_memory(4096);
        let writer = Arc::new(tokio::sync::Mutex::new(backend.into_channels().1));
        let tracker = DebugSessionTracker::new("cleanup".into(), DapperConfig::default(), None);
        tracker.track_message_to_client(&ok_response(
            Seq(0),
            ResponseBody::Initialize(Some(Capabilities {
                supports_cancel_request: Some(true),
                ..Default::default()
            })),
        ));
        let (tx, rx) = mpsc::unbounded_channel();
        let client = ProxyClient::new(
            ClientId::new("cleanup"),
            tx,
            EventChannel::new_pair().0,
            tracker.clone(),
            DapperConfig::default(),
            Arc::default(),
        );
        let forward = tokio::spawn(ProxyServer::handle_client_requests(
            rx,
            writer.clone(),
            PendingReplies::default(),
            Arc::new(AtomicI64::new(1)),
            tracker,
        ));
        let request = tokio::spawn(async move {
            client
                .send_raw_dap_request(RequestCommand::Threads, false, 1)
                .await
        });
        assert_eq!(
            adapter.recv().await.unwrap().unwrap(),
            make_threads_request(1)
        );
        let guard = writer.lock().await;
        let err = request.await.unwrap().unwrap_err();
        assert!(err.is::<crate::client::RequestTimedOutError>());
        drop(guard);
        forward.await.unwrap().unwrap();
        drop(writer);
        assert_eq!(
            adapter.recv().await.unwrap(),
            Some(make_cancel_request(2, Some(1)).into())
        );
    }

    #[tokio::test]
    async fn headless_disconnect_rechecks_ownership_after_waiting_for_the_writer() {
        let (backend, mut adapter) = DuplexChannel::in_memory(4096);
        let writer = Arc::new(tokio::sync::Mutex::new(backend.into_channels().1));
        let guard = writer.lock().await;
        let tracker =
            DebugSessionTracker::new(SessionId::from("disconnect"), DapperConfig::default(), None);
        let seq = Arc::new(AtomicI64::new(1));
        let (tx, rx) = mpsc::unbounded_channel();
        let reply = enqueue(&tx, RequestCommand::Disconnect(None));
        drop(tx);
        let mut secondary = pin!(ProxyServer::handle_client_requests(
            rx,
            writer.clone(),
            PendingReplies::default(),
            seq.clone(),
            tracker.clone(),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(secondary.as_mut().poll(&mut cx).is_pending());
        let (main, mut initializer) = DuplexChannel::in_memory(4096);
        let fallback = Request::new(RequestCommand::Disconnect(Some(
            DisconnectArguments::default(),
        )));
        initializer.send(fallback.into()).await.unwrap();
        drop(initializer);
        let mut primary = pin!(ProxyServer::main_client_to_backend(
            main.into_channels().0,
            MainClient::Headless,
            writer.clone(),
            MessageRemapper::new(),
            tracker,
            seq,
            None,
        ));
        assert!(primary.as_mut().poll(&mut cx).is_pending());
        drop(guard);
        secondary.await.unwrap();
        primary.await.unwrap();
        assert_eq!(
            adapter.recv().await.unwrap().unwrap().seq(),
            reply.await.unwrap().seq
        );
        drop(writer);
        assert!(
            adapter.recv().await.unwrap().is_none(),
            "duplicate disconnect"
        );
    }

    #[tokio::test]
    async fn a_stop_before_dispatch_does_not_complete_navigation() {
        let (backend, _adapter) = DuplexChannel::in_memory(4096);
        let writer = Arc::new(tokio::sync::Mutex::new(backend.into_channels().1));
        let guard = writer.lock().await;
        let tracker =
            DebugSessionTracker::new(SessionId::from("dispatch"), DapperConfig::default(), None);
        let replies = PendingReplies::default();
        let (tx, rx) = mpsc::unbounded_channel();
        let reply = enqueue(
            &tx,
            RequestCommand::Continue(ContinueArguments {
                thread_id: ThreadId(1),
                ..Default::default()
            }),
        );
        drop(tx);
        let mut forward = pin!(ProxyServer::handle_client_requests(
            rx,
            writer.clone(),
            replies.clone(),
            Arc::new(AtomicI64::new(1)),
            tracker.clone(),
        ));
        assert!(
            forward
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        replies.route(&make_stopped_event(), &tracker, MessageSource::Backend);
        assert_eq!(tracker.reply_stamp().resume_generation, 0);
        drop(guard);
        forward.await.unwrap();

        let mut stop = reply.await.unwrap().stop;
        assert_eq!(
            stop.try_recv().unwrap_err(),
            oneshot::error::TryRecvError::Empty
        );
        replies.route(&make_stopped_event(), &tracker, MessageSource::Backend);
        assert!(matches!(
            stop.try_recv().unwrap().event,
            EventKind::Stopped(_)
        ));
    }

    #[tokio::test]
    async fn navigate_delivers_a_stop_event_that_arrives_before_its_response() {
        let mut tp = TestProxy::new();
        let proxy_client = tp.proxy_client.clone();
        let nav = tokio::spawn(async move {
            proxy_client
                .navigate(NavigationType::Continue, ThreadId(1), None)
                .await
        });

        let req = tp.expect_backend_request().await;
        tp.mock_backend.send(make_stopped_event()).await.unwrap();
        tp.mock_backend
            .send(ok_response(
                req.seq,
                ResponseBody::Continue(ContinueResponseBody::default()),
            ))
            .await
            .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(5), nav)
            .await
            .expect("navigate should not time out waiting for a stop already sent")
            .unwrap()
            .expect("navigate should succeed");
        assert!(
            matches!(result.result, NavigateResult::Stopped(_)),
            "expected Stopped when stop arrives before continue response, got {:?}",
            result.result
        );
    }

    #[tokio::test]
    async fn raw_request_delivers_a_stop_event_that_arrives_before_its_response() {
        let mut tp = TestProxy::new();
        let proxy_client = tp.proxy_client.clone();
        let raw = tokio::spawn(async move {
            proxy_client
                .send_raw_dap_request(
                    RequestCommand::from_raw("continue", Some(serde_json::json!({"threadId": 1}))),
                    true,
                    5,
                )
                .await
        });

        let req = tp.expect_backend_request().await;
        tp.mock_backend.send(make_stopped_event()).await.unwrap();
        tp.mock_backend
            .send(ok_response(
                req.seq,
                ResponseBody::Continue(ContinueResponseBody::default()),
            ))
            .await
            .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(5), raw)
            .await
            .expect("raw request should not time out waiting for a stop already sent")
            .unwrap()
            .expect("raw request should succeed");
        assert!(
            matches!(
                result.event,
                Some(WaitedEvent::Received(EventKind::Stopped(_)))
            ),
            "expected Received(Stopped) when stop arrives before response, got {:?}",
            result.event
        );
    }

    #[test]
    fn a_reply_nobody_waits_for_is_dropped_on_the_next_request() {
        let replies = PendingReplies::default();
        let tracker = DebugSessionTracker::new("waiting".into(), DapperConfig::default(), None);
        let mut request = Request::new(RequestCommand::Threads);
        request.seq = Seq(1);
        drop(replies.register(&tracker, &request, Origin::Secondary, None));
        request.seq = Seq(2);
        let _waiting = replies.register(&tracker, &request, Origin::Secondary, None);

        let inner = replies.locked();
        assert_eq!(
            inner.responses.keys().collect::<Vec<_>>(),
            [&BackendSeq(Seq(2))],
            "only the response someone still waits for should be kept"
        );
        assert_eq!(
            inner.stops.len(),
            1,
            "only the stop someone still waits for should be kept"
        );
    }

    #[test]
    fn backend_event_updates_state_before_publish() {
        let tracker = DebugSessionTracker::new(
            SessionId::from("publish-order-test"),
            DapperConfig::default(),
            None,
        );
        let replies = PendingReplies::default();
        let mut request = Request::new(RequestCommand::Continue(ContinueArguments {
            thread_id: ThreadId(1),
            ..Default::default()
        }));
        let (_, mut earlier) = replies.register(&tracker, &request, Origin::Secondary, None);
        let Message::Event(event) = make_stopped_event() else {
            unreachable!()
        };
        let waiters = replies.track_event(&tracker, &event, MessageSource::Backend);
        assert!(tracker.is_stopped());
        request.seq = request.seq.next();
        let (_, mut later) = replies.register(&tracker, &request, Origin::Secondary, None);
        for waiter in waiters {
            waiter.send(event.clone()).unwrap();
        }
        assert_eq!(earlier.try_recv().unwrap(), event);
        assert_eq!(
            later.try_recv().unwrap_err(),
            oneshot::error::TryRecvError::Empty
        );
    }

    #[test]
    fn event_channel_message_is_published_but_not_tracked() {
        let tracker = DebugSessionTracker::new(
            SessionId::from("event-channel-provenance-test"),
            DapperConfig::default(),
            None,
        );
        let replies = PendingReplies::default();
        let (_, mut stop) = replies.register(
            &tracker,
            &Request::new(RequestCommand::Threads),
            Origin::Secondary,
            None,
        );
        let message = make_stopped_event();
        replies.route(&message, &tracker, MessageSource::EventChannel);
        assert_eq!(Message::Event(stop.try_recv().unwrap()), message);
        assert!(
            !tracker.is_stopped(),
            "a proxy-synthesized Stopped event is not evidence the debuggee stopped"
        );
    }

    #[tokio::test]
    async fn test_event_channel_messages_reach_main_client() {
        let mut tp = TestProxy::new();

        // Inject an event through the EventChannel
        let event = EventKind::Stopped(StoppedEventBody {
            reason: StoppedReason::Step,
            thread_id: Some(ThreadId(1)),
            all_threads_stopped: Some(true),
            ..Default::default()
        });
        tp.proxy_client.event_channel().send_event(event).unwrap();

        // Main client receives the injected event
        let msg = tp.main_client.recv().await.unwrap().unwrap();
        match msg {
            Message::Event(event) => {
                assert!(
                    matches!(event.event, EventKind::Stopped(_)),
                    "Expected Stopped event from EventChannel"
                );
            }
            other => panic!("Expected Event, got {:?}", other.message_type()),
        }
    }

    fn spec(line: i64) -> SourceBreakpoint {
        SourceBreakpoint {
            line,
            ..Default::default()
        }
    }

    fn raw_breakpoint(breakpoint: &SourceBreakpoint, reference: i64) -> RequestCommand {
        RequestCommand::from_raw(
            "setBreakpoints",
            Some(serde_json::json!({
                "source": {"path": "/test.rs", "sourceReference": reference},
                "breakpoints": [breakpoint]
            })),
        )
    }

    impl TestProxy {
        async fn accept_breakpoints(&mut self) -> Vec<SourceBreakpoint> {
            let request = self.expect_backend_request().await;
            let RequestCommand::SetBreakpoints(args) = request.command else {
                panic!("expected setBreakpoints");
            };
            let specs = args.breakpoints.unwrap();
            let breakpoints = specs
                .iter()
                .map(|bp| Breakpoint {
                    id: Some(BreakpointId(bp.line)),
                    verified: true,
                    column: Some(4),
                    ..Default::default()
                })
                .collect();
            self.mock_backend
                .send(ok_response(
                    request.seq,
                    ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                        breakpoints,
                        ..Default::default()
                    }),
                ))
                .await
                .unwrap();
            specs
        }

        async fn append(&mut self, line: i64, expected: &[SourceBreakpoint]) {
            let client = self.proxy_client.clone();
            let specs = [spec(line)];
            let (result, sent) = tokio::join!(
                client.set_breakpoints("/test.rs", false, &specs),
                self.accept_breakpoints(),
            );
            assert_eq!(sent, expected);
            let result = result.unwrap();
            assert_eq!(
                (result.new_count, result.existing_count),
                (1, expected.len() - 1)
            );
        }

        async fn breakpoint_events(&mut self) -> Vec<(BreakpointEventReason, Option<i64>)> {
            self.mock_backend.send(make_stopped_event()).await.unwrap();
            let mut events = Vec::new();
            loop {
                let Message::Event(event) = self.main_client.recv().await.unwrap().unwrap() else {
                    panic!("expected an event");
                };
                match event.event {
                    EventKind::Breakpoint(bp) => events.push((bp.reason, bp.breakpoint.line)),
                    EventKind::Stopped(_) => return events,
                    other => panic!("unexpected event: {other:?}"),
                }
            }
        }

        async fn replace_raw(&mut self, replacement: &SourceBreakpoint, reference: i64) {
            let client = self.proxy_client.clone();
            let (result, sent) = tokio::join!(
                client.send_raw_dap_request(raw_breakpoint(replacement, reference), false, 5),
                self.accept_breakpoints(),
            );
            result.unwrap();
            assert_eq!(sent, std::slice::from_ref(replacement));
        }
    }

    #[tokio::test]
    async fn set_breakpoints_preserves_requested_column_after_resolution() {
        for column in [None, Some(3)] {
            let mut tp = TestProxy::new();
            let client = tp.proxy_client.clone();
            let requested = [SourceBreakpoint { column, ..spec(10) }];
            for _ in 0..2 {
                let (result, sent) = tokio::join!(
                    client.set_breakpoints("/test.rs", false, &requested),
                    tp.accept_breakpoints(),
                );
                assert_eq!(sent, requested);
                let result = result.unwrap();
                assert_eq!(result.breakpoints.len(), 1);
                assert_eq!(result.breakpoints[0].column, Some(4));
                assert_eq!(SourceBreakpoint::from(&result.breakpoints[0]), requested[0]);
            }
        }
    }

    #[tokio::test]
    async fn concurrent_set_breakpoints_on_one_file_keep_both_lines() {
        let mut tp = TestProxy::new();
        let client = tp.proxy_client.clone();
        let first = [spec(10)];
        let second = [spec(20)];
        let (a, b, ()) = tokio::join!(
            client.set_breakpoints("/test.rs", false, &first),
            client.set_breakpoints("/test.rs", false, &second),
            async {
                tp.accept_breakpoints().await;
                assert_eq!(tp.accept_breakpoints().await, [spec(10), spec(20)]);
            }
        );
        a.unwrap();
        b.unwrap();
    }

    #[tokio::test]
    async fn raw_breakpoints_replace_the_baseline_for_typed_appends() {
        let mut tp = TestProxy::new();
        tp.append(10, &[spec(10)]).await;
        let replacement = SourceBreakpoint {
            condition: Some("x > 0".into()),
            ..spec(20)
        };
        tp.replace_raw(&replacement, 0).await;
        tp.append(30, &[replacement, spec(30)]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn raw_exception_filters_are_visible_before_the_stop_event() {
        let mut tp = TestProxy::new();
        let client = tp.proxy_client.clone();
        let raw = RequestCommand::from_raw(
            "setExceptionBreakpoints",
            Some(serde_json::json!({
                "filters": ["uncaught", "raised"],
                "filterOptions": [{"filterId": "raised", "condition": "ValueError"}]
            })),
        );
        let adapter = async {
            let req = tp.expect_backend_request().await;
            assert_eq!(req.command, raw);
            tp.mock_backend
                .send(ok_response(
                    req.seq,
                    ResponseBody::SetExceptionBreakpoints(None),
                ))
                .await
                .unwrap();
            let result = client.set_exception_breakpoints(&[], false).await.unwrap();
            let filters: Vec<_> = result
                .installed
                .iter()
                .map(|entry| (entry.filter.as_str(), entry.condition.as_deref()))
                .collect();
            assert_eq!(
                filters,
                [("raised", Some("ValueError")), ("uncaught", None)]
            );
            tp.mock_backend.send(make_stopped_event()).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.send_raw_dap_request(raw.clone(), true, 5), adapter);
        assert!(matches!(
            result.unwrap().event,
            Some(WaitedEvent::Received(EventKind::Stopped(_)))
        ));
    }

    #[tokio::test]
    async fn main_and_typed_exception_replacements_commit_in_reply_order() {
        let mut tp = TestProxy::new();
        let client = tp.proxy_client.clone();
        let tracker = client.debug_session_tracker();
        let caps = Capabilities {
            exception_breakpoint_filters: Some(vec![ExceptionBreakpointsFilter {
                filter: "raised".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        tracker.track_message_to_client(&ok_response(Seq(0), ResponseBody::Initialize(Some(caps))));
        let filters = ["raised".to_owned()];
        let mut typed = pin!(client.set_exception_breakpoints(&filters, true));
        let secondary = tokio::select! {
            result = &mut typed => panic!("unexpected early result: {result:?}"),
            req = tp.expect_backend_request() => req.seq,
        };
        let main = Request {
            seq: secondary,
            command: RequestCommand::from_raw(
                "setExceptionBreakpoints",
                Some(serde_json::json!({"filters": ["uncaught"]})),
            ),
        };
        tp.main_client.send(main.into()).await.unwrap();
        let main_seq = tp.expect_backend_request().await.seq;
        assert_ne!(main_seq, secondary);
        let accepted = |seq| ok_response(seq, ResponseBody::SetExceptionBreakpoints(None));
        tp.mock_backend.send(accepted(secondary)).await.unwrap();
        tp.mock_backend.send(make_stopped_event()).await.unwrap();
        tp.main_client.recv().await.unwrap().unwrap();
        assert_eq!(
            tracker.get_installed_exception_filters()[0].filter,
            "raised"
        );
        tp.mock_backend.send(accepted(main_seq)).await.unwrap();
        let Message::Response(response) = tp.main_client.recv().await.unwrap().unwrap() else {
            panic!("expected main response")
        };
        assert_eq!(response.request_seq, secondary);
        let result = typed.await.unwrap();
        assert_eq!((result.new_count, result.existing_count), (1, 0));
        assert_eq!(result.installed[0].filter, "raised");
        assert_eq!(
            tracker.get_installed_exception_filters()[0].filter,
            "uncaught"
        );
    }

    #[tokio::test]
    async fn breakpoint_removed_after_success_stays_removed() {
        let mut tp = TestProxy::new();
        let client = tp.proxy_client.clone();
        let mut raw = pin!(client.send_raw_dap_request(raw_breakpoint(&spec(22), 0), false, 5));
        tokio::select! {
            result = &mut raw => panic!("unexpected early result: {result:?}"),
            _ = tp.accept_breakpoints() => {}
        }
        tp.mock_backend
            .send(
                Event::new(EventKind::Breakpoint(BreakpointEventBody {
                    reason: BreakpointEventReason::Removed,
                    breakpoint: Breakpoint {
                        id: Some(BreakpointId(22)),
                        ..Default::default()
                    },
                    ..Default::default()
                }))
                .into(),
            )
            .await
            .unwrap();
        let events = tp.breakpoint_events().await;
        raw.await.unwrap();
        tp.append(30, &[spec(30)]).await;
        assert_eq!(
            events,
            [
                (BreakpointEventReason::New, Some(22)),
                (BreakpointEventReason::Removed, None)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn breakpoint_success_outlives_a_pruned_waiter() {
        let mut tp = TestProxy::new();
        tp.append(10, &[spec(10)]).await;
        let err = tp
            .proxy_client
            .send_raw_dap_request(raw_breakpoint(&spec(23), 0), false, 1)
            .await
            .unwrap_err();
        assert!(err.is::<crate::client::RequestTimedOutError>());
        let barrier = tp
            .proxy_client
            .send_message(Request::new(RequestCommand::Threads))
            .await
            .unwrap();
        assert_eq!(tp.accept_breakpoints().await, [spec(23)]);
        let seq = tp.expect_backend_request().await.seq;
        tp.mock_backend
            .send(make_threads_response(seq))
            .await
            .unwrap();
        barrier.response.await.unwrap();
        tp.append(30, &[spec(23), spec(30)]).await;
        assert_eq!(
            tp.breakpoint_events().await,
            [
                (BreakpointEventReason::New, Some(10)),
                (BreakpointEventReason::Removed, Some(10)),
                (BreakpointEventReason::New, Some(23)),
                (BreakpointEventReason::New, Some(30)),
            ]
        );
    }

    #[tokio::test]
    async fn virtual_resolution_reaches_the_ide_but_appends_use_the_disk_request() {
        let mut tp = TestProxy::new();
        let source = Source {
            name: Some("generated.rs".into()),
            source_reference: Some(42),
            ..Default::default()
        };
        let request = Request::new(raw_breakpoint(&spec(10), 0));
        let reply = tp.proxy_client.send_message(request).await.unwrap();
        let sent = tp.expect_backend_request().await;
        let resolved = Breakpoint {
            id: Some(BreakpointId(10)),
            verified: true,
            source: Some(source),
            line: Some(120),
            ..Default::default()
        };
        let body = SetBreakpointsResponseBody {
            breakpoints: vec![resolved.clone()],
            ..Default::default()
        };
        tp.mock_backend
            .send(ok_response(sent.seq, ResponseBody::SetBreakpoints(body)))
            .await
            .unwrap();
        reply.response.await.unwrap();
        tp.append(30, &[spec(10), spec(30)]).await;
        tp.mock_backend.send(make_stopped_event()).await.unwrap();

        for reason in [BreakpointEventReason::New, BreakpointEventReason::Removed] {
            let Message::Event(Event {
                event: EventKind::Breakpoint(event),
                ..
            }) = tp.main_client.recv().await.unwrap().unwrap()
            else {
                panic!("expected a breakpoint notification");
            };
            assert_eq!(event.reason, reason);
            assert_eq!(event.breakpoint, resolved);
        }
    }

    #[tokio::test]
    async fn breakpoint_source_reference_does_not_replace_disk_state() {
        let mut tp = TestProxy::new();
        tp.append(10, &[spec(10)]).await;
        tp.replace_raw(&spec(20), 42).await;
        tp.append(30, &[spec(10), spec(30)]).await;
        assert_eq!(
            tp.breakpoint_events().await,
            [
                (BreakpointEventReason::New, Some(10)),
                (BreakpointEventReason::New, Some(30))
            ]
        );
    }

    #[tokio::test]
    async fn injected_breakpoint_event_does_not_update_the_tracker() {
        let mut tp = TestProxy::new();
        tp.proxy_client
            .debug_session_tracker()
            .track_breakpoints_with_source(
                "/test.rs",
                None,
                vec![BreakpointInfo {
                    line: 10,
                    verified: true,
                    id: Some(BreakpointId(1)),
                    condition: Some("x > 5".to_string()),
                    ..Default::default()
                }],
            );

        tp.proxy_client
            .event_channel()
            .send_event(EventKind::Breakpoint(BreakpointEventBody {
                reason: BreakpointEventReason::Removed,
                breakpoint: Breakpoint {
                    id: Some(BreakpointId(1)),
                    ..Default::default()
                },
                ..Default::default()
            }))
            .unwrap();
        let forwarded = tp.main_client.recv().await.unwrap().unwrap();
        assert!(
            matches!(&forwarded, Message::Event(e) if matches!(e.event, EventKind::Breakpoint(_))),
            "the injected event should still reach the main client, got {forwarded:?}"
        );

        let breakpoints = tp
            .proxy_client
            .debug_session_tracker()
            .get_breakpoints("/test.rs");
        assert_eq!(breakpoints.len(), 1);
        assert_eq!(breakpoints[0].condition.as_deref(), Some("x > 5"));
    }

    #[tokio::test]
    async fn injected_event_does_not_drop_a_partially_read_adapter_message() {
        let first = make_stopped_event().format().unwrap();
        let second = Message::from(Event::new(EventKind::Terminated(None)))
            .format()
            .unwrap();
        let (head, tail) = first.split_at(first.len() - 2);

        // With room for exactly `head`, the second write parks until the proxy
        // has pulled `head` into its in-flight read.
        let (proxy_side, mut adapter) = tokio::io::duplex(head.len());
        let (proxy_read, proxy_write) = tokio::io::split(proxy_side);
        let (mut main_client, proxy_client, _handle) = spawn_proxy(DuplexChannel::from_streams(
            Box::new(proxy_write),
            Box::new(proxy_read),
        ));
        adapter.write_all(head).await.unwrap();
        adapter.write_all(&tail[..1]).await.unwrap();

        proxy_client
            .event_channel()
            .send_event(EventKind::Initialized(None))
            .unwrap();
        let injected = main_client.recv().await.unwrap().unwrap();
        assert!(
            matches!(&injected, Message::Event(e) if matches!(e.event, EventKind::Initialized(_))),
            "the injected event should win the race, got {injected:?}"
        );

        adapter.write_all(&tail[1..]).await.unwrap();
        adapter.write_all(&second).await.unwrap();
        for expected in ["stopped", "terminated"] {
            let message =
                tokio::time::timeout(std::time::Duration::from_secs(5), main_client.recv())
                    .await
                    .expect("the adapter's messages should reach the main client")
                    .unwrap()
                    .expect("the proxy should still be running");
            let Message::Event(event) = message else {
                panic!("expected an event, got {:?}", message.message_type());
            };
            assert_eq!(event.event_name(), expected);
        }
    }

    #[tokio::test]
    async fn test_client_disconnect_shuts_down_proxy() {
        let tp = TestProxy::new();

        // Drop the main client — the proxy should detect the disconnection
        drop(tp.main_client);

        // The proxy task should complete cleanly (no panic, no error)
        let join_result = tokio::time::timeout(std::time::Duration::from_secs(2), tp.handle)
            .await
            .expect("Proxy should shut down after client disconnect");
        join_result
            .expect("Proxy task should not panic")
            .expect("Proxy should shut down cleanly");
    }

    #[tokio::test]
    async fn malformed_backend_message_fails_proxy_server_run() {
        let (proxy_side, mut adapter) = tokio::io::duplex(1024);
        let (proxy_read, proxy_write) = tokio::io::split(proxy_side);
        let (_main_client, _proxy_client, handle) = spawn_proxy(DuplexChannel::from_streams(
            Box::new(proxy_write),
            Box::new(proxy_read),
        ));

        adapter.write_all(b"Not-A-Header\r\n\r\n").await.unwrap();

        let err = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("proxy should exit promptly on a protocol error")
            .expect("proxy task should not panic")
            .expect_err("a backend protocol error must fail ProxyServer::run");
        assert!(
            err.to_string()
                .contains("Backend to main client and listeners task failed"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn handle_task_completion_propagates_errors_and_panics() {
        ProxyServer::handle_task_completion("ok", Ok(Ok(()))).expect("clean completion is Ok");

        let err = ProxyServer::handle_task_completion("failing", Ok(Err(anyhow::anyhow!("boom"))))
            .expect_err("task error must propagate");
        assert!(format!("{err:#}").contains("boom"), "got {err:#}");

        let cancelled = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        cancelled.abort();
        ProxyServer::handle_task_completion("cancelled", cancelled.await)
            .expect("cancellation is Ok");

        let panicked = tokio::spawn(async {
            panic!("pipeline bug");
        })
        .await
        .map(Ok);
        let err = ProxyServer::handle_task_completion("panicked", panicked)
            .expect_err("task panic must propagate");
        assert!(err.to_string().contains("panicked"), "got {err:#}");
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_run_bounds_wait_when_backend_handle_hangs() {
        let (backend_server_side, _mock_backend) = DuplexChannel::in_memory(4096);
        let (main_client_server_side, main_client) = DuplexChannel::in_memory(4096);
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let flag = DropFlag(Arc::clone(&dropped));
        let stubborn = tokio::spawn(async move {
            let _flag = flag;
            std::future::pending::<()>().await;
        });

        let backend = Backend {
            duplex: backend_server_side,
            handle: Some(crate::backend::AdapterHandle::new(stubborn)),
            process_id: None,
            exit_status: None,
            adapter: None,
        };
        let proxy_server = ProxyServer::new(
            backend,
            DapperConfig::default(),
            None,
            SessionId::from("stubborn-adapter-test"),
            None,
        );
        let start = tokio::time::Instant::now();
        let handle = tokio::spawn(proxy_server.run(main_client_server_side));

        drop(main_client);

        handle
            .await
            .expect("proxy task should not panic")
            .expect("proxy should finish cleanly after killing the stubborn adapter");
        assert!(
            start.elapsed() >= ADAPTER_EXIT_TIMEOUT,
            "proxy should wait for the grace period before killing"
        );
        assert!(
            dropped.load(Ordering::Acquire),
            "the stubborn adapter wait task must be aborted on timeout"
        );
    }

    #[tokio::test]
    async fn test_backend_disconnect_shuts_down_proxy() {
        let tp = TestProxy::new();

        // Drop the mock backend — the proxy should detect the disconnection
        drop(tp.mock_backend);

        // The proxy task should complete cleanly (no panic, no error)
        let join_result = tokio::time::timeout(std::time::Duration::from_secs(2), tp.handle)
            .await
            .expect("Proxy should shut down after backend disconnect");
        join_result
            .expect("Proxy task should not panic")
            .expect("Proxy should shut down cleanly");
    }

    #[test]
    fn test_remapper_map_and_unmap() {
        let remapper = MessageRemapper::new();
        let client_seq = ClientSeq(Seq(5));
        let backend_seq = BackendSeq(Seq(100));

        let returned = remapper.map(client_seq, backend_seq);
        assert_eq!(returned, backend_seq);

        let unmapped = remapper.unmap(backend_seq);
        assert_eq!(unmapped, Some(client_seq));
    }

    #[test]
    fn test_remapper_unmap_unknown_seq() {
        let remapper = MessageRemapper::new();
        let unknown_seq = BackendSeq(Seq(999));

        let result = remapper.unmap(unknown_seq);
        assert_eq!(result, None);
    }

    #[test]
    fn test_remapper_multiple_in_flight() {
        let remapper = MessageRemapper::new();

        let client1 = ClientSeq(Seq(1));
        let backend1 = BackendSeq(Seq(100));
        let client2 = ClientSeq(Seq(2));
        let backend2 = BackendSeq(Seq(101));
        let client3 = ClientSeq(Seq(3));
        let backend3 = BackendSeq(Seq(102));

        remapper.map(client1, backend1);
        remapper.map(client2, backend2);
        remapper.map(client3, backend3);

        // Unmap out of order
        assert_eq!(remapper.unmap(backend2), Some(client2));
        assert_eq!(remapper.unmap(backend1), Some(client1));
        assert_eq!(remapper.unmap(backend3), Some(client3));
    }

    #[test]
    fn test_remapper_unmap_removes_mapping() {
        let remapper = MessageRemapper::new();
        let client_seq = ClientSeq(Seq(5));
        let backend_seq = BackendSeq(Seq(100));

        remapper.map(client_seq, backend_seq);

        // First unmap succeeds
        assert_eq!(remapper.unmap(backend_seq), Some(client_seq));

        // Second unmap returns None (already consumed)
        assert_eq!(remapper.unmap(backend_seq), None);
    }

    #[test]
    fn test_remapper_map_overwrites() {
        let remapper = MessageRemapper::new();
        let client_seq = ClientSeq(Seq(5));
        let backend_seq1 = BackendSeq(Seq(100));
        let backend_seq2 = BackendSeq(Seq(200));

        remapper.map(client_seq, backend_seq1);
        remapper.map(client_seq, backend_seq2);

        // The latest mapping wins
        assert_eq!(remapper.unmap(backend_seq2), Some(client_seq));

        // The old backend_seq1 mapping was cleaned up by the overwrite
        assert_eq!(remapper.unmap(backend_seq1), None);
    }

    #[test]
    fn test_remapper_lookup_backend_returns_mapping() {
        let remapper = MessageRemapper::new();
        let client_seq = ClientSeq(Seq(5));
        let backend_seq = BackendSeq(Seq(100));

        remapper.map(client_seq, backend_seq);

        // lookup is read-only — returns the same value across repeated calls.
        assert_eq!(remapper.lookup_backend(client_seq), Some(backend_seq));
        assert_eq!(remapper.lookup_backend(client_seq), Some(backend_seq));

        // The mapping is still consumable by `unmap`.
        assert_eq!(remapper.unmap(backend_seq), Some(client_seq));
    }

    #[test]
    fn test_remapper_lookup_backend_unknown() {
        let remapper = MessageRemapper::new();
        assert_eq!(remapper.lookup_backend(ClientSeq(Seq(5))), None);
    }

    #[test]
    fn test_remapper_survives_poisoned_lock() {
        let remapper = MessageRemapper::new();
        let client_seq = ClientSeq(Seq(5));
        let backend_seq = BackendSeq(Seq(100));
        remapper.map(client_seq, backend_seq);

        // Poison the mutex: panic on another thread while holding the guard.
        let inner = Arc::clone(&remapper.inner);
        std::thread::spawn(move || {
            let _guard = inner.lock().unwrap();
            panic!("poison the remapper lock");
        })
        .join()
        .expect_err("the poisoning thread should panic");

        // Existing state survives and all operations keep working.
        assert_eq!(remapper.lookup_backend(client_seq), Some(backend_seq));
        assert_eq!(remapper.unmap(backend_seq), Some(client_seq));
        remapper.map(client_seq, backend_seq);
        assert_eq!(remapper.unmap(backend_seq), Some(client_seq));
    }

    #[test]
    fn test_remapper_lookup_backend_after_unmap() {
        let remapper = MessageRemapper::new();
        let client_seq = ClientSeq(Seq(5));
        let backend_seq = BackendSeq(Seq(100));

        remapper.map(client_seq, backend_seq);
        assert_eq!(remapper.unmap(backend_seq), Some(client_seq));

        // Once `unmap` consumes the mapping, `lookup_backend` no longer finds it.
        assert_eq!(remapper.lookup_backend(client_seq), None);
    }

    #[test]
    fn test_translate_cancel_known_request_id() {
        let remapper = MessageRemapper::new();
        let client_seq = ClientSeq(Seq(5));
        let backend_seq = BackendSeq(Seq(100));
        remapper.map(client_seq, backend_seq);

        let mut req = make_cancel_request(7, Some(5));
        translate_cancel(&mut req, &remapper);

        match &req.command {
            RequestCommand::Cancel(Some(args)) => {
                assert_eq!(args.request_id, Some(100));
            }
            other => panic!("Expected Cancel command, got {:?}", other),
        }

        // Translation must be read-only: the original mapping is still alive
        // so the in-flight request's response can still be unmapped later.
        assert_eq!(remapper.lookup_backend(client_seq), Some(backend_seq));
    }

    #[test]
    fn test_translate_cancel_unknown_request_id_dropped() {
        let remapper = MessageRemapper::new();

        let mut req = Request::new(RequestCommand::Cancel(Some(
            dapper_dap_protocol::requests::CancelArguments {
                request_id: Some(42),
                progress_id: Some("p1".to_string()),
                ..Default::default()
            },
        )));
        req.seq = Seq(7);
        translate_cancel(&mut req, &remapper);

        match &req.command {
            RequestCommand::Cancel(Some(args)) => {
                assert_eq!(args.request_id, None);
                assert_eq!(
                    args.progress_id.as_deref(),
                    Some("p1"),
                    "the progress half of the cancel still applies"
                );
            }
            other => panic!("Expected Cancel command, got {:?}", other),
        }
    }

    #[test]
    fn test_translate_cancel_progress_id_only() {
        let remapper = MessageRemapper::new();

        let mut req = Request::new(RequestCommand::Cancel(Some(
            dapper_dap_protocol::requests::CancelArguments {
                request_id: None,
                progress_id: Some("p1".to_string()),
                ..Default::default()
            },
        )));
        req.seq = Seq(7);

        translate_cancel(&mut req, &remapper);

        match &req.command {
            RequestCommand::Cancel(Some(args)) => {
                assert_eq!(args.request_id, None);
                assert_eq!(args.progress_id.as_deref(), Some("p1"));
            }
            other => panic!("Expected Cancel command, got {:?}", other),
        }
    }

    #[test]
    fn test_translate_cancel_no_arguments() {
        let remapper = MessageRemapper::new();

        let mut req = Request::new(RequestCommand::Cancel(None));
        req.seq = Seq(7);

        translate_cancel(&mut req, &remapper);

        // No panic, no mutation: still Cancel(None).
        match &req.command {
            RequestCommand::Cancel(None) => {}
            other => panic!("Expected Cancel(None), got {:?}", other),
        }
    }

    #[test]
    fn test_translate_non_cancel_request() {
        let remapper = MessageRemapper::new();
        // Pre-populate so we'd notice if translate_cancel mistakenly mutated
        // a non-cancel request based on `seq`.
        remapper.map(ClientSeq(Seq(7)), BackendSeq(Seq(100)));

        let mut req = Request::new(RequestCommand::Threads);
        req.seq = Seq(7);

        translate_cancel(&mut req, &remapper);

        match &req.command {
            RequestCommand::Threads => {}
            other => panic!("Expected Threads command, got {:?}", other),
        }
        assert_eq!(req.seq, Seq(7));
    }

    // -- Reverse-debugging tests ---------------------------------------------

    fn make_initialize_request(seq: i64) -> Message {
        let mut req = Request::new(RequestCommand::Initialize(
            InitializeRequestArguments::default(),
        ));
        req.seq = Seq(seq);
        req.into()
    }

    /// Drive a complete `initialize` request/response round-trip through the
    /// proxy so its tracker absorbs `caps`. The proxy only stores capabilities
    /// when an `Initialize` response flows backend→main_client through the
    /// usual seq-remap path, so we drive a real `initialize` request from
    /// `main_client`, capture the proxy's mapped seq off `mock_backend`, and
    /// reply with that seq. A response synthesised on `mock_backend` without
    /// the matching forwarded request would carry the wrong `request_seq` and
    /// the tracker would silently drop it.
    async fn drive_initialize_with_caps(tp: &mut TestProxy, caps: Capabilities) {
        tp.main_client
            .send(make_initialize_request(1))
            .await
            .unwrap();
        let mapped_seq = tp.expect_backend_request().await.seq;
        tp.mock_backend
            .send(ok_response(
                mapped_seq,
                ResponseBody::Initialize(Some(caps)),
            ))
            .await
            .unwrap();
        // Drain the response so the channel is empty for the test that follows.
        let _ = tp.main_client.recv().await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn navigate_step_back_success_when_capability_advertised() {
        let mut tp = TestProxy::new();
        drive_initialize_with_caps(
            &mut tp,
            Capabilities {
                supports_step_back: Some(true),
                ..Default::default()
            },
        )
        .await;

        // navigate(...) blocks on the backend response, so spawn it and drive
        // the backend side concurrently from the test task.
        let proxy_client = tp.proxy_client.clone();
        let nav = tokio::spawn(async move {
            proxy_client
                .navigate(NavigationType::StepBack, ThreadId(1), None)
                .await
        });

        let req = tp.expect_backend_request().await;
        match &req.command {
            RequestCommand::StepBack(args) => assert_eq!(args.thread_id, ThreadId(1)),
            other => panic!("expected StepBack command, got {:?}", other),
        }
        tp.mock_backend
            .send(ok_response(req.seq, ResponseBody::StepBack))
            .await
            .unwrap();

        // StepBack does NOT enter the wait-for-stopped branch in
        // ProxyClient::navigate, so the test does not need to send a stopped
        // event and the navigate future completes as soon as the response
        // round-trips.
        let result = nav.await.unwrap().expect("navigate should succeed");
        assert_eq!(result.result, NavigateResult::CommandExecuted);
        assert_eq!(result.navigation_type, NavigationType::StepBack);
    }

    #[tokio::test]
    async fn navigate_step_back_gated_when_capability_missing() {
        let mut tp = TestProxy::new();
        drive_initialize_with_caps(
            &mut tp,
            Capabilities {
                supports_step_back: Some(false),
                ..Default::default()
            },
        )
        .await;

        // The gate returns before sending anything, so `.await`ing directly is
        // safe here — no concurrent backend driving needed.
        let err = tp
            .proxy_client
            .navigate(NavigationType::StepBack, ThreadId(1), None)
            .await
            .expect_err("step_back should be gated");
        let msg = format!("{}", err);
        assert!(
            msg.contains("does not advertise the DAP `supportsStepBack` capability"),
            "unexpected error: {}",
            msg
        );

        // Confirm no request reached the backend.
        let timeout = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            tp.mock_backend.recv(),
        )
        .await;
        assert!(
            timeout.is_err(),
            "backend should not have received a request"
        );
    }

    #[tokio::test]
    async fn navigate_reverse_continue_waits_for_stopped_event() {
        let mut tp = TestProxy::new();
        drive_initialize_with_caps(
            &mut tp,
            Capabilities {
                supports_step_back: Some(true),
                ..Default::default()
            },
        )
        .await;

        let proxy_client = tp.proxy_client.clone();
        let nav = tokio::spawn(async move {
            proxy_client
                .navigate(NavigationType::ReverseContinue, ThreadId(1), None)
                .await
        });

        let req = tp.expect_backend_request().await;
        match &req.command {
            RequestCommand::ReverseContinue(_) => {}
            other => panic!("expected ReverseContinue command, got {:?}", other),
        }
        tp.mock_backend
            .send(ok_response(req.seq, ResponseBody::ReverseContinue))
            .await
            .unwrap();

        // Send the stopped event without an artificial sleep — the proxy's
        // event listener buffers messages, so the navigate future will pick
        // up the event whether it's already parked on the wait branch or
        // arrives there a tick later. The Stopped assertion below is what
        // proves the wait branch fired (StepBack short-circuits before it).
        tp.mock_backend.send(make_stopped_event()).await.unwrap();

        let result = nav.await.unwrap().expect("navigate should succeed");
        match result.result {
            NavigateResult::Stopped(_) => {}
            other => panic!("expected Stopped result, got {:?}", other),
        }
        assert_eq!(result.navigation_type, NavigationType::ReverseContinue);
    }

    #[tokio::test]
    async fn navigate_reverse_continue_gated_when_capabilities_unknown() {
        let tp = TestProxy::new();
        // Skip the initialize round-trip entirely — capabilities should be
        // None and the gate must reject with the "capabilities unknown" path.
        let err = tp
            .proxy_client
            .navigate(NavigationType::ReverseContinue, ThreadId(1), None)
            .await
            .expect_err("reverse_continue should be gated");
        let msg = format!("{}", err);
        assert!(
            msg.contains("capabilities unknown (initialize not yet received)"),
            "unexpected error: {}",
            msg
        );
        // Cross-check that the gate fired on the unknown-capabilities branch
        // rather than the explicit-not-supported branch — a regression that
        // collapses the two messages would otherwise pass the previous assert.
        assert!(
            !msg.contains("does not advertise"),
            "expected unknown-capabilities branch, got explicit-unsupported message: {}",
            msg
        );
    }
}
