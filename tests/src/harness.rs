// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use dapper_proxy_server::ProgressEvent;
use dapper_session::ScopeId;
use dapper_session::config::DebugSessionConfig;
use debugserver_types::Event;
use debugserver_types::Response;
use tempfile::NamedTempFile;
use tokio::process::Child;
use tokio::process::Command as TokioCommand;

use crate::dap_client::DapClient as GeneralDapClient;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
// Above dapper's own 60s `continue` and raw-request timeouts, so dapper reports those itself.
// Tests that exercise the `[request]` timeout configure a shorter one.
const DEBUG_COMMAND_TIMEOUT: Duration = Duration::from_secs(90);
const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

static SCOPE_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Temp file used to capture adapter diagnostics for panicking tests.
pub struct AdapterLog {
    file: NamedTempFile,
}

/// Executable and arguments used to spawn the selected DAP adapter.
pub struct AdapterCommand {
    pub executable: String,
    pub arguments: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RealAdapterProfile {
    Debugpy,
    Lldb,
}

/// The executable that runs Dapper's CLI: Dapper's own, or a host that embeds
/// Dapper behind one of its subcommands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DapperExecutable {
    Standalone(String),
    Embedded { host: String, subcommand: String },
}

impl AdapterLog {
    pub fn new() -> Result<Self> {
        let file = NamedTempFile::new().context("Failed to create adapter log file")?;
        Ok(Self { file })
    }

    pub fn path(&self) -> &Path {
        self.file.path()
    }
}

impl Drop for AdapterLog {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        match std::fs::read_to_string(self.file.path()) {
            Ok(contents) if contents.is_empty() => {
                eprintln!(
                    "--- adapter log empty (adapter wrote nothing; non-lldb-dap adapters never do) ---"
                );
            }
            Ok(contents) => {
                eprintln!(
                    "--- adapter log start ---\n{}\n--- adapter log end ---",
                    contents.trim_end()
                );
            }
            Err(error) => {
                eprintln!(
                    "--- adapter log unreadable ({}): {} ---",
                    self.file.path().display(),
                    error
                );
            }
        }
    }
}

/// A DAP client connected to a Dapper proxy subprocess.
pub struct DapClient {
    inner_client: GeneralDapClient,
    last_seq: i64,
    unanswered: HashSet<i64>,
    unclaimed_responses: BTreeMap<i64, Response>,
    _adapter_log: AdapterLog,
}

/// Captured output from a Dapper debug CLI invocation.
pub struct DebugCliOutput {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

impl DapClient {
    pub fn new(scope_id: Option<ScopeId>) -> Result<Self> {
        Self::new_with_binary(&dapper_executable()?, None, scope_id)
    }

    pub fn new_with_adapter_args(scope_id: Option<ScopeId>, adapter_args: &[&str]) -> Result<Self> {
        Self::new_with_binary_and_adapter_args(&dapper_executable()?, None, scope_id, adapter_args)
    }

    pub fn new_with_control_plane_port(
        control_port: Option<u16>,
        scope_id: Option<ScopeId>,
    ) -> Result<Self> {
        Self::new_with_binary(&dapper_executable()?, control_port, scope_id)
    }

    pub fn new_with_binary(
        dapper: &DapperExecutable,
        control_port: Option<u16>,
        scope_id: Option<ScopeId>,
    ) -> Result<Self> {
        Self::new_with_binary_and_adapter_args(dapper, control_port, scope_id, &[])
    }

    pub fn new_with_binary_and_adapter_args(
        dapper: &DapperExecutable,
        control_port: Option<u16>,
        scope_id: Option<ScopeId>,
        adapter_args: &[&str],
    ) -> Result<Self> {
        Self::spawn(proxy_process_command(
            dapper,
            control_port,
            scope_id,
            &[],
            adapter_args,
        )?)
    }

    /// Starts the proxy with `proxy_args`, such as `--allow minimal`, before
    /// its backend.
    pub fn new_with_proxy_args(scope_id: Option<ScopeId>, proxy_args: &[&str]) -> Result<Self> {
        Self::spawn(proxy_process_command(
            &dapper_executable()?,
            None,
            scope_id,
            proxy_args,
            &[],
        )?)
    }

