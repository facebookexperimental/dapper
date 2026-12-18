// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use clap::Subcommand;
use dapper_access::Grant;
use dapper_access::Operation;
use dapper_access::OverrideToken;
use dapper_access::operation_names;
use dapper_config::DapperConfig;
use dapper_control_api::AccessControl;
use dapper_control_server as control_plane_server;
use dapper_control_server::ControlPlaneParams;
use dapper_dap_protocol::protocol::Request;
use dapper_dap_protocol::requests::DisconnectArguments;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_proxy_server::Backend;
use dapper_proxy_server::ClientId;
use dapper_proxy_server::DuplexChannel;
use dapper_proxy_server::EventWriter;
use dapper_proxy_server::ProxyServer;
use dapper_proxy_server::SessionHungError;
use dapper_proxy_server::SessionInitializer;
use dapper_session::Port;
use dapper_session::ScopeId;
use dapper_session::SessionId;
use dapper_session::SessionStore;
use dapper_session::config::AccessConfig;
use dapper_session::config::DebugSessionConfig;
use dapper_session::config::SpawnConfig;
use dapper_session::config::StdioSpawnConfig;
use dapper_session::config::TcpSpawnConfig;
#[cfg(unix)]
use dapper_session::config::UdsSpawnConfig;
use dapper_tracing::events::SessionFailureKind;
use dapper_tracing::events::TelemetryEvent;
use tokio::task::JoinError;

use crate::invocation::Reentry;

fn parse_socket_addr(addr_str: &str) -> anyhow::Result<SocketAddr> {
    // Fast path: a literal socket address (covers bracketed IPv6 like `[::1]:8080`).
    if let Ok(addr) = addr_str.parse::<SocketAddr>() {
        return Ok(addr);
    }
    // Otherwise split `<host>:<port>` and resolve via the shared helper, which
    // runs ToSocketAddrs on the (host, port) tuple — no manual host:port string
    // formatting (which would mishandle IPv6 literals).
    let (host, port_str) = addr_str.rsplit_once(':').ok_or_else(|| {
        anyhow::anyhow!(
            "Failed to parse address `{}`. Expected: <host>:<port>.",
            addr_str
        )
    })?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid port in address `{}`", addr_str))?;
    // Strip brackets from a bracketed IPv6 literal. An unbracketed host still
    // containing `:` is an ambiguous bare IPv6 literal (`rsplit_once` mis-splits
    // it), so reject it — IPv6 must be bracketed.
    let host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(stripped) => stripped,
        None if host.contains(':') => {
            anyhow::bail!(
                "Failed to parse address `{}`. Bracket IPv6 literals, e.g. `[::1]:8080`.",
                addr_str
            );
        }
        None => host,
    };
    dapper_session::resolve_socket_addr(host, port)
}

#[derive(Subcommand, Debug)]
enum BackendMode {
    /// Start a debug adapter process and communicate via stdio
    Process {
        /// Command and arguments to start the debug adapter
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Connect to a debug adapter server over TCP
    Tcp {
        /// Socket address to connect to
        #[arg(value_parser = parse_socket_addr)]
        addr: SocketAddr,
    },
    /// Connect to a debug adapter server over Unix Domain Socket
    #[cfg(unix)]
    Uds {
        /// Path to the Unix Domain Socket
        path: PathBuf,
    },
    /// Read configuration from a file and start the appropriate backend
    FromConfig {
        /// Path to the configuration file (JSON)
        config_file: PathBuf,
        /// File descriptor to write progress events to as JSON lines.
        /// When set, events are written to this fd instead of stdout.
        #[cfg(unix)]
        #[arg(long)]
        events_fd: Option<i32>,
    },
}

impl BackendMode {
    #[cfg(unix)]
    fn events_fd(&self) -> Option<i32> {
        match self {
            BackendMode::FromConfig { events_fd, .. } => *events_fd,
            _ => None,
        }
    }