    /// Starts the proxy with `DAPPER_CONFIG_DIR` pointing at `config_dir`, so
    /// its `config.toml` replaces the defaults.
    pub fn new_with_config_dir(scope_id: Option<ScopeId>, config_dir: &Path) -> Result<Self> {
        let mut command = proxy_process_command(&dapper_executable()?, None, scope_id, &[], &[])?;
        command.env("DAPPER_CONFIG_DIR", config_dir);
        Self::spawn(command)
    }

    pub fn new_from_config(
        config_path: impl AsRef<Path>,
        scope_id: Option<ScopeId>,
    ) -> Result<Self> {
        let mut command = dapper_command(&dapper_executable()?, "proxy");
        if let Some(scope) = scope_id {
            command.arg("--scope-id").arg(scope.as_str());
        }
        command.arg("from-config").arg(config_path.as_ref());

        Self::spawn(command)
    }

    fn spawn(mut command: Command) -> Result<Self> {
        let adapter_log = AdapterLog::new()?;
        command.env("LLDBDAP_LOG", adapter_log.path());

        Ok(Self {
            inner_client: GeneralDapClient::new_with_command(command)?,
            last_seq: 0,
            unanswered: HashSet::new(),
            unclaimed_responses: BTreeMap::new(),
            _adapter_log: adapter_log,
        })
    }

    pub fn initialize(&mut self) -> Result<()> {
        let seq = self.send_request(
            "initialize",
            Some(serde_json::json!({
                "adapterID": "dapper-test",
                "pathFormat": "path",
                "linesStartAt1": true,
                "columnsStartAt1": true,
            })),
        )?;
        self.wait_for_response(seq)?;
        Ok(())
    }

    pub fn read_event(&mut self) -> Result<Event> {
        self.inner_client.read_event()
    }

    /// Returns the next response unchecked, for tests that assert on it; use
    /// `wait_for_response` to get a request's own response.
    pub fn read_response(&mut self) -> Result<Response> {
        anyhow::ensure!(
            self.unclaimed_responses.is_empty(),
            "read_response would skip the responses buffered for requests {:?}",
            self.unclaimed_responses.keys().collect::<Vec<_>>()
        );
        let response = self.inner_client.read_response()?;
        self.unanswered.remove(&response.request_seq);
        Ok(response)
    }

    /// Sends a request and returns the `seq` to pass to `wait_for_response`.
    pub fn send_request(
        &mut self,
        command: &str,
        arguments: Option<serde_json::Value>,
    ) -> Result<i64> {
        let seq = self.last_seq + 1;
        let mut request = serde_json::json!({
            "type": "request",
            "seq": seq,
            "command": command,
        });
        if let Some(arguments) = arguments {
            request["arguments"] = arguments;
        }
        self.inner_client.send(request.to_string())?;
        self.last_seq = seq;
        self.unanswered.insert(seq);
        Ok(seq)
    }

    /// Waits for the successful response to request `seq`. Responses to other
    /// requests that arrive first are kept for their own `wait_for_response`.
    pub fn wait_for_response(&mut self, seq: i64) -> Result<Response> {
        anyhow::ensure!(
            self.unanswered.contains(&seq),
            "request {seq} was never sent or was already answered"
        );
        let deadline = Instant::now() + DEFAULT_TIMEOUT;
        let awaited = format!("the response to request {seq}");
        let response = loop {
            if let Some(response) = self.unclaimed_responses.remove(&seq) {
                break response;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(receive_error(
                    RecvTimeoutError::Timeout,
                    DEFAULT_TIMEOUT,
                    &awaited,
                ));
            }
            let response = self
                .inner_client
                .read_response_timeout(remaining)
                .map_err(|error| receive_error(error, DEFAULT_TIMEOUT, &awaited))?;
            let request_seq = response.request_seq;
            anyhow::ensure!(
                self.unanswered.contains(&request_seq),
                "received a response to request {request_seq}, which was never sent or was already answered"
            );
            anyhow::ensure!(
                !self.unclaimed_responses.contains_key(&request_seq),
                "received a second response to request {request_seq}"
            );
            self.unclaimed_responses.insert(request_seq, response);
        };
        self.unanswered.remove(&seq);
        if !response.success {
            return Err(request_failure(seq, &response));
        }
        Ok(response)
    }

    /// The failure of request `seq`, if a failed response to it has arrived.
    /// Only for error paths: responses to other requests are discarded.
    fn received_failure(&mut self, seq: i64) -> Option<anyhow::Error> {
        if let Some(response) = self.unclaimed_responses.get(&seq) {
            return (!response.success).then(|| request_failure(seq, response));
        }
        while let Ok(response) = self
            .inner_client
            .read_response_timeout(Duration::from_secs(1))
        {
            if response.request_seq == seq {
                return (!response.success).then(|| request_failure(seq, &response));
            }
        }
        None
    }

    pub fn launch(&mut self, launch_arguments: serde_json::Value) -> Result<()> {
        let launch_seq = self.send_request("launch", Some(launch_arguments))?;
        if let Err(error) = self.wait_for_event("initialized") {
            return Err(self.received_failure(launch_seq).unwrap_or(error));
        }

        let configuration_done_seq = self.send_request("configurationDone", None)?;
        self.wait_for_response(configuration_done_seq)?;
        // debugpy withholds the `launch` response until `configurationDone` arrives.
        self.wait_for_response(launch_seq)?;

        Ok(())
    }

    pub fn wait_for_event(&mut self, event_name: &str) -> Result<Event> {
        self.wait_for_event_timeout(event_name, DEFAULT_TIMEOUT)
    }

    pub fn wait_for_event_timeout(&mut self, event_name: &str, timeout: Duration) -> Result<Event> {
        let deadline = Instant::now() + timeout;
        let awaited = format!("event '{event_name}'");
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(receive_error(RecvTimeoutError::Timeout, timeout, &awaited));
            }
            let event = self
                .inner_client
                .read_event_timeout(remaining)
                .map_err(|error| receive_error(error, timeout, &awaited))?;
            if event.event == event_name {
                return Ok(event);
            }
        }
    }

    pub fn kill(&mut self) -> Result<()> {
        self.inner_client.kill()
    }
}

fn request_failure(seq: i64, response: &Response) -> anyhow::Error {
    anyhow!(
        "`{}` request {seq} failed: {}",
        response.command,
        response.message.as_deref().unwrap_or("no error message")
    )
}

fn receive_error(error: RecvTimeoutError, timeout: Duration, awaited: &str) -> anyhow::Error {
    match error {
        RecvTimeoutError::Timeout => anyhow!("timed out after {timeout:?} waiting for {awaited}"),
        RecvTimeoutError::Disconnected => anyhow!("dapper closed stdout before {awaited}"),
    }
}

/// The `dapper proxy process` command that fronts the injected adapter.
fn proxy_process_command(
    dapper: &DapperExecutable,
    control_port: Option<u16>,
    scope_id: Option<ScopeId>,
    proxy_args: &[&str],
    adapter_args: &[&str],
) -> Result<Command> {
    let adapter = adapter_command()?;

    let mut command = dapper_command(dapper, "proxy");
    if let Some(port) = control_port {
        command.arg("--control-port").arg(port.to_string());
    }
    if let Some(scope) = scope_id {
        command.arg("--scope-id").arg(scope.as_str());
    }
    command.args(proxy_args);
    command.arg("process").arg(adapter.executable);
    command.args(adapter.arguments);
    command.args(adapter_args);
    Ok(command)
}

/// Returns the adapter command supplied by the E2E runner or Buck target.
pub fn adapter_command() -> Result<AdapterCommand> {
    let executable = std::env::var("DAPPER_TEST_ADAPTER_EXECUTABLE")
        .context("DAPPER_TEST_ADAPTER_EXECUTABLE must name the DAP adapter")?;
    let arguments = match std::env::var("DAPPER_TEST_ADAPTER_ARGUMENTS") {
        Ok(arguments) => serde_json::from_str(&arguments)
            .context("DAPPER_TEST_ADAPTER_ARGUMENTS must be a JSON string array")?,
        Err(std::env::VarError::NotPresent) => Vec::new(),
        Err(error) => {
            return Err(error).context("DAPPER_TEST_ADAPTER_ARGUMENTS must be valid Unicode");
        }
    };

    Ok(AdapterCommand {
        executable,
        arguments,
    })
}

/// Returns the real-adapter profile selected by the E2E runner.
pub fn real_adapter_profile() -> Result<RealAdapterProfile> {
    match std::env::var("DAPPER_TEST_ADAPTER_PROFILE") {
        Ok(profile) if profile == "debugpy" => Ok(RealAdapterProfile::Debugpy),
        Ok(profile) if profile == "lldb" => Ok(RealAdapterProfile::Lldb),
        Ok(profile) => anyhow::bail!("unsupported real-adapter profile: {profile}"),
        Err(std::env::VarError::NotPresent) => {
            anyhow::bail!("DAPPER_TEST_ADAPTER_PROFILE must identify the real adapter")
        }
        Err(error) => Err(error).context("DAPPER_TEST_ADAPTER_PROFILE must be valid Unicode"),
    }
}