    /// Convert this BackendMode into a DebugSessionConfig.
    fn into_session_config(self) -> anyhow::Result<DebugSessionConfig> {
        match self {
            BackendMode::Process { cmd } => {
                let (first, rest) = cmd
                    .split_first()
                    .ok_or_else(|| anyhow::anyhow!("Process command cannot be empty"))?;
                Ok(DebugSessionConfig::builder()
                    .spawn_config(SpawnConfig::Stdio(StdioSpawnConfig {
                        cmd: first.clone(),
                        args: rest.to_vec(),
                        new_session: false,
                    }))
                    .build())
            }
            BackendMode::Tcp { addr } => Ok(DebugSessionConfig::builder()
                .spawn_config(SpawnConfig::Tcp(TcpSpawnConfig { addr }))
                .build()),
            #[cfg(unix)]
            BackendMode::Uds { path } => Ok(DebugSessionConfig::builder()
                .spawn_config(SpawnConfig::Uds(UdsSpawnConfig { path }))
                .build()),
            BackendMode::FromConfig { config_file, .. } => {
                DebugSessionConfig::from_file(&config_file)
            }
        }
    }
}

/// Start the proxy for the specified backend DAP server
#[derive(Parser, Debug)]
pub struct Proxy {
    /// Port to start the control plane on
    #[arg(long, default_value_t = crate::DAPPER_CONTROL_PLANE_PORT)]
    control_port: u16,
    /// Port for the DAP client, such as IDE, to connect to via TCP (if not specified, uses stdio)
    #[arg(long)]
    client_port: Option<u16>,
    /// Scope identifier for this proxy session. May also be set via DAPPER_SCOPE_ID.
    #[arg(long, env = "DAPPER_SCOPE_ID")]
    scope_id: Option<ScopeId>,
    /// The parent proxy's session id, set when this proxy is spawned as a child
    /// of another (headless `startDebugging`) session. Recorded in this
    /// session's `SessionInfo` so the parent/child relationship is discoverable.
    #[arg(long)]
    parent_session_id: Option<SessionId>,
    /// Let callers of this session's control plane do only what these presets
    /// (structure, minimal, standard, full) and operations (inspect,
    /// read_values, navigate, breakpoints, evaluate, set_variable,
    /// read_memory, write_memory, stop, unclassified) allow, comma-separated
    /// or repeated. A session config's `access` sets the same, so use one or
    /// the other. Without either, callers may do anything.
    #[arg(long, value_delimiter = ',')]
    allow: Option<Vec<Grant>>,
    /// Backend configuration
    #[command(subcommand)]
    backend: BackendMode,
}

/// `config` with the allow list `--allow` gave, refused when the config has
/// its own: one policy must not silently replace the other.
fn with_allow_list(
    mut config: DebugSessionConfig,
    allow: Option<Vec<Grant>>,
) -> anyhow::Result<DebugSessionConfig> {
    let Some(allow) = allow else {
        return Ok(config);
    };
    anyhow::ensure!(
        config.access.is_none(),
        "--allow and the session config's `access` both set an access policy; set it in one place"
    );
    config.access = Some(AccessConfig { allow });
    Ok(config)
}

fn configure_observation(
    proxy: ProxyServer,
    session: &DebugSessionConfig,
) -> anyhow::Result<ProxyServer> {
    if session.watch {
        proxy.with_observation(session.policy())
    } else {
        Ok(proxy)
    }
}

async fn create_backend(spawn_config: &SpawnConfig) -> anyhow::Result<Backend> {
    match spawn_config {
        SpawnConfig::Stdio(cfg) => {
            tracing::info!("Starting debug adapter process: {} {:?}", cfg.cmd, cfg.args);
            Backend::from_process(&cfg.cmd, &cfg.args, cfg.new_session).await
        }
        SpawnConfig::Tcp(cfg) => {
            tracing::info!("Connecting to debug adapter at {}", cfg.addr);
            Backend::from_tcp(&cfg.addr.ip().to_string(), cfg.addr.port()).await
        }
        #[cfg(unix)]
        SpawnConfig::Uds(cfg) => {
            tracing::info!("Connecting to debug adapter at Unix socket: {:?}", cfg.path);
            Backend::from_uds(&cfg.path).await
        }
    }
}

impl Proxy {
    pub async fn run(
        self,
        session_id: &SessionId,
        config: DapperConfig,
        reentry: Reentry,
    ) -> anyhow::Result<i32> {
        let control_port = Port::try_new(self.control_port);
        tracing::info!(self.control_port, "Starting dapper proxy");
        let sessions = match SessionStore::default_location() {
            Ok(store) => Some(store),
            Err(e) => {
                tracing::warn!(
                    "Sessions directory unavailable ({e}); session file will not be written"
                );
                None
            }
        };

        // SAFETY-CRITICAL ORDERING: consume `--events-fd` here, BEFORE
        // `create_backend` spawns the debug adapter. `EventWriter::from_raw_fd`
        // re-sets `FD_CLOEXEC` on the inherited write end (the child supervisor
        // clears it in `pre_exec` so this proxy inherits it); if the adapter were
        // spawned first, that CLOEXEC-cleared fd would leak into the adapter (a
        // grandchild), and the supervisor's read end would never see EOF until
        // the whole descendant subtree exited — defeating per-child reaping. Keep
        // this above `create_backend`.
        #[cfg(unix)]
        let event_writer = match self.backend.events_fd() {
            Some(fd) => EventWriter::from_raw_fd(fd)?,
            None => EventWriter::stdout(),
        };
        #[cfg(not(unix))]
        let event_writer = EventWriter::stdout();

        let session_config = with_allow_list(self.backend.into_session_config()?, self.allow)?;
        tracing::debug!("Session config: {:?}", session_config);
        let is_headless = session_config.debug_request.is_some();
        let policy = session_config.policy();
        if session_config.watch {
            anyhow::ensure!(
                is_headless,
                "`watch` requires a headless session with `debugRequest`"
            );
            policy.check("watch", Operation::Inspect.into())?;
        }
        if session_config.access.is_some() {
            tracing::info!(
                allowed = %operation_names(&policy.allowed()),
                "Enforcing an access policy on control-plane calls"
            );
        }
        // With an access policy, a session takes its override token from
        // DAPPER_OVERRIDE_TOKEN, which is how a child spawned for
        // `startDebugging` gets its parent's. Otherwise a headless session
        // makes one for its launcher, which learns it from DAPPER_READY.
        let override_token = if session_config.access.is_none() {
            None
        } else if let Some(token) = OverrideToken::from_env()
            .with_context(|| format!("{} is not an override token", OverrideToken::ENV_VAR))?
        {
            Some(token)
        } else {
            is_headless
                .then(OverrideToken::generate)
                .transpose()
                .context("Failed to make an override token")?
        };

        let mut backend = create_backend(&session_config.spawn_config).await?;
        let adapter_pid = backend.process_id();
        let adapter_exit = backend.take_exit_status();

        // Create the proxy server
        let proxy_server = ProxyServer::new(
            backend,
            config,
            sessions.clone(),
            session_id.clone(),
            self.parent_session_id.clone(),
        );
        let proxy_server = configure_observation(proxy_server, &session_config)?;
        let control_client = proxy_server.create_client(ClientId::new("control-plane"));

        #[cfg(unix)]
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

        // Teardown hook for child sessions (set below for headless + Unix +
        // autoSpawn). Used by the control-plane `stop` and the shutdown cascade so
        // children are torn down before the parent.
        let mut child_teardown_hook: Option<control_plane_server::ChildTeardownHook> = None;

        // Create DAP client based on mode:
        // - Headless mode (debug_request present): use in-memory channel with SessionInitializer
        // - Normal mode: use TCP server or stdio for external IDE client
        let (dap_client, mut initializer_handle) = if is_headless {
            // Headless mode: create in-memory channel pair
            tracing::info!("Running in headless mode (no external DAP client)");
            let (server_channel, client_channel) = DuplexChannel::in_memory(64 * 1024);

            // Wire the child-session supervisor (Unix-only; gated on autoSpawn).
            // On non-Unix or when autoSpawn is off, there is no channel and
            // `startDebugging` reverse requests fail closed.
            #[cfg(unix)]
            let child_spawn_tx = match crate::child_supervisor::setup_child_supervisor(
                &session_config,
                session_id,
                self.scope_id.clone(),
                override_token.clone(),
                reentry,
            ) {
                Some((tx, teardown)) => {
                    child_teardown_hook = Some(crate::child_supervisor::teardown_hook(teardown));
                    Some(tx)
                }
                None => None,
            };
            #[cfg(not(unix))]
            let child_spawn_tx: Option<
                tokio::sync::mpsc::Sender<dapper_proxy_server::ChildSpawnRequest>,
            > = {
                // Binding is load-bearing: the supervisor is Unix-only, so without
                // it `reentry` is an unused parameter on other targets.
                let _ = reentry;
                None
            };
            // Spawn SessionInitializer with the client side of the channel
            let own_session_id = session_id.clone();
            let reported_token = override_token.clone();
            let session_disconnect = control_client.debug_session_tracker().session_disconnect();
            let backend_activity = proxy_server.backend_activity();
            let handle = tokio::spawn(async move {
                let mut initializer = SessionInitializer::new(session_config, session_disconnect)
                    .with_event_writer(event_writer)
                    .with_policy(own_session_id, policy)
                    .with_backend_activity(backend_activity);
                if let Some(token) = reported_token {
                    initializer = initializer.with_override_token(token);
                }
                if let Some(pid) = adapter_pid {
                    initializer = initializer.with_adapter_pid(pid);
                }
                if let Some(exit_status) = adapter_exit {
                    initializer = initializer.with_adapter_exit(exit_status);
                }
                if let Some(tx) = child_spawn_tx {
                    initializer = initializer.with_child_spawn_tx(tx);
                }
                initializer.run(client_channel).await
            });

            (server_channel, Some(handle))
        } else if let Some(tcp_port) = self.client_port {
            tracing::info!("Starting TCP server for DAP client on port {}", tcp_port);
            #[cfg(unix)]
            let accepted = tokio::select! {
                result = DuplexChannel::from_tcp_server(tcp_port) => Some(result),
                _ = sigterm.recv() => None,
                _ = tokio::signal::ctrl_c() => None,
            };
            #[cfg(not(unix))]
            let accepted = tokio::select! {
                result = DuplexChannel::from_tcp_server(tcp_port) => Some(result),
                _ = tokio::signal::ctrl_c() => None,
            };
            match accepted {
                Some(Ok(channel)) => (channel, None),
                Some(Err(error)) => return Err(error),
                None => {
                    tracing::info!("Received shutdown signal while waiting for DAP client");
                    return Ok(0);
                }
            }
        } else {
            (DuplexChannel::from_stdio(), None)
        };

        let proxy_server_handle = if is_headless {
            tokio::spawn(proxy_server.run_headless(dap_client))
        } else {
            tokio::spawn(proxy_server.run(dap_client))
        };
        let proxy_server_abort = proxy_server_handle.abort_handle();

        let cleanup_client = control_client.clone();

        // Start the control plane server
        let control_plane_result = control_plane_server::start_control_plane(ControlPlaneParams {
            port: control_port,
            proxy_client: control_client,
            proxy_server_abort: proxy_server_abort.clone(),
            session_id: session_id.clone(),
            scope_id: self.scope_id.clone(),
            child_teardown: child_teardown_hook.clone(),
            access: AccessControl {
                policy,
                override_token,
            },
        })
        .await;

        let control_plane_server = match control_plane_result {
            Ok(server) => {
                tracing::info!("Control plane started on port: {}", server.port);
                Some(server)
            }
            Err(e) if is_headless => {
                tracing::error!(
                    "Failed to start control plane in headless mode: {:#}; shutting down",
                    e
                );
                Self::graceful_shutdown(
                    &cleanup_client,
                    &proxy_server_abort,
                    child_teardown_hook.as_ref(),
                )
                .await;
                if let Some(handle) = initializer_handle.take() {
                    handle.abort();
                }
                let _ = proxy_server_handle.await;
                if let (Some(store), Some(session)) = (
                    &sessions,
                    cleanup_client.debug_session_tracker().get_session_info(),
                ) && let Err(delete_err) = store.delete(&session)
                {
                    tracing::warn!("{}", delete_err);
                }
                return Err(e.context("Failed to start control plane in headless mode"));
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to start control plane: {:#}. Continuing without control plane.",
                    e
                );
                None
            }
        };

        let (needs_shutdown, exit_code) = tokio::select! {
            // No shutdown: the proxy server task has already torn itself down.
            result = proxy_server_handle => {
                let exit_code =
                    proxy_exit_code(result, initializer_handle.take(), Self::SHUTDOWN_TIMEOUT)
                        .await;
                (false, exit_code)
            }
            result = async {
                match initializer_handle.as_mut() {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            } => {
                // Only a failed initializer shuts down; after a finished one the
                // idempotent catch-all teardown below covers it.
                let exit_code = initializer_exit_code(result);
                (exit_code != 0, exit_code)
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Received SIGINT, shutting down gracefully...");
                (true, 0)
            }
            _ = async {
                #[cfg(unix)]
                sigterm.recv().await;
                #[cfg(not(unix))]
                std::future::pending::<()>().await;
            } => {
                tracing::info!("Received SIGTERM, shutting down gracefully...");
                (true, 0)
            }
        };

        if needs_shutdown {
            Self::graceful_shutdown(
                &cleanup_client,
                &proxy_server_abort,
                child_teardown_hook.as_ref(),
            )
            .await;
        }

        // Catch-all: ensure children are torn down on any exit path (e.g. the
        // proxy server task ending on its own, which doesn't go through
        // graceful_shutdown). Idempotent with the graceful/stop paths above.
        if let Some(teardown) = &child_teardown_hook {
            teardown().await;
        }

        // Wait for open calls: the process exits next, and an unwritten `stop`
        // reply reaches its caller as a broken pipe.
        if let Some(server) = control_plane_server {
            server.shutdown(Duration::from_secs(1)).await;
        }

        // Clean up session file if it was created
        if let (Some(store), Some(session)) = (
            &sessions,
            cleanup_client.debug_session_tracker().get_session_info(),
        ) {
            if let Err(e) = store.delete(&session) {
                tracing::warn!("{}", e);
            } else {
                tracing::info!("Session file cleaned up successfully");
            }
        }

        Ok(exit_code)
    }

    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

    /// Send a DAP disconnect to the backend debugger, then abort the proxy
    /// server task. Fields like `terminate_debuggee` and `suspend_debuggee`
    /// are omitted so the debug adapter applies its own default behavior.
    async fn graceful_shutdown(
        proxy_client: &dapper_proxy_server::ProxyClient,
        proxy_server_abort: &tokio::task::AbortHandle,
        child_teardown: Option<&control_plane_server::ChildTeardownHook>,
    ) {
        // Children-before-parent: tear down child sessions before disconnecting
        // the parent's own adapter.
        if let Some(teardown) = child_teardown {
            teardown().await;
        }
        let deadline = tokio::time::Instant::now() + Self::SHUTDOWN_TIMEOUT;
        let request = Request::new(RequestCommand::Disconnect(Some(
            DisconnectArguments::default(),
        )));
        match proxy_client
            .send_message_with_timeout(request, Self::SHUTDOWN_TIMEOUT)
            .await
        {
            Ok(reply) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, reply.response).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => {
                        tracing::debug!(
                            "Proxy closed before answering DAP disconnect during shutdown"
                        );
                    }
                    Err(_) => {
                        tracing::warn!(
                            "Timed out waiting for DAP disconnect response during shutdown"
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!("DAP disconnect request failed during shutdown: {}", e);
            }
        }
        proxy_server_abort.abort();
    }
}

/// Logs how the headless initializer ended and returns the process exit code.
///
/// A failure carries `dapper_event` and `session_failure_kind` so telemetry can
/// tell a failed handshake from a session that went silent after it.
fn initializer_exit_code(result: Result<anyhow::Result<()>, JoinError>) -> i32 {
    match result {
        Ok(Ok(())) => {
            tracing::info!("Headless session ended");
            0
        }
        Ok(Err(e)) => {
            // Only the post-handshake receive loop fails with `SessionHungError`;
            // any other error comes from the handshake itself.
            let session_failure_kind = if e.is::<SessionHungError>() {
                SessionFailureKind::Hung
            } else {
                SessionFailureKind::Handshake
            };
            tracing::error!(
                dapper_event = %TelemetryEvent::DapSessionFailed,
                session_failure_kind = %session_failure_kind,
                "DAP initialization failed, shutting down proxy: {e:#}"
            );
            1
        }
        Err(e) => {
            tracing::error!(
                dapper_event = %TelemetryEvent::DapSessionFailed,
                session_failure_kind = %SessionFailureKind::Panicked,
                "DAP initializer task panicked, shutting down proxy: {e}"
            );
            1
        }
    }
}

async fn proxy_exit_code(
    proxy_result: Result<anyhow::Result<()>, JoinError>,
    initializer_handle: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    shutdown_timeout: Duration,
) -> i32 {
    // Only the control-plane `stop` cancels this task while the select runs.
    let stopped = matches!(&proxy_result, Err(e) if e.is_cancelled());
    let proxy_code = log_proxy_server_exit(proxy_result);
    let init_code = match initializer_handle {
        // Bounded: SIGTERM goes unhandled here, and the initializer can block
        // on a child-session spawn or a full events pipe.
        Some(handle) if !stopped => {
            let abort = handle.abort_handle();
            match tokio::time::timeout(shutdown_timeout, handle).await {
                Ok(result) => initializer_exit_code(result),
                Err(_) => {
                    abort.abort();
                    tracing::warn!(
                        "Headless initializer still running after the proxy server stopped"
                    );
                    1
                }
            }
        }
        _ => 0,
    };
    if proxy_code != 0 {
        proxy_code
    } else {
        init_code
    }
}

fn log_proxy_server_exit(result: Result<anyhow::Result<()>, JoinError>) -> i32 {
    match result {
        Ok(Ok(())) => {
            tracing::info!("Proxy server completed successfully");
            0
        }
        Ok(Err(e)) => {
            tracing::error!("Proxy server error: {e:#}");
            1
        }
        // A control-plane `stop` ends the proxy by aborting its task.
        Err(e) if e.is_cancelled() => {
            tracing::info!("Proxy server stopped");
            0
        }
        Err(e) => {
            tracing::error!("Proxy server task panicked: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::net::Ipv4Addr;
    use std::net::SocketAddr;

    use clap::Parser;
    use dapper_session::config::DebugRequest;
    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;
    use crate::cli::Cli;
    use crate::cli::Commands;
    use crate::cli::tests::CapturedEvents;

    fn tcp_config() -> DebugSessionConfig {
        DebugSessionConfig::builder()
            .spawn_config(SpawnConfig::Tcp(TcpSpawnConfig {
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4711),
            }))
            .build()
    }

    async fn run_with_missing_adapter(mut config: serde_json::Value, allow: &str) -> anyhow::Error {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        config["spawnConfig"] = serde_json::json!({
            "type": "stdio", "cmd": dir.path().join("missing-adapter")
        });
        tokio::fs::write(&path, config.to_string()).await.unwrap();
        let proxy = Proxy::try_parse_from([
            "proxy",
            "--allow",
            allow,
            "from-config",
            path.to_str().unwrap(),
        ])
        .unwrap();
        proxy
            .run(
                &SessionId::from("watch-test"),
                DapperConfig::default(),
                Reentry::Standalone,
            )
            .await
            .expect_err("the adapter does not exist")
    }

    fn assert_adapter_spawn_attempted(error: anyhow::Error) {
        let error = error
            .downcast::<std::io::Error>()
            .expect("expected a missing adapter");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn the_first_client_sees_a_reader_only_for_an_opted_in_session() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        for watch in [false, true] {
            let session: DebugSessionConfig = serde_json::from_value(serde_json::json!({
                "spawnConfig": {"type":"tcp", "addr": listener.local_addr().unwrap()},
                "debugRequest": { "request":"attach" },
                "watch": watch,
            }))
            .unwrap();
            let backend = create_backend(&session.spawn_config).await.unwrap();
            let server = ProxyServer::new(
                backend,
                DapperConfig::default(),
                None,
                SessionId::generate(),
                None,
            );
            let client = configure_observation(server, &session)
                .unwrap()
                .create_client(ClientId::new("control-plane"));
            assert_eq!(
                client
                    .debug_session_tracker()
                    .observation_reader()
                    .is_some(),
                watch
            );
        }
    }

    #[tokio::test]
    async fn watch_requires_a_headless_session_before_starting_the_adapter() {
        let error = run_with_missing_adapter(serde_json::json!({"watch": true}), "full").await;
        assert!(error.to_string().contains("debugRequest"), "{error:#}");
    }

    #[tokio::test]
    async fn watch_requires_inspect_but_not_read_values() {
        let config = serde_json::json!({"watch": true, "debugRequest": {"request": "attach"}});
        let error = run_with_missing_adapter(config.clone(), "read_values").await;
        assert!(
            error.to_string().contains("`watch` needs inspect"),
            "{error:#}"
        );

        let error = run_with_missing_adapter(config, "structure").await;
        assert_adapter_spawn_attempted(error);
    }

    #[tokio::test]
    async fn watch_off_needs_neither_headless_mode_nor_inspect() {
        let error = run_with_missing_adapter(serde_json::json!({"watch": false}), "stop").await;
        assert_adapter_spawn_attempted(error);
    }

    #[test]
    fn allow_takes_presets_and_operations_comma_separated_or_repeated() {
        let cli = Cli::try_parse_from([
            "dapper",
            "proxy",
            "--allow",
            "minimal,navigate",
            "--allow",
            "stop",
            "tcp",
            "127.0.0.1:4711",
        ])
        .expect("known grants should parse");
        let Commands::Proxy(proxy) = cli.command else {
            panic!("expected the proxy subcommand");
        };
        let config =
            with_allow_list(tcp_config(), proxy.allow).expect("only --allow sets a policy");

        assert_eq!(
            config.policy().allowed(),
            dapper_access::Preset::Minimal.operations()
                | dapper_access::Operation::Navigate
                | dapper_access::Operation::Stop
        );
    }

    #[test]
    fn allow_refuses_an_unknown_name() {
        let error = Cli::try_parse_from([
            "dapper",
            "proxy",
            "--allow",
            "everything",
            "tcp",
            "127.0.0.1:4711",
        ])
        .map(drop)
        .expect_err("an unknown grant should not parse");
        assert!(
            error
                .to_string()
                .contains("`everything` is neither a preset"),
            "the error should list the valid names; got: {error}"
        );
    }

    #[test]
    fn without_allow_the_config_keeps_its_own_access() {
        assert_eq!(
            with_allow_list(tcp_config(), None)
                .expect("nothing to merge")
                .access,
            None
        );
        let mut config = tcp_config();
        config.access = Some(AccessConfig {
            allow: vec!["structure".parse().expect("structure is a preset")],
        });
        assert_eq!(
            with_allow_list(config.clone(), None)
                .expect("nothing to merge")
                .access,
            config.access
        );
    }

    #[test]
    fn allow_refuses_a_config_that_sets_its_own_access() {
        let mut config = tcp_config();
        config.access = Some(AccessConfig {
            allow: vec!["full".parse().expect("full is a preset")],
        });
        let error = with_allow_list(
            config,
            Some(vec!["structure".parse().expect("structure is a preset")]),
        )
        .expect_err("two policies should not be merged");
        assert!(
            error.to_string().contains("set it in one place"),
            "got: {error}"
        );
    }

    /// `BackendMode::Process` takes the adapter command as a
    /// `trailing_var_arg` with `allow_hyphen_values`, so everything after it
    /// belongs to the adapter, including flags that are otherwise global.
    #[test]
    fn reason_after_adapter_command_goes_to_the_adapter() {
        // An exported DAPPER_REASON would satisfy cli.reason and mask the passthrough.
        temp_env::with_var_unset("DAPPER_REASON", || {
            let cli = Cli::try_parse_from([
                "dapper",
                "proxy",
                "process",
                "python",
                "-m",
                "debugpy",
                "--reason",
                "swallowed by the adapter",
            ])
            .expect("the adapter command absorbs trailing flags");

            assert_eq!(
                cli.reason, None,
                "a trailing --reason belongs to the adapter, not to dapper"
            );

            let Commands::Proxy(proxy) = cli.command else {
                panic!("expected the proxy subcommand");
            };
            let BackendMode::Process { cmd } = proxy.backend else {
                panic!("expected the process backend");
            };
            assert_eq!(
                cmd,
                [
                    "python",
                    "-m",
                    "debugpy",
                    "--reason",
                    "swallowed by the adapter"
                ],
                "the flag must reach the adapter argv verbatim"
            );
        });
    }

    #[test]
    fn env_reason_survives_the_adapter_passthrough() {
        temp_env::with_var("DAPPER_REASON", Some("from the environment"), || {
            let cli = Cli::try_parse_from([
                "dapper",
                "proxy",
                "process",
                "python",
                "--reason",
                "swallowed by the adapter",
            ])
            .expect("the adapter command absorbs trailing flags");

            assert_eq!(cli.reason.as_deref(), Some("from the environment"));

            let Commands::Proxy(proxy) = cli.command else {
                panic!("expected the proxy subcommand");
            };
            let BackendMode::Process { cmd } = proxy.backend else {
                panic!("expected the process backend");
            };
            assert_eq!(cmd, ["python", "--reason", "swallowed by the adapter"]);
        });
    }

    #[test]
    fn reason_before_the_subcommand_is_parsed_by_dapper() {
        temp_env::with_var_unset("DAPPER_REASON", || {
            let cli = Cli::try_parse_from([
                "dapper",
                "--reason",
                "attach to the failing test - dapper help proxy",
                "proxy",
                "process",
                "python",
                "-m",
                "debugpy",
            ])
            .expect("leading --reason parses for every subcommand");

            assert_eq!(
                cli.reason.as_deref(),
                Some("attach to the failing test - dapper help proxy")
            );

            let Commands::Proxy(proxy) = cli.command else {
                panic!("expected the proxy subcommand");
            };
            let BackendMode::Process { cmd } = proxy.backend else {
                panic!("expected the process backend");
            };
            assert_eq!(
                cmd,
                ["python", "-m", "debugpy"],
                "dapper's own flag must not leak into the adapter argv"
            );
        });
    }

    #[test]
    fn test_parse_valid_socket_addr() {
        assert_eq!(
            parse_socket_addr("127.0.0.1:8080").unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080)
        );
        assert_eq!(
            parse_socket_addr("255.255.255.255:22").unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)), 22)
        );
    }

    #[test]
    fn test_parse_hostname_socket_addr() {
        // Test localhost resolution
        let addr = parse_socket_addr("localhost:8080").unwrap();
        assert!(addr.ip() == Ipv4Addr::LOCALHOST || addr.ip() == std::net::Ipv6Addr::LOCALHOST);
        assert_eq!(addr.port(), 8080);
    }

    #[test]
    fn test_parse_socket_addr_invalid_format() {
        assert!(parse_socket_addr("127.0.0.1").is_err()); // Missing port
        assert!(parse_socket_addr("invalid").is_err()); // Invalid name
        assert!(parse_socket_addr("8080").is_err()); // Missing host
        // ":8080" is resolved successfully on Windows via to_socket_addrs,
        // so we only assert it's invalid on Unix.
        #[cfg(unix)]
        assert!(parse_socket_addr(":8080").is_err()); // Has separator but missing host
        // A bare, unbracketed IPv6 literal is ambiguous once split on `:` and
        // must be rejected rather than silently mis-split (e.g. `::1` -> `[::]:1`).
        assert!(parse_socket_addr("::1").is_err());
        assert!(parse_socket_addr("fe80::1").is_err());
    }

    #[test]
    fn test_parse_bracketed_ipv6_socket_addr() {
        // Bracketed IPv6 literals with a port parse correctly (via the fast path).
        let addr = parse_socket_addr("[::1]:8080").unwrap();
        assert_eq!(addr.ip(), std::net::Ipv6Addr::LOCALHOST);
        assert_eq!(addr.port(), 8080);
    }