/// Creates a Dapper command with the test session directory and logging policy.
pub fn dapper_command(dapper: &DapperExecutable, subcommand: &str) -> Command {
    let (program, host_subcommand) = match dapper {
        DapperExecutable::Standalone(path) => (path, None),
        DapperExecutable::Embedded {
            host,
            subcommand: host_subcommand,
        } => (host, Some(host_subcommand)),
    };
    let mut command = Command::new(program);
    command.args(host_subcommand).arg(subcommand);
    command.env(
        "DAPPER_SESSIONS_DIR",
        dapper_session::get_user_temp_dir().join("test_sessions"),
    );
    command.env("DAPPER_DISABLE_SCUBA", "1");
    // Child processes are non-test builds that would otherwise load the
    // developer's config file or append to the shared log file.
    command.env(
        "DAPPER_CONFIG_DIR",
        dapper_session::get_user_temp_dir()
            .join(format!("dapper-e2e-absent-config-{}", std::process::id())),
    );
    command.env_remove("DAPPER_OUTPUT_JSON");
    command.env_remove("DAPPER_OVERRIDE_TOKEN");
    command.env("DAPPER_LOG_PATH", NULL_DEVICE);
    command
}

/// Generates a unique scope ID for an E2E test session.
pub fn generate_test_scope_id(test_name: &str) -> ScopeId {
    let counter = SCOPE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "test-{}-{}-{}-{}",
        test_name,
        std::process::id(),
        counter,
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the system clock should be after the Unix epoch")
            .as_nanos()
    )
    .into()
}

fn test_debuggee_path() -> Result<PathBuf> {
    let debuggee = std::env::var("DAPPER_TEST_DEBUGGEE")
        .context("DAPPER_TEST_DEBUGGEE must name the test debuggee")?;
    std::fs::canonicalize(&debuggee)
        .with_context(|| format!("failed to resolve test debuggee: {debuggee}"))
}

/// Returns the canonical source path supplied by the E2E runner.
pub fn test_source_path() -> Result<PathBuf> {
    let source = std::env::var("DAPPER_TEST_SOURCE")
        .context("DAPPER_TEST_SOURCE must name the debuggee source file")?;
    std::fs::canonicalize(&source)
        .with_context(|| format!("failed to resolve test source: {source}"))
}

/// Finds the line immediately after a marker comment in a debuggee source.
pub async fn find_breakpoint_line_by_marker(source: &Path, marker: &str) -> Result<i64> {
    let content = tokio::fs::read_to_string(source)
        .await
        .with_context(|| format!("failed to read test source: {}", source.display()))?;

    for (index, line) in content.lines().enumerate() {
        if line.contains(marker) {
            return Ok((index + 2) as i64);
        }
    }

    anyhow::bail!(
        "marker `{marker}` not found in test source: {}",
        source.display()
    )
}

fn launch_argument_overrides() -> Result<serde_json::Map<String, serde_json::Value>> {
    match std::env::var("DAPPER_TEST_LAUNCH_ARGUMENT_OVERRIDES") {
        Ok(overrides) => serde_json::from_str(&overrides)
            .context("DAPPER_TEST_LAUNCH_ARGUMENT_OVERRIDES must be a JSON object"),
        Err(std::env::VarError::NotPresent) => Ok(serde_json::Map::new()),
        Err(error) => {
            Err(error).context("DAPPER_TEST_LAUNCH_ARGUMENT_OVERRIDES must be valid Unicode")
        }
    }
}

/// Verifies the session context rendered around a real-adapter tool response.
pub fn assert_context_contains_session_info(content: &str) -> Result<()> {
    let debuggee = test_debuggee_path()?;
    let overrides = launch_argument_overrides()?;
    let debugger = overrides
        .get("type")
        .and_then(serde_json::Value::as_str)
        .context("launch argument overrides must identify the debugger with `type`")?;

    let program = debuggee
        .file_name()
        .context("the test debuggee path should name a file")?
        .to_string_lossy();
    let header = content
        .lines()
        .find(|line| line.starts_with("Session "))
        .with_context(|| format!("response should start with a session header: {content}"))?;
    anyhow::ensure!(
        header.contains(&format!(" | {debugger} launch | ")),
        "the session header should identify a `{debugger}` launch: {header}"
    );
    anyhow::ensure!(
        header.ends_with(&format!(" | {program}")),
        "the session header should name program `{program}`: {header}"
    );
    Ok(())
}

/// Starts a stopped debug session backed by the fake DAP adapter.
pub fn setup_stopped_fake_debug_session(
    test_name: &str,
    adapter_args: &[&str],
) -> Result<(ScopeId, DapClient)> {
    let scope_id = generate_test_scope_id(test_name);

    let mut dap_client = DapClient::new_with_adapter_args(Some(scope_id.clone()), adapter_args)?;
    dap_client.initialize()?;
    dap_client.launch(serde_json::json!({}))?;
    dap_client.wait_for_event("stopped")?;

    Ok((scope_id, dap_client))
}

/// Starts an injected real adapter and pauses its debuggee at program entry.
pub fn setup_stopped_debug_session(test_name: &str) -> Result<(ScopeId, DapClient)> {
    let scope_id = generate_test_scope_id(test_name);
    let dap_client = start_stopped_debug_session(scope_id.clone())?;

    Ok((scope_id, dap_client))
}

/// Starts a stopped real-adapter session in a caller-provided scope.
pub fn start_stopped_debug_session(scope_id: ScopeId) -> Result<DapClient> {
    launch_stopped(DapClient::new(Some(scope_id))?)
}

/// [`start_stopped_debug_session`] with `proxy_args` given to the proxy.
pub fn start_stopped_debug_session_with_proxy_args(
    scope_id: ScopeId,
    proxy_args: &[&str],
) -> Result<DapClient> {
    launch_stopped(DapClient::new_with_proxy_args(Some(scope_id), proxy_args)?)
}

/// [`start_stopped_debug_session`] with the proxy reading its config from
/// `config_dir`.
pub fn start_stopped_debug_session_with_config_dir(
    scope_id: ScopeId,
    config_dir: &Path,
) -> Result<DapClient> {
    launch_stopped(DapClient::new_with_config_dir(Some(scope_id), config_dir)?)
}

fn launch_stopped(mut dap_client: DapClient) -> Result<DapClient> {
    let debuggee = test_debuggee_path()?;

    dap_client.initialize()?;
    let mut launch_arguments = serde_json::json!({
        "noDebug": false,
        "program": debuggee,
        "args": [],
        "stopOnEntry": true,
    });
    launch_arguments
        .as_object_mut()
        .expect("launch arguments literal should be an object")
        .extend(launch_argument_overrides()?);
    dap_client.launch(launch_arguments)?;
    dap_client.wait_for_event("stopped")?;

    Ok(dap_client)
}

/// Runs a Dapper debug CLI command against an optional test scope.
pub async fn run_debug_command(scope_id: Option<ScopeId>, args: &[&str]) -> Result<DebugCliOutput> {
    run_debug_command_with_binary(&dapper_executable()?, scope_id, args).await
}

/// Runs a debug CLI command using an explicit Dapper executable.
pub async fn run_debug_command_with_binary(
    dapper: &DapperExecutable,
    scope_id: Option<ScopeId>,
    args: &[&str],
) -> Result<DebugCliOutput> {
    debug_command_output(dapper, scope_id, &[], args).await
}

/// [`run_debug_command`] with `envs` set for this one command.
pub async fn run_debug_command_with_env(
    scope_id: Option<ScopeId>,
    envs: &[(&str, &str)],
    args: &[&str],
) -> Result<DebugCliOutput> {
    debug_command_output(&dapper_executable()?, scope_id, envs, args).await
}

/// Run `dapper <subcommand> <args>` with `envs` set for this one command.
pub async fn run_dapper_command_with_env(
    subcommand: &str,
    envs: &[(&str, &str)],
    args: &[&str],
) -> Result<DebugCliOutput> {
    command_output(&dapper_executable()?, subcommand, None, envs, args).await
}

async fn debug_command_output(
    dapper: &DapperExecutable,
    scope_id: Option<ScopeId>,
    envs: &[(&str, &str)],
    args: &[&str],
) -> Result<DebugCliOutput> {
    command_output(dapper, "debug", scope_id, envs, args).await
}