    #[test]
    fn test_parse_socket_addr_invalid_port() {
        assert!(parse_socket_addr("127.0.0.1:99999").is_err());
    }

    #[test]
    fn test_proxy_tcp_command_parsing() {
        let args = vec!["proxy", "--scope-id", "test-scope", "tcp", "127.0.0.1:8080"];
        let proxy = Proxy::try_parse_from(args).unwrap();

        match proxy.backend {
            BackendMode::Tcp { addr } => {
                assert_eq!(
                    addr,
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080)
                );
            }
            _ => panic!("Expected TCP backend mode"),
        }
        assert_eq!(proxy.scope_id, Some(ScopeId::new("test-scope")));
    }

    #[test]
    fn test_proxy_tcp_command_invalid_address() {
        // On Windows, ":8080" is resolved successfully by to_socket_addrs,
        // so this test only validates the error path on Unix.
        #[cfg(unix)]
        {
            let args = vec!["proxy", "--scope-id", "test-scope", "tcp", ":8080"];
            let result = Proxy::try_parse_from(args);
            assert!(result.is_err());

            let error_msg = result.unwrap_err().to_string();
            assert!(error_msg.contains("failed to lookup address information"));
        }

        // Use a clearly invalid address that fails on all platforms.
        let args = vec![
            "proxy",
            "--scope-id",
            "test-scope",
            "tcp",
            "not_a_valid_addr",
        ];
        let result = Proxy::try_parse_from(args);
        assert!(result.is_err());
    }

    #[test]
    fn test_proxy_tcp_command_missing_address() {
        let args = vec!["proxy", "--scope-id", "test-scope", "tcp"];
        let result = Proxy::try_parse_from(args);
        assert!(result.is_err());

        let error_msg = result.unwrap_err().to_string();
        assert!(error_msg.contains("required"));
    }

    #[test]
    fn test_proxy_process_command_parsing() {
        let args = vec![
            "proxy",
            "--scope-id",
            "test-scope",
            "process",
            "lldb-dap",
            "arg1",
            "value1",
        ];
        let proxy = Proxy::try_parse_from(args).unwrap();

        match proxy.backend {
            BackendMode::Process { cmd } => {
                assert_eq!(
                    cmd,
                    vec![
                        "lldb-dap".to_string(),
                        "arg1".to_string(),
                        "value1".to_string()
                    ]
                );
            }
            _ => panic!("Expected Process backend mode"),
        }
        assert_eq!(proxy.scope_id, Some(ScopeId::new("test-scope")));
    }

    #[cfg(unix)]
    #[test]
    fn test_proxy_uds_command_parsing() {
        let args = vec![
            "proxy",
            "--scope-id",
            "test-scope",
            "uds",
            "/tmp/debug.sock",
        ];
        let proxy = Proxy::try_parse_from(args).unwrap();

        match proxy.backend {
            BackendMode::Uds { path } => {
                assert_eq!(path, PathBuf::from("/tmp/debug.sock"));
            }
            _ => panic!("Expected UDS backend mode"),
        }
        assert_eq!(proxy.scope_id, Some(ScopeId::new("test-scope")));
    }

    #[cfg(unix)]
    #[test]
    fn test_proxy_uds_command_missing_path() {
        let args = vec!["proxy", "--scope-id", "test-scope", "uds"];
        let result = Proxy::try_parse_from(args);
        assert!(result.is_err());

        let error_msg = result.unwrap_err().to_string();
        assert!(error_msg.contains("required"));
    }

    #[test]
    fn test_scope_id_optional() {
        // Test that scope_id can be omitted
        let args = vec!["proxy", "tcp", "127.0.0.1:8080"];
        let proxy =
            temp_env::with_var_unset("DAPPER_SCOPE_ID", || Proxy::try_parse_from(args).unwrap());
        assert_eq!(proxy.scope_id, None);

        match proxy.backend {
            BackendMode::Tcp { addr } => {
                assert_eq!(
                    addr,
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080)
                );
            }
            _ => panic!("Expected TCP backend mode"),
        }
    }

    #[test]
    fn scope_id_falls_back_to_env_var() {
        temp_env::with_var("DAPPER_SCOPE_ID", Some("env-scope"), || {
            let proxy = Proxy::try_parse_from(["proxy", "tcp", "127.0.0.1:8080"]).unwrap();
            assert_eq!(proxy.scope_id, Some(ScopeId::new("env-scope")));

            let proxy = Proxy::try_parse_from([
                "proxy",
                "--scope-id",
                "cli-scope",
                "tcp",
                "127.0.0.1:8080",
            ])
            .unwrap();
            assert_eq!(
                proxy.scope_id,
                Some(ScopeId::new("cli-scope")),
                "an explicit --scope-id, as child proxies pass, must win over the env var"
            );
        });
    }

    #[test]
    fn test_proxy_process_with_double_dash_args() {
        // Test that arguments starting with -- are captured as part of cmd
        let args = vec![
            "proxy",
            "--scope-id",
            "test-scope",
            "process",
            "/path/to/debugger",
            "--interpreter=vscode",
            "--configDir=/some/path",
        ];
        let proxy = Proxy::try_parse_from(args).unwrap();

        match proxy.backend {
            BackendMode::Process { cmd } => {
                assert_eq!(cmd.len(), 3);
                assert_eq!(cmd[0], "/path/to/debugger");
                assert_eq!(cmd[1], "--interpreter=vscode");
                assert_eq!(cmd[2], "--configDir=/some/path");
            }
            _ => panic!("Expected Process backend mode"),
        }
        assert_eq!(proxy.scope_id, Some(ScopeId::new("test-scope")));
    }

    #[test]
    fn test_proxy_process_with_single_dash_args() {
        // Test that arguments starting with - are captured as part of cmd
        let args = vec![
            "proxy",
            "--scope-id",
            "test-scope",
            "process",
            "my-debugger",
            "-v",
            "-port",
            "8080",
        ];
        let proxy = Proxy::try_parse_from(args).unwrap();

        match proxy.backend {
            BackendMode::Process { cmd } => {
                assert_eq!(cmd.len(), 4);
                assert_eq!(cmd[0], "my-debugger");
                assert_eq!(cmd[1], "-v");
                assert_eq!(cmd[2], "-port");
                assert_eq!(cmd[3], "8080");
            }
            _ => panic!("Expected Process backend mode"),
        }
    }

    #[test]
    fn test_proxy_process_with_mixed_args() {
        // Test that a mix of regular and hyphenated args are all captured
        let args = vec![
            "proxy",
            "--scope-id",
            "test-scope",
            "process",
            "debugger.exe",
            "positional_arg",
            "--flag=value",
            "-s",
            "another_positional",
            "--another-flag",
        ];
        let proxy = Proxy::try_parse_from(args).unwrap();

        match proxy.backend {
            BackendMode::Process { cmd } => {
                assert_eq!(cmd.len(), 6);
                assert_eq!(cmd[0], "debugger.exe");
                assert_eq!(cmd[1], "positional_arg");
                assert_eq!(cmd[2], "--flag=value");
                assert_eq!(cmd[3], "-s");
                assert_eq!(cmd[4], "another_positional");
                assert_eq!(cmd[5], "--another-flag");
            }
            _ => panic!("Expected Process backend mode"),
        }
    }

    #[test]
    fn test_proxy_process_vsdbg_real_world_command() {
        // Test the real-world vsdbg command that motivated this change
        let args = vec![
            "proxy",
            "--scope-id",
            "vscode-54196",
            "--control-port",
            "0",
            "process",
            "c:\\path\\to\\vsdbg.exe",
            "--interpreter=vscode",
            "--extConfigDir=C:\\Users\\user\\.cppvsdbg\\extensions",
        ];
        let proxy = Proxy::try_parse_from(args).unwrap();

        match proxy.backend {
            BackendMode::Process { cmd } => {
                assert_eq!(cmd.len(), 3);
                assert_eq!(cmd[0], "c:\\path\\to\\vsdbg.exe");
                assert_eq!(cmd[1], "--interpreter=vscode");
                assert_eq!(
                    cmd[2],
                    "--extConfigDir=C:\\Users\\user\\.cppvsdbg\\extensions"
                );
            }
            _ => panic!("Expected Process backend mode"),
        }
        assert_eq!(proxy.scope_id, Some(ScopeId::new("vscode-54196")));
        assert_eq!(proxy.control_port, 0);
    }

    #[test]
    fn test_proxy_process_with_explicit_double_dash_separator() {
        // Test that explicit -- separator still works correctly
        let args = vec![
            "proxy",
            "--scope-id",
            "test-scope",
            "process",
            "--",
            "debugger",
            "--some-flag",
        ];
        let proxy = Proxy::try_parse_from(args).unwrap();

        match proxy.backend {
            BackendMode::Process { cmd } => {
                assert_eq!(cmd.len(), 2);
                assert_eq!(cmd[0], "debugger");
                assert_eq!(cmd[1], "--some-flag");
            }
            _ => panic!("Expected Process backend mode"),
        }
    }

    #[test]
    fn test_proxy_process_empty_cmd_fails() {
        // Test that process subcommand requires at least one argument
        let args = vec!["proxy", "--scope-id", "test-scope", "process"];
        let result = Proxy::try_parse_from(args);
        assert!(result.is_err());

        let error_msg = result.unwrap_err().to_string();
        assert!(error_msg.contains("required"));
    }

    fn captured_proxy_server_exit(result: Result<anyhow::Result<()>, JoinError>) -> CapturedEvents {
        let captured = CapturedEvents::default();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
        log_proxy_server_exit(result);
        captured
    }

    #[tokio::test]
    async fn cancelled_proxy_server_task_is_logged_as_stopped() {
        let handle = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        handle.abort();
        let captured = captured_proxy_server_exit(handle.await);

        assert!(
            captured.contains(&["level=INFO", "message=Proxy server stopped"]),
            "an aborted proxy task is how a control-plane stop ends the proxy"
        );
        assert!(
            !captured.contains(&["level=ERROR"]),
            "a control-plane stop must not be logged as an error"
        );
    }

    #[tokio::test]
    async fn only_a_failed_initializer_exits_non_zero() {
        assert_eq!(initializer_exit_code(Ok(Ok(()))), 0);
        assert_eq!(
            initializer_exit_code(Ok(Err(anyhow::anyhow!("initialize request failed")))),
            1
        );
        let panicked = tokio::spawn(async {
            panic!("initializer bug");
        })
        .await;
        assert_eq!(initializer_exit_code(panicked.map(Ok)), 1);
    }

    fn captured_initializer_exit(result: Result<anyhow::Result<()>, JoinError>) -> CapturedEvents {
        let captured = CapturedEvents::default();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
        initializer_exit_code(result);
        captured
    }

    #[test]
    fn a_failed_handshake_is_classified_as_handshake() {
        let captured =
            captured_initializer_exit(Ok(Err(anyhow::anyhow!("initialize request failed"))));

        assert!(
            captured.contains(&[
                "dapper_event=dap_session_failed",
                "session_failure_kind=handshake",
            ]),
            "a non-hung initializer error comes from the handshake"
        );
    }

    #[test]
    fn a_hung_session_is_classified_as_hung_through_context() {
        let hung = anyhow::Error::new(SessionHungError {
            timeout: Duration::from_secs(3600),
        })
        .context("receive loop failed");
        let captured = captured_initializer_exit(Ok(Err(hung)));

        assert!(
            captured.contains(&[
                "dapper_event=dap_session_failed",
                "session_failure_kind=hung",
            ]),
            "SessionHungError must be recognized even when wrapped in context"
        );
        assert!(
            !captured.contains(&["session_failure_kind=handshake"]),
            "a hung session must not also count as a failed handshake"
        );
    }

    #[tokio::test]
    async fn a_panicked_initializer_is_classified_as_panicked() {
        let panicked = tokio::spawn(async {
            panic!("initializer bug");
        })
        .await;
        let captured = captured_initializer_exit(panicked.map(Ok));

        assert!(captured.contains(&[
            "dapper_event=dap_session_failed",
            "session_failure_kind=panicked",
        ]));
    }

    #[test]
    fn a_clean_exit_emits_no_failure_event() {
        let captured = captured_initializer_exit(Ok(Ok(())));

        assert!(
            !captured.contains(&["dapper_event="]),
            "a session that ends cleanly is not an outcome failure"
        );
    }

    #[test]
    fn proxy_server_error_is_logged_with_its_cause_chain() {
        let error = anyhow::anyhow!("backend closed the connection").context("proxy loop failed");
        let captured = captured_proxy_server_exit(Ok(Err(error)));

        assert!(
            captured.contains(&[
                "level=ERROR",
                "proxy loop failed: backend closed the connection"
            ]),
            "the error log must keep the cause chain"
        );
    }

    #[tokio::test]
    async fn log_proxy_server_exit_returns_non_zero_on_error_and_panic() {
        assert_eq!(log_proxy_server_exit(Ok(Ok(()))), 0);
        assert_eq!(
            log_proxy_server_exit(Ok(Err(anyhow::anyhow!("pipeline error")))),
            1
        );

        let cancelled = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        cancelled.abort();
        assert_eq!(log_proxy_server_exit(cancelled.await), 0);

        let panicked = tokio::spawn(async {
            panic!("proxy bug");
        })
        .await;
        assert_eq!(log_proxy_server_exit(panicked.map(Ok)), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_exit_code_combines_failures_and_fails_on_initializer_timeout() {
        let ok_init = tokio::spawn(async { Ok(()) });
        assert_eq!(
            proxy_exit_code(
                Ok(Err(anyhow::anyhow!("backend failed"))),
                Some(ok_init),
                Duration::from_secs(5),
            )
            .await,
            1,
            "a proxy error must stay non-zero even when the initializer finishes cleanly"
        );

        let stuck_init = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        assert_eq!(
            proxy_exit_code(Ok(Ok(())), Some(stuck_init), Duration::from_secs(5)).await,
            1,
            "an initializer that outlives the shutdown timeout must exit non-zero"
        );

        let cancelled = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        cancelled.abort();
        let pending_init = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        let pending_abort = pending_init.abort_handle();
        assert_eq!(
            proxy_exit_code(cancelled.await, Some(pending_init), Duration::from_secs(5)).await,
            0,
            "control-plane stop cancellation must exit 0 without waiting for the initializer"
        );
        pending_abort.abort();
    }

    #[tokio::test]
    async fn headless_proxy_fails_when_control_plane_cannot_start() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();
        let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend_listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            let _accepted = backend_listener.accept().await;
            std::future::pending::<()>().await;
        });

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("session.json");
        let session_config = DebugSessionConfig::builder()
            .spawn_config(SpawnConfig::Tcp(TcpSpawnConfig { addr: backend_addr }))
            .debug_request(DebugRequest::Launch(
                serde_json::from_value(serde_json::json!({ "program": "/tmp/dummy" })).unwrap(),
            ))
            .build();
        tokio::fs::write(
            &config_path,
            serde_json::to_string(&session_config).unwrap(),
        )
        .await
        .unwrap();

        let proxy = Proxy {
            control_port: occupied_port,
            client_port: None,
            scope_id: None,
            parent_session_id: None,
            allow: None,
            backend: BackendMode::FromConfig {
                config_file: config_path,
                #[cfg(unix)]
                events_fd: None,
            },
        };

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            proxy.run(
                &SessionId::from("headless-control-plane-conflict"),
                DapperConfig::default(),
                Reentry::Standalone,
            ),
        )
        .await
        .expect("headless proxy must not hang when control plane fails to start");
        accept_task.abort();
        drop(occupied);

        let err = result.expect_err("control plane bind failure in headless mode must be fatal");
        assert!(
            format!("{err:#}").contains("Failed to start control plane in headless mode"),
            "unexpected error: {err:#}"
        );
    }
}