async fn command_output(
    dapper: &DapperExecutable,
    subcommand: &str,
    scope_id: Option<ScopeId>,
    envs: &[(&str, &str)],
    args: &[&str],
) -> Result<DebugCliOutput> {
    let mut command = TokioCommand::from(dapper_command(dapper, subcommand));
    if let Some(scope) = scope_id {
        command.arg("--scope-id").arg(scope.as_str());
    }
    command.args(args);
    command.envs(envs.iter().copied());
    command.kill_on_drop(true);

    let output = tokio::time::timeout(DEBUG_COMMAND_TIMEOUT, command.output())
        .await
        .with_context(|| {
            format!(
                "`dapper {subcommand} {}` did not finish within {DEBUG_COMMAND_TIMEOUT:?}",
                args.join(" ")
            )
        })?
        .with_context(|| format!("failed to run `dapper {subcommand}`"))?;

    Ok(DebugCliOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        success: output.status.success(),
    })
}

/// Parses a progress event from a Dapper stdout line.
pub fn parse_progress_event(line: &str) -> Option<ProgressEvent> {
    line.strip_prefix("[DAPPER_SESSION] ")
        .and_then(|json| serde_json::from_str(json).ok())
}

/// Spawns a headless Dapper proxy from a generated configuration file.
pub async fn spawn_proxy_from_config(
    config: &DebugSessionConfig,
    scope_id: &ScopeId,
) -> Result<(Child, NamedTempFile, AdapterLog)> {
    spawn_proxy_from_config_with_binary(&dapper_executable()?, config, scope_id).await
}

/// [`spawn_proxy_from_config`] with an explicit Dapper executable.
pub async fn spawn_proxy_from_config_with_binary(
    dapper: &DapperExecutable,
    config: &DebugSessionConfig,
    scope_id: &ScopeId,
) -> Result<(Child, NamedTempFile, AdapterLog)> {
    let mut config_file = NamedTempFile::new()?;
    serde_json::to_writer(&mut config_file, config)?;
    config_file.flush()?;

    let adapter_log = AdapterLog::new()?;

    let child = TokioCommand::from(dapper_command(dapper, "proxy"))
        .arg("--scope-id")
        .arg(scope_id.as_str())
        .arg("from-config")
        .arg(config_file.path())
        .env("LLDBDAP_LOG", adapter_log.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("failed to spawn Dapper proxy")?;

    Ok((child, config_file, adapter_log))
}

/// [`spawn_proxy_from_config`] with `env` added to the proxy's environment and
/// its stderr piped, for tests that read what it complains about.
pub async fn spawn_proxy_from_config_with_env(
    config: &DebugSessionConfig,
    scope_id: &ScopeId,
    env: &[(&str, &OsStr)],
) -> Result<(Child, NamedTempFile)> {
    let mut config_file = NamedTempFile::new()?;
    serde_json::to_writer(&mut config_file, config)?;
    config_file.flush()?;

    let child = TokioCommand::from(dapper_command(&dapper_executable()?, "proxy"))
        .arg("--scope-id")
        .arg(scope_id.as_str())
        .arg("from-config")
        .arg(config_file.path())
        .envs(env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to spawn Dapper proxy")?;

    Ok((child, config_file))
}

pub(crate) fn dapper_executable() -> Result<DapperExecutable> {
    std::env::var("DAPPER_TEST_EXECUTABLE")
        .map(DapperExecutable::Standalone)
        .context("DAPPER_TEST_EXECUTABLE must name the Dapper binary")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::process::Command;
    use std::time::Duration;
    use std::time::Instant;

    use serde_json::Value;
    use serde_json::json;

    use super::DapClient;
    use super::DapperExecutable;
    use super::NULL_DEVICE;
    use super::dapper_command;
    use super::generate_test_scope_id;
    use super::run_debug_command_with_binary;

    fn client_running(command: Command) -> DapClient {
        DapClient::spawn(command).expect("should spawn the stand-in server")
    }

    fn client_replaying(messages: &[Value]) -> DapClient {
        let framed: String = messages
            .iter()
            .map(|message| {
                let body = message.to_string();
                format!("Content-Length: {}\r\n\r\n{body}", body.len())
            })
            .collect();
        let mut printf = Command::new("printf");
        printf.arg("%s").arg(framed);
        let mut client = client_running(printf);
        client.unanswered = messages
            .iter()
            .filter_map(|message| message["request_seq"].as_i64())
            .collect();
        client.last_seq = client.unanswered.iter().copied().max().unwrap_or(0);
        client
    }

    fn response(request_seq: i64, command: &str) -> Value {
        json!({
            "type": "response",
            "seq": 0,
            "request_seq": request_seq,
            "command": command,
            "success": true,
        })
    }

    #[test]
    fn wait_for_response_matches_request_seq_in_any_order() {
        let mut client =
            client_replaying(&[response(2, "configurationDone"), response(1, "launch")]);

        let launch = client
            .wait_for_response(1)
            .expect("the launch response should arrive");
        let configuration_done = client
            .wait_for_response(2)
            .expect("the configurationDone response should be kept until claimed");

        assert_eq!(launch.command, "launch");
        assert_eq!(configuration_done.command, "configurationDone");
    }

    #[test]
    fn wait_for_response_rejects_a_seq_that_was_never_sent() {
        let mut client = client_replaying(&[response(1, "launch")]);

        let error = client
            .wait_for_response(2)
            .expect_err("request 2 was never sent");

        assert_eq!(
            error.to_string(),
            "request 2 was never sent or was already answered"
        );
    }

    #[test]
    fn wait_for_response_rejects_a_second_response_to_a_buffered_request() {
        let mut client = client_replaying(&[
            response(2, "threads"),
            response(2, "scopes"),
            response(1, "launch"),
        ]);

        let error = client
            .wait_for_response(1)
            .expect_err("the repeated response to request 2 should fail the wait");

        assert_eq!(error.to_string(), "received a second response to request 2");
        assert_eq!(
            client.unclaimed_responses[&2].command, "threads",
            "the first response to request 2 must stay buffered"
        );
    }

    #[test]
    fn wait_for_response_rejects_a_second_response_to_an_answered_request() {
        let mut client = client_replaying(&[
            response(1, "launch"),
            response(1, "launch"),
            response(2, "threads"),
        ]);
        client
            .wait_for_response(1)
            .expect("the first launch response should arrive");

        let error = client
            .wait_for_response(2)
            .expect_err("the repeated launch response should fail the wait");

        assert_eq!(
            error.to_string(),
            "received a response to request 1, which was never sent or was already answered"
        );
    }

    #[test]
    fn received_failure_reports_a_failed_response_that_already_arrived() {
        let mut failed = response(1, "launch");
        failed["success"] = json!(false);
        failed["message"] = json!("program not found");

        let error = client_replaying(&[response(2, "threads"), failed])
            .received_failure(1)
            .expect("the failed launch response should be reported");
        assert_eq!(
            error.to_string(),
            "`launch` request 1 failed: program not found"
        );
        assert!(
            client_replaying(&[response(1, "launch")])
                .received_failure(1)
                .is_none(),
            "a successful response is not a failure"
        );
    }

    #[test]
    fn wait_for_response_fails_on_an_unsuccessful_response() {
        let mut failed = response(1, "launch");
        failed["success"] = json!(false);
        failed["message"] = json!("program not found");
        let mut client = client_replaying(&[failed]);

        let error = client
            .wait_for_response(1)
            .expect_err("an unsuccessful response should fail the wait");

        assert_eq!(
            error.to_string(),
            "`launch` request 1 failed: program not found"
        );
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn run_debug_command_gives_up_on_a_cli_that_never_exits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("should create a temp dir");
        let hung_dapper = dir.path().join("dapper");
        tokio::fs::write(&hung_dapper, "#!/bin/sh\nexec sleep 600\n")
            .await
            .expect("should write the stand-in dapper");
        tokio::fs::set_permissions(&hung_dapper, std::fs::Permissions::from_mode(0o755))
            .await
            .expect("should make the stand-in executable");

        let Err(error) = run_debug_command_with_binary(
            &DapperExecutable::Standalone(
                hung_dapper
                    .to_str()
                    .expect("temp paths should be UTF-8")
                    .to_owned(),
            ),
            None,
            &["threads"],
        )
        .await
        else {
            panic!("a CLI that never exits should time out");
        };

        assert_eq!(
            error.to_string(),
            "`dapper debug threads` did not finish within 90s"
        );
    }

    #[test]
    fn an_embedded_dapper_runs_behind_its_host_subcommand() {
        let command = dapper_command(
            &DapperExecutable::Embedded {
                host: "/opt/fdb".to_owned(),
                subcommand: "dapper".to_owned(),
            },
            "proxy",
        );

        assert_eq!(command.get_program(), "/opt/fdb");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["dapper", "proxy"],
            "the host's subcommand comes before Dapper's own"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_event_timeout_times_out_on_silent_channel() {
        let mut sleep = Command::new("sleep");
        sleep.arg("60");
        let mut client = client_running(sleep);

        let start = Instant::now();
        let error = client
            .wait_for_event_timeout("stopped", Duration::from_millis(50))
            .expect_err("a silent proxy should time out");

        assert_eq!(
            error.to_string(),
            "timed out after 50ms waiting for event 'stopped'"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout should fire promptly rather than hang"
        );
    }

    #[test]
    fn wait_for_event_timeout_fails_immediately_on_disconnected_channel() {
        let mut client = client_replaying(&[]);

        let start = Instant::now();
        let error = client
            .wait_for_event_timeout("stopped", Duration::from_secs(60))
            .expect_err("a closed stdout should fail immediately");

        assert_eq!(
            error.to_string(),
            "dapper closed stdout before event 'stopped'"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "disconnect should not wait for the 60s timeout"
        );
    }

    #[test]
    fn wait_for_event_timeout_skips_unrelated_events() {
        let mut client = client_replaying(&[
            json!({"type": "event", "seq": 1, "event": "output"}),
            json!({"type": "event", "seq": 2, "event": "stopped"}),
        ]);

        let event = client
            .wait_for_event_timeout("stopped", Duration::from_secs(5))
            .expect("the matching event should arrive");

        assert_eq!(event.event, "stopped");
    }

    #[test]
    fn dapper_command_isolates_environment_and_allows_overrides() {
        let mut command =
            dapper_command(&DapperExecutable::Standalone("dapper".to_owned()), "debug");
        let envs: HashMap<&OsStr, Option<&OsStr>> = command.get_envs().collect();

        assert!(
            envs.get(OsStr::new("DAPPER_CONFIG_DIR"))
                .and_then(|v| *v)
                .is_some(),
            "DAPPER_CONFIG_DIR should default to an absent path"
        );
        assert_eq!(
            envs.get(OsStr::new("DAPPER_OUTPUT_JSON")),
            Some(&None),
            "DAPPER_OUTPUT_JSON should be cleared"
        );
        assert_eq!(
            envs.get(OsStr::new("DAPPER_OVERRIDE_TOKEN")),
            Some(&None),
            "DAPPER_OVERRIDE_TOKEN should be cleared"
        );
        assert_eq!(
            envs.get(OsStr::new("DAPPER_LOG_PATH")),
            Some(&Some(OsStr::new(NULL_DEVICE))),
            "DAPPER_LOG_PATH should default to the null device"
        );

        command
            .env("DAPPER_CONFIG_DIR", "/custom/config")
            .env("DAPPER_OUTPUT_JSON", "true")
            .env("DAPPER_OVERRIDE_TOKEN", "test-override-token")
            .env("DAPPER_LOG_PATH", "/custom/dapper.log");
        let overridden: HashMap<&OsStr, Option<&OsStr>> = command.get_envs().collect();

        assert_eq!(
            overridden.get(OsStr::new("DAPPER_CONFIG_DIR")),
            Some(&Some(OsStr::new("/custom/config")))
        );
        assert_eq!(
            overridden.get(OsStr::new("DAPPER_OUTPUT_JSON")),
            Some(&Some(OsStr::new("true")))
        );
        assert_eq!(
            overridden.get(OsStr::new("DAPPER_OVERRIDE_TOKEN")),
            Some(&Some(OsStr::new("test-override-token")))
        );
        assert_eq!(
            overridden.get(OsStr::new("DAPPER_LOG_PATH")),
            Some(&Some(OsStr::new("/custom/dapper.log")))
        );
    }

    #[test]
    fn generate_test_scope_id_includes_pid_and_monotonic_counter() {
        let first = generate_test_scope_id("unique");
        let second = generate_test_scope_id("unique");
        let prefix = format!("test-unique-{}-", std::process::id());

        assert!(first.as_str().starts_with(&prefix), "{first}");
        assert!(second.as_str().starts_with(&prefix), "{second}");
        assert_ne!(first, second);
    }
}
