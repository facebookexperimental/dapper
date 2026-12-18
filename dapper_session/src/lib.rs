// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::fs::OpenOptions;
use std::fs::{self};
use std::io::BufWriter;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::TcpListener;
use std::net::ToSocketAddrs;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Context;
use chrono::DateTime;
use chrono::Local;
use serde::Deserialize;
use serde::Serialize;
use strum::Display;

mod child_session;
pub mod config;
pub mod observation;

mod port;
pub use port::Port;

mod session_id;
pub use session_id::SessionId;

mod scope_id;
pub use scope_id::ScopeClause;
pub use scope_id::ScopeId;

// Shared debug-session domain types. These live here — the leaf crate both
// the data plane (dapper_proxy_server) and the control plane
// (dapper_control_api) depend on — so the proxy does not have to pull the
// gRPC stack in just to name its result types.
mod breakpoint_info;
pub use breakpoint_info::BreakpointInfo;

mod exception_filter_entry;
pub use exception_filter_entry::ExceptionFilterEntry;

mod expansion;
pub use expansion::Expansion;

mod output_event;
pub use output_event::BufferedOutput;
pub use output_event::OutputEvent;

mod execution_state_summary;
pub use execution_state_summary::ExecutionStateSummary;
pub use execution_state_summary::ExecutionStatus;
pub use execution_state_summary::VersionedExecutionStateSummary;

mod response_context;
pub use response_context::ResponseContext;

mod navigation_type;
pub use navigation_type::NavigationType;

mod response;
pub use response::CapabilitiesResult;
pub use response::NavigateResult;
pub use response::NavigationResult;
pub use response::RawDapResult;
pub use response::ScopesResult;
pub use response::SessionsResult;
pub use response::SetBreakpointsResult;
pub use response::SetExceptionBreakpointsResult;
pub use response::SetVariableResult;
pub use response::StackTraceResult;
pub use response::StatusResult;
pub use response::ThreadsResult;
pub use response::VariablesResult;
pub use response::WaitedEvent;

/// User-specific temp directory for dapper artifacts.
///
/// `dapper_tracing` keeps a deliberate private copy of this function (it
/// stays dependency-free); the two must agree so logs and session artifacts
/// land under the same directory. Change both together.
pub fn get_user_temp_dir() -> PathBuf {
    let base = env::temp_dir();
    #[cfg(unix)]
    {
        let username = env::var("USER").unwrap_or_else(|_| "unknown".to_string());
        base.join(format!("dapper-{}", username))
    }
    #[cfg(not(unix))]
    {
        base.join("dapper")
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: POSIX `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// Create `dir` (and any missing parents) with mode `0700` on Unix, and when it
/// already exists verify it is a real, current-user-owned directory rather than
/// a symlink or another user's directory, tightening loose permissions to `0700`.
pub fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;

        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("Failed to create directory: {}", dir.display()))?;

        let meta = fs::symlink_metadata(dir)
            .with_context(|| format!("Failed to inspect directory: {}", dir.display()))?;
        if meta.file_type().is_symlink() {
            anyhow::bail!("Refusing to use symlinked directory: {}", dir.display());
        }
        if !meta.is_dir() {
            anyhow::bail!("Path is not a directory: {}", dir.display());
        }
        if meta.uid() != current_uid() {
            anyhow::bail!(
                "Directory {} is not owned by the current user",
                dir.display()
            );
        }
        if meta.permissions().mode() & 0o777 != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("Failed to set 0700 permissions on {}", dir.display()))?;
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create directory: {}", dir.display()))?;
    }
    Ok(())
}

/// Reject `session_id` values that could escape a parent directory or form an
/// invalid filename when embedded into a per-session artifact path.
pub fn validate_session_id_for_filename(session_id: &SessionId) -> anyhow::Result<()> {
    let id = session_id.as_str();
    if id.is_empty()
        || id == "."
        || id.contains('/')
        || id.contains('\\')
        || id.contains(':')
        || id.contains("..")
        || id.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        anyhow::bail!("Invalid session id for filename: {id:?}");
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn proc_stat_is_alive(stat: &str) -> bool {
    // `/proc/{pid}/stat` formats `<pid> (<comm>) <state> ...`; `<comm>` may
    // contain spaces or `)`, so split on the last `)` to locate `<state>`.
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    let state = rest.trim_start().as_bytes().first().copied();
    !matches!(state, None | Some(b'Z') | Some(b'X') | Some(b'x'))
}

#[cfg(any(target_os = "linux", test))]
fn proc_stat_read_is_alive(result: std::io::Result<String>) -> bool {
    match result {
        Ok(stat) => proc_stat_is_alive(&stat),
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        // Reading `/proc/{pid}/stat` mid-exit can also return ESRCH (3) on Linux.
        #[cfg(target_os = "linux")]
        Err(err) if err.raw_os_error() == Some(3) => false,
        // Conservatively assume alive on permission or I/O errors, matching
        // the macOS and Windows branches.
        Err(_) => true,
    }
}

#[cfg(any(target_os = "windows", test))]
fn tasklist_csv_contains_pid(stdout: &str, pid: u32) -> bool {
    let target = pid.to_string();
    stdout.lines().any(|line| {
        let Some(rest) = line.trim().strip_prefix('"') else {
            return false;
        };
        let Some((_, after_image)) = rest.split_once("\",\"") else {
            return false;
        };
        let Some((pid_field, _)) = after_image.split_once('"') else {
            return false;
        };
        pid_field == target
    })
}

fn is_session_file_name(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s.starts_with("dapper_proxy_") && s.ends_with(".json"))
}

/// Resolve a `(host, port)` pair to a `SocketAddr` via the standard
/// `ToSocketAddrs` resolution on the tuple. This correctly handles IPv4, IPv6
/// (including literals like `::1`), and hostnames, without any manual
/// `host:port` string formatting — which would mishandle bare IPv6 literals.
pub fn resolve_socket_addr(host: &str, port: u16) -> anyhow::Result<SocketAddr> {
    // Propagate the underlying resolver error directly (no `with_context`): some
    // callers — notably the CLI address parser and its tests — rely on the raw
    // "failed to lookup address information" message surfacing through `Display`
    // (clap renders value-parser errors via `Display`, dropping the source chain).
    (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow::anyhow!("No socket address resolved for {host}:{port}"))
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Display)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum RequestType {
    Launch,
    Attach,
}

/// The `type` field of a launch/attach request's arguments (`cppvsdbg`,
/// `hhvm`, ...), naming the debugger the session drives. Shared so the
/// persisted `SessionInfo` and the proxy's tracing both report the same value.
pub fn session_type_from_args(debugger_args: &serde_json::Value) -> Option<&str> {
    debugger_args.get("type").and_then(|v| v.as_str())
}

/// Session information for a dapper proxy instance
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub session_id: SessionId,
    pub pid: u32,
    pub control_plane_port: Option<Port>,
    pub started_at: i64,
    pub command_line_args: Vec<String>,
    pub current_working_directory: Option<PathBuf>,
    pub scope_id: Option<ScopeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_type: Option<RequestType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debuggee_process_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debugger_args: Option<serde_json::Value>,
    /// The session id of the parent proxy that spawned this session as a child
    /// (in response to a `startDebugging` reverse request). `None` for root
    /// sessions started directly by a user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<SessionId>,
}

impl SessionInfo {
    pub fn generate(
        session_id: SessionId,
        control_plane_port: Option<Port>,
        scope_id: Option<ScopeId>,
        request_type: Option<RequestType>,
        debugger_args: Option<serde_json::Value>,
    ) -> Self {
        let pid = process::id();
        let started_at = Local::now().timestamp();
        // Don't swap in `env::args` — it panics on a non-UTF-8 `argv[0]`, and
        // this runs on the live proxy path.
        let command_line_args = env::args_os()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let current_working_directory = env::current_dir().ok();

        let session_type = debugger_args
            .as_ref()
            .and_then(session_type_from_args)
            .map(|s| s.to_string());

        let program_path = debugger_args
            .as_ref()
            .and_then(|args| args.get("program"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let debuggee_process_id = debugger_args
            .as_ref()
            .and_then(|args| args.get("processId"))
            .and_then(|v| v.as_i64());

        SessionInfo {
            session_id,
            pid,
            control_plane_port,
            started_at,
            command_line_args,
            current_working_directory,
            scope_id,
            request_type,
            session_type,
            program_path,
            debuggee_process_id,
            debugger_args,
            parent_session_id: None,
        }
    }

    /// Set the parent session id (the proxy that spawned this one as a child).
    /// `None` for root sessions.
    pub fn with_parent_session_id(mut self, parent_session_id: Option<SessionId>) -> Self {
        self.parent_session_id = parent_session_id;
        self
    }

    /// Name the debugger after the adapter the proxy spawned (`lldb-dap`) when
    /// the request's arguments carry no `type`, as fdb's LLDB launches do. A
    /// `type` always wins.
    pub fn with_adapter_fallback(mut self, adapter: Option<&str>) -> Self {
        if self.session_type.is_none() {
            self.session_type = adapter.map(str::to_owned);
        }
        self
    }

    fn is_process_alive(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            proc_stat_read_is_alive(fs::read_to_string(format!("/proc/{}/stat", self.pid)))
        }

        #[cfg(target_os = "windows")]
        {
            use std::process::Command;
            let output = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {}", self.pid), "/FO", "CSV", "/NH"])
                .output();
            match output {
                Ok(o) => tasklist_csv_contains_pid(&String::from_utf8_lossy(&o.stdout), self.pid),
                Err(_) => true, // conservatively assume alive
            }
        }

        #[cfg(target_os = "macos")]
        {
            // Signal 0 checks process existence without sending a signal.
            let output = std::process::Command::new("kill")
                .args(["-0", &self.pid.to_string()])
                .output();
            match output {
                Ok(o) => o.status.success(),
                Err(_) => true, // conservatively assume alive
            }
        }

        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            true
        }
    }

    fn is_port_reachable(&self) -> bool {
        match self.control_plane_port {
            None => false,
            Some(port) => {
                let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port.get());
                matches!(
                    TcpListener::bind(addr),
                    Err(err) if err.kind() == ErrorKind::AddrInUse
                )
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.is_process_alive() && self.is_port_reachable()
    }
}

/// A directory of session files.
///
/// Owns the location so callers — and tests — decide where sessions live
/// instead of relying on process-global state.
#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    /// The standard per-user location: `DAPPER_SESSIONS_DIR` if set and
    /// non-empty, otherwise under the user data directory.
    pub fn default_location() -> anyhow::Result<Self> {
        Self::default_location_from(env::var_os("DAPPER_SESSIONS_DIR"))
    }

    fn default_location_from(sessions_dir_env: Option<OsString>) -> anyhow::Result<Self> {
        if let Some(env_dir) = sessions_dir_env.filter(|dir| !dir.is_empty()) {
            return Ok(Self::at(env_dir));
        }

        let dir = dirs::data_dir()
            .ok_or_else(|| anyhow::anyhow!("Failed to get data directory"))?
            .join("dapper")
            .join("sessions");
        Ok(Self::at(dir))
    }

    /// A store at an explicit directory (tests, embedders).
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn file_path(&self, session: &SessionInfo) -> anyhow::Result<PathBuf> {
        validate_session_id_for_filename(&session.session_id)?;
        let filename = format!(
            "dapper_proxy_{}_{}_{}.json",
            session.started_at, session.pid, session.session_id
        );
        Ok(self.dir.join(filename))
    }

    pub fn save(&self, session: &SessionInfo) -> anyhow::Result<PathBuf> {
        let file_path = self.file_path(session)?;

        ensure_private_dir(&self.dir)
            .with_context(|| format!("Failed to prepare session dir: {}", self.dir.display()))?;

        // Write to a temporary file first, then atomically rename into place.
        // This prevents concurrent readers (iter_sessions) from seeing an
        // empty or partially-written file and deleting it. The temp name is
        // unique per save so concurrent saves of the same session cannot
        // rename each other's half-written temp file into place.
        static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
        let tmp_path = file_path.with_extension(format!(
            "json.tmp.{}.{}",
            process::id(),
            NEXT_TMP.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&tmp_path)
            .with_context(|| format!("Failed to create session file: {}", tmp_path.display()))?;

        let mut writer = BufWriter::new(file);
        let write_result =
            serde_json::to_writer(&mut writer, session).context("Failed to serialize session info");
        let flush_result =
            write_result.and_then(|()| writer.flush().context("Failed to flush session file"));

        if let Err(e) = flush_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }

        if let Err(e) = fs::rename(&tmp_path, &file_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e).with_context(|| {
                format!(
                    "Failed to rename {} -> {}",
                    tmp_path.display(),
                    file_path.display()
                )
            });
        }

        Ok(file_path)
    }

    pub fn delete(&self, session: &SessionInfo) -> anyhow::Result<()> {
        let file_path = self.file_path(session)?;

        match fs::remove_file(&file_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(anyhow::anyhow!(
                "Failed to delete session file {}: {e}",
                file_path.display()
            )),
        }
    }

    #[cfg(unix)]
    fn is_trusted_store_dir(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;

        let meta = match fs::symlink_metadata(&self.dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                tracing::debug!(
                    "Sessions directory {} does not exist yet; returning empty sessions iterator.",
                    self.dir.display()
                );
                return false;
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to inspect sessions directory {}: {}. Returning empty sessions iterator.",
                    self.dir.display(),
                    e
                );
                return false;
            }
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            tracing::warn!(
                "Refusing to read sessions from non-directory or symlink path {}",
                self.dir.display()
            );
            return false;
        }
        if meta.uid() != current_uid() {
            tracing::warn!(
                "Refusing to read sessions from directory {} not owned by the current user",
                self.dir.display()
            );
            return false;
        }
        if meta.permissions().mode() & 0o022 != 0 {
            tracing::warn!(
                "Refusing to read sessions from group/world-writable directory {}",
                self.dir.display()
            );
            return false;
        }
        true
    }

    fn read_trusted_session_file(path: &Path) -> Option<Vec<u8>> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            use std::os::unix::fs::OpenOptionsExt;
            use std::os::unix::fs::PermissionsExt;

            // `O_NOFOLLOW` prevents following a raced-in symlink and
            // `O_NONBLOCK` prevents blocking if a FIFO was swapped in.
            let mut opts = OpenOptions::new();
            opts.read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            let mut file = match opts.open(path) {
                Ok(file) => file,
                Err(e) => {
                    tracing::warn!("Failed to open session file {}: {}", path.display(), e);
                    return None;
                }
            };
            let fstat = match file.metadata() {
                Ok(meta) => meta,
                Err(e) => {
                    tracing::warn!("Failed to stat open session file {}: {}", path.display(), e);
                    return None;
                }
            };
            if !fstat.is_file() {
                tracing::warn!("Skipping non-regular session file {}", path.display());
                return None;
            }
            if fstat.uid() != current_uid() || (fstat.permissions().mode() & 0o022) != 0 {
                tracing::warn!(
                    "Skipping session file {} with untrusted owner or write permissions",
                    path.display()
                );
                return None;
            }
            let mut contents = Vec::new();
            match file.read_to_end(&mut contents) {
                Ok(_) => Some(contents),
                Err(e) => {
                    tracing::warn!("Failed to read session file {}: {}", path.display(), e);
                    None
                }
            }
        }
        #[cfg(not(unix))]
        {
            match fs::read(path) {
                Ok(contents) => Some(contents),
                Err(e) => {
                    tracing::warn!("Failed to read session file {}: {}", path.display(), e);
                    None
                }
            }
        }
    }

    /// Iterate all parseable `dapper_proxy_*.json` regular files together with
    /// their on-disk paths. Corrupt (non-JSON) session files are deleted as
    /// debris from crashed sessions; valid JSON files that fail `SessionInfo`
    /// deserialization are skipped so a newer binary's live session is kept.
    fn iter_sessions_with_paths(&self) -> impl Iterator<Item = (PathBuf, SessionInfo)> + use<> {
        #[cfg(unix)]
        let trusted_dir = self.is_trusted_store_dir();
        #[cfg(not(unix))]
        let trusted_dir = true;

        let mut paths: Vec<PathBuf> = if !trusted_dir {
            Vec::new()
        } else {
            fs::read_dir(&self.dir)
                .map(|entries| {
                    entries
                        .filter_map(|entry| {
                            let entry = entry.ok()?;
                            if !is_session_file_name(&entry.file_name()) {
                                return None;
                            }
                            if !entry.file_type().ok()?.is_file() {
                                return None;
                            }
                            Some(entry.path())
                        })
                        .collect()
                })
                .unwrap_or_else(|e| {
                    tracing::warn!(
                        "Failed to read sessions directory {}: {}. Returning empty sessions iterator.",
                        self.dir.display(),
                        e
                    );
                    Vec::new()
                })
        };

        paths.sort();

        paths.into_iter().filter_map(|path| {
            let contents = Self::read_trusted_session_file(&path)?;

            match serde_json::from_slice(&contents) {
                Ok(session_info) => Some((path, session_info)),
                Err(e) => {
                    if serde_json::from_slice::<serde_json::Value>(&contents).is_ok() {
                        tracing::warn!(
                            "Skipping session file {} with incompatible schema: {}",
                            path.display(),
                            e
                        );
                        return None;
                    }
                    tracing::warn!("Failed to parse session file {}: {}", path.display(), e);
                    match fs::remove_file(&path) {
                        Ok(()) => {
                            tracing::info!("Deleted invalid session file: {}", path.display());
                        }
                        Err(e) => {
                            tracing::warn!("Failed to delete session file: {}", e);
                        }
                    }
                    None
                }
            }
        })
    }

    #[cfg(test)]
    fn iter_sessions(&self) -> impl Iterator<Item = SessionInfo> + use<> {
        self.iter_sessions_with_paths().map(|(_, session)| session)
    }

    /// Iterate the active sessions (optionally filtered by scope). Stale
    /// session files — ones whose process or control port is gone — are
    /// deleted as they are encountered.
    pub fn iter_active_sessions(
        &self,
        scope_id: Option<ScopeId>,
    ) -> impl Iterator<Item = SessionInfo> + use<> {
        self.iter_sessions_with_paths()
            .filter_map(move |(path, session)| {
                if let Some(ref filter_scope) = scope_id
                    && session.scope_id.as_ref() != Some(filter_scope)
                {
                    return None;
                }

                if !session.is_active() {
                    if let Err(e) = fs::remove_file(&path)
                        && e.kind() != ErrorKind::NotFound
                    {
                        tracing::warn!(
                            "Failed to delete stale session file {}: {}",
                            path.display(),
                            e
                        );
                    }
                    return None;
                }
                Some(session)
            })
    }

    pub fn find_active_session_with_id(
        &self,
        scope_id: Option<ScopeId>,
        session_id: &SessionId,
    ) -> Option<SessionInfo> {
        self.iter_sessions_with_paths().find_map(|(path, session)| {
            if let Some(ref filter_scope) = scope_id
                && session.scope_id.as_ref() != Some(filter_scope)
            {
                return None;
            }
            if session.session_id != *session_id {
                return None;
            }
            if !session.is_active() {
                if let Err(e) = fs::remove_file(&path)
                    && e.kind() != ErrorKind::NotFound
                {
                    tracing::warn!(
                        "Failed to delete stale session file {}: {}",
                        path.display(),
                        e
                    );
                }
                return None;
            }
            Some(session)
        })
    }
}

impl fmt::Display for SessionInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Session {}:", self.session_id)?;

        writeln!(f, "  {:<13} {}", "PID:", self.pid)?;

        let port_str = self
            .control_plane_port
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        writeln!(f, "  {:<13} {}", "Control Port:", port_str)?;

        writeln!(
            f,
            "  {:<13} {}",
            "Scope ID:",
            self.scope_id.as_ref().map_or("-", |s| s.as_str())
        )?;

        if let Some(request_type) = self.request_type {
            writeln!(f, "  {:<13} {}", "Request Type:", request_type)?;
        }

        if let Some(ref session_type) = self.session_type {
            writeln!(f, "  {:<13} {}", "Session Type:", session_type)?;
        }

        if let Some(ref program_path) = self.program_path {
            writeln!(f, "  {:<13} {}", "Program:", program_path)?;
        }

        if let Some(debuggee_pid) = self.debuggee_process_id {
            writeln!(f, "  {:<13} {}", "Debuggee PID:", debuggee_pid)?;
        }

        if let Some(ref parent_session_id) = self.parent_session_id {
            writeln!(f, "  {:<13} {}", "Parent Session:", parent_session_id)?;
        }

        let datetime = DateTime::from_timestamp(self.started_at, 0)
            .map(|dt| dt.with_timezone(&Local))
            .unwrap_or_else(Local::now);
        writeln!(
            f,
            "  {:<13} {}",
            "Started At:",
            datetime.format("%Y-%m-%d %H:%M:%S")
        )?;

        let dir_str = self
            .current_working_directory
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "-".to_string());
        writeln!(f, "  {:<13} {}", "Directory:", dir_str)?;

        let cmd_str = if !self.command_line_args.is_empty() {
            self.command_line_args.join(" ")
        } else {
            "-".to_string()
        };
        writeln!(f, "  {:<13} {}", "Command:", cmd_str)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Deref;

    use super::*;

    struct IsolatedStore(SessionStore);

    impl Deref for IsolatedStore {
        type Target = SessionStore;

        fn deref(&self) -> &SessionStore {
            &self.0
        }
    }

    impl Drop for IsolatedStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.dir);
        }
    }

    fn isolated_store() -> IsolatedStore {
        IsolatedStore(SessionStore::at(
            env::temp_dir().join(format!("dapper-session-test-{}", uuid::Uuid::new_v4())),
        ))
    }

    #[test]
    fn test_session_info_creation() {
        let session_info = SessionInfo::generate(
            "test-session-id".into(),
            Port::try_new(12345),
            Some("test-scope".into()),
            Some(RequestType::Launch),
            None,
        );

        assert_eq!(session_info.session_id, SessionId::new("test-session-id"));
        assert!(session_info.control_plane_port.is_some());
        assert_eq!(session_info.control_plane_port.unwrap().get(), 12345);
        assert_eq!(session_info.scope_id, Some(ScopeId::new("test-scope")));
        assert_eq!(session_info.request_type, Some(RequestType::Launch));
        assert!(session_info.pid > 0);
        assert!(session_info.started_at > 0);
        assert!(!session_info.command_line_args.is_empty());
    }

    #[test]
    fn session_type_comes_from_the_request_arguments() {
        assert_eq!(
            session_type_from_args(&serde_json::json!({"type": "cppvsdbg"})),
            Some("cppvsdbg")
        );
        assert_eq!(session_type_from_args(&serde_json::json!({})), None);
        // VS Code always sends a string, but a malformed adapter must not panic.
        assert_eq!(
            session_type_from_args(&serde_json::json!({"type": 7})),
            None
        );

        let session_info = SessionInfo::generate(
            "test-session-id".into(),
            Port::try_new(12345),
            None,
            Some(RequestType::Launch),
            Some(serde_json::json!({"type": "hhvm"})),
        );
        assert_eq!(session_info.session_type.as_deref(), Some("hhvm"));
    }

    #[test]
    fn the_adapter_names_the_debugger_only_when_the_request_has_no_type() {
        let generate = |args: serde_json::Value| {
            SessionInfo::generate(
                "test-session-id".into(),
                Port::try_new(12345),
                None,
                Some(RequestType::Launch),
                Some(args),
            )
        };

        let untyped = generate(serde_json::json!({"program": "/tmp/app"}))
            .with_adapter_fallback(Some("lldb-dap"));
        assert_eq!(
            untyped.session_type.as_deref(),
            Some("lldb-dap"),
            "a request without `type` takes the adapter's name"
        );

        let typed =
            generate(serde_json::json!({"type": "hhvm"})).with_adapter_fallback(Some("lldb-dap"));
        assert_eq!(
            typed.session_type.as_deref(),
            Some("hhvm"),
            "the request's `type` wins over the adapter's name"
        );

        let unknown = generate(serde_json::json!({})).with_adapter_fallback(None);
        assert_eq!(
            unknown.session_type, None,
            "no type and no spawned adapter leaves the debugger unnamed"
        );
    }

    #[test]
    fn empty_sessions_dir_env_falls_back_to_the_data_dir() {
        let fallback = SessionStore::default_location_from(None)
            .expect("the data directory should resolve in tests");
        let empty = SessionStore::default_location_from(Some(OsString::new()))
            .expect("an empty DAPPER_SESSIONS_DIR should fall back to the data directory");
        assert_eq!(
            empty.dir, fallback.dir,
            "an empty value must resolve like an unset one"
        );

        let set = SessionStore::default_location_from(Some("/tmp/dapper-sessions".into())).unwrap();
        assert_eq!(set.dir, PathBuf::from("/tmp/dapper-sessions"));
    }

    #[test]
    fn test_session_file_write_and_delete() {
        let session_info = SessionInfo::generate(
            "test-session-id".into(),
            Port::try_new(12345),
            Some("test-scope".into()),
            Some(RequestType::Attach),
            None,
        );

        let store = isolated_store();
        let file_path = store.save(&session_info).unwrap();
        assert!(file_path.exists());
        store.delete(&session_info).unwrap();
        assert!(!file_path.exists());
        store.delete(&session_info).unwrap();
    }

    #[test]
    fn test_current_process_is_alive() {
        let session = SessionInfo::generate(
            "test-session-id".into(),
            Port::try_new(12345),
            None,
            Some(RequestType::Launch),
            None,
        );
        assert!(session.is_process_alive());
    }

    #[test]
    fn test_is_port_reachable_with_bound_port() {
        let listener =
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();

        let bound_port = listener.local_addr().unwrap().port();
        let session = SessionInfo::generate(
            "test-session-id".into(),
            Port::try_new(bound_port),
            None,
            Some(RequestType::Attach),
            None,
        );

        assert!(session.is_port_reachable());
    }

    #[test]
    fn test_iter_sessions() {
        let store = isolated_store();

        let session1 = SessionInfo::generate(
            "session1-id".into(),
            Port::try_new(11111),
            None,
            Some(RequestType::Launch),
            None,
        );
        store.save(&session1).unwrap();

        let session2 = SessionInfo::generate(
            "session2-id".into(),
            Port::try_new(22222),
            None,
            Some(RequestType::Attach),
            None,
        );
        store.save(&session2).unwrap();

        let sessions: Vec<SessionInfo> = store.iter_sessions().collect();

        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].control_plane_port.unwrap().get(), 11111);
        assert_eq!(sessions[1].control_plane_port.unwrap().get(), 22222);

        store.delete(&session1).unwrap();
        store.delete(&session2).unwrap();
    }

    fn write_private_file(path: &Path, contents: impl AsRef<[u8]>) {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(path).unwrap();
        file.write_all(contents.as_ref()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn iter_sessions_keeps_a_session_file_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;

        if current_uid() == 0 {
            return;
        }
        let store = isolated_store();
        ensure_private_dir(&store.dir).unwrap();
        let path = store.dir.join("dapper_proxy_0_1_unreadable.json");
        write_private_file(&path, "not json");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            fs::File::open(&path).is_err(),
            "chmod 000 regular file must fail to open for reading"
        );

        assert_eq!(store.iter_sessions().count(), 0);
        assert!(
            path.exists(),
            "a read failure must not delete the session file"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_dir_all(&store.dir).unwrap();
    }

    #[test]
    fn iter_sessions_deletes_an_unparsable_session_file() {
        let store = isolated_store();
        ensure_private_dir(&store.dir).unwrap();
        let path = store.dir.join("dapper_proxy_0_1_corrupt.json");
        write_private_file(&path, "not json");

        assert_eq!(store.iter_sessions().count(), 0);
        assert!(
            !path.exists(),
            "an unparsable session file should be deleted"
        );
    }

    #[test]
    fn validate_session_id_for_filename_rejects_traversal_and_accepts_normal_ids() {
        assert!(validate_session_id_for_filename(&SessionId::from("abc-123_XYZ")).is_ok());
        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "sub/dir",
            "sub\\dir",
            "C:secrets",
            "id:stream",
            "bad\0id",
            "bad\nid",
        ] {
            assert!(
                validate_session_id_for_filename(&SessionId::from(bad)).is_err(),
                "must reject {bad:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_sets_0700_and_rejects_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let store = isolated_store();
        ensure_private_dir(&store.dir).unwrap();
        let mode = fs::symlink_metadata(&store.dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);

        fs::set_permissions(&store.dir, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&store.dir).unwrap();
        let tightened = fs::symlink_metadata(&store.dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(tightened, 0o700);

        let target = store.dir.join("real");
        fs::create_dir(&target).unwrap();
        let link = store.dir.join("symlink_dir");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());
    }

    #[test]
    fn iter_sessions_ignores_unrelated_json_and_preserves_incompatible_schema() {
        let store = isolated_store();
        ensure_private_dir(&store.dir).unwrap();

        let unrelated = store.dir.join("other.json");
        write_private_file(&unrelated, "not json");

        let future = store.dir.join("dapper_proxy_0_1_future.json");
        write_private_file(&future, r#"{"schema_version": 99, "unknown": true}"#);

        #[cfg(unix)]
        let link = {
            let target = store.dir.join("target.json");
            write_private_file(&target, "not json");
            let link = store.dir.join("dapper_proxy_0_1_link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            link
        };

        assert_eq!(store.iter_sessions().count(), 0);
        assert!(
            unrelated.exists(),
            "unrelated json files must not be deleted"
        );
        assert!(
            future.exists(),
            "valid json with an incompatible schema must not be deleted"
        );
        #[cfg(unix)]
        assert!(
            link.symlink_metadata().is_ok(),
            "symlinked session entries must be ignored, not deleted"
        );
    }

    #[test]
    fn save_and_delete_reject_unsafe_session_ids() {
        let store = isolated_store();
        for bad_id in ["", "../escape", "sub/dir", "sub\\dir", "bad\0id", ".."] {
            let session = SessionInfo::generate(bad_id.into(), None, None, None, None);
            assert!(
                store.save(&session).is_err(),
                "save must reject unsafe session_id {bad_id:?}"
            );
            assert!(
                store.delete(&session).is_err(),
                "delete must reject unsafe session_id {bad_id:?}"
            );
        }
    }

    #[test]
    fn iter_active_sessions_deletes_actual_file_path_not_reconstructed() {
        let store = isolated_store();
        ensure_private_dir(&store.dir).unwrap();

        let crafted = SessionInfo::generate("../victim".into(), None, None, None, None);
        let on_disk = store.dir.join("dapper_proxy_0_1_crafted.json");
        write_private_file(&on_disk, serde_json::to_vec(&crafted).unwrap());

        assert_eq!(store.iter_active_sessions(None).count(), 0);
        assert!(
            !on_disk.exists(),
            "stale crafted file should be removed by its on-disk path"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_save_enforces_private_dir_and_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let store = isolated_store();
        let session = SessionInfo::generate("perm-test".into(), None, None, None, None);
        let file_path = store.save(&session).unwrap();

        let dir_mode = fs::symlink_metadata(&store.dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "session dir must be created mode 0700");

        let file_mode = fs::symlink_metadata(&file_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "session file must be created mode 0600");

        fs::set_permissions(&store.dir, fs::Permissions::from_mode(0o755)).unwrap();
        store.save(&session).unwrap();
        let repaired_mode = fs::symlink_metadata(&store.dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            repaired_mode, 0o700,
            "loose dir mode must be tightened to 0700"
        );

        let target = store.dir.join("real");
        fs::create_dir(&target).unwrap();
        let link = store.dir.join("symlink_store");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let linked_store = SessionStore::at(&link);
        assert!(
            linked_store.save(&session).is_err(),
            "symlinked session dir must be rejected"
        );
    }

    #[test]
    fn proc_stat_is_alive_rejects_zombies_and_handles_parens_in_comm() {
        assert!(proc_stat_is_alive("1234 (dapper) S 1 1234 1234 0 -1"));
        assert!(proc_stat_is_alive("1234 (my (app) v2) R 1 1234 1234 0 -1"));
        assert!(!proc_stat_is_alive("1234 (dapper) Z 1 1234 1234 0 -1"));
        assert!(!proc_stat_is_alive("1234 (my (app)) Z 1 1234 1234 0 -1"));
        assert!(!proc_stat_is_alive("1234 (dapper) X 1 1234 1234 0 -1"));
        assert!(!proc_stat_is_alive("malformed"));
    }

    #[test]
    fn proc_stat_read_is_alive_assumes_alive_on_non_not_found_errors() {
        assert!(proc_stat_read_is_alive(Ok(
            "1234 (dapper) S 1 1234 1234 0 -1".to_string()
        )));
        assert!(!proc_stat_read_is_alive(Ok(
            "1234 (dapper) Z 1 1234 1234 0 -1".to_string()
        )));
        assert!(!proc_stat_read_is_alive(Err(std::io::Error::new(
            ErrorKind::NotFound,
            "no such process",
        ))));
        assert!(proc_stat_read_is_alive(Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "hidepid",
        ))));
        assert!(proc_stat_read_is_alive(Err(std::io::Error::other(
            "transient io error",
        ))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_zombie_process_is_not_alive() {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id();

        let stat_path = format!("/proc/{pid}/stat");
        let mut became_zombie = false;
        for _ in 0..100 {
            if let Ok(stat) = fs::read_to_string(&stat_path)
                && !proc_stat_is_alive(&stat)
            {
                became_zombie = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let mut session = SessionInfo::generate("zombie".into(), None, None, None, None);
        session.pid = pid;
        assert!(became_zombie, "unreaped child should enter zombie state");
        assert!(
            !session.is_process_alive(),
            "zombie process must not be treated as alive"
        );

        let _ = child.wait();
    }

    #[test]
    fn tasklist_csv_contains_pid_matches_exact_pid_field() {
        let sample = "\"dapper.exe\",\"1234\",\"Console\",\"1\",\"12,345 K\"\r\n";
        assert!(tasklist_csv_contains_pid(sample, 1234));
        assert!(
            !tasklist_csv_contains_pid(sample, 123),
            "substring of another pid must not match"
        );
        assert!(
            !tasklist_csv_contains_pid(
                "\"dapper_123.exe\",\"999\",\"Console\",\"1\",\"123 K\"\r\n",
                123
            ),
            "pid appearing in image name or memory column must not match"
        );
        assert!(tasklist_csv_contains_pid(
            "\"my,app.exe\",\"42\",\"Console\",\"1\",\"1,024 K\"\r\n",
            42
        ));
        assert!(!tasklist_csv_contains_pid(
            "INFO: No tasks are running which match the specified criteria.\r\n",
            42
        ));
    }

    #[test]
    fn find_active_session_with_id_checks_id_before_is_active() {
        let store = isolated_store();
        let listener =
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();

        let unrelated_stale = SessionInfo::generate("aaa-stale".into(), None, None, None, None);
        let stale_path = store.save(&unrelated_stale).unwrap();

        let target = SessionInfo::generate(
            "zzz-target".into(),
            Port::try_new(listener.local_addr().unwrap().port()),
            None,
            None,
            None,
        );
        store.save(&target).unwrap();

        let found = store
            .find_active_session_with_id(None, &target.session_id)
            .expect("target session should be found");
        assert_eq!(found.session_id, target.session_id);
        assert!(
            stale_path.exists(),
            "unrelated sessions must not be probed or deleted when searching by id"
        );
    }

    #[test]
    fn iter_sessions_ignores_a_temp_file_being_written() {
        let store = isolated_store();
        ensure_private_dir(&store.dir).unwrap();
        let path = store.dir.join("x.json.tmp.1.0");
        write_private_file(&path, r#"{"session_id":"#);

        assert_eq!(store.iter_sessions().count(), 0);
        assert!(
            path.exists(),
            "a temp file being written must not be deleted"
        );
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn iter_active_sessions_deletes_stale_sessions_and_keeps_live_ones() {
        let store = isolated_store();
        let listener =
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
        let live = SessionInfo::generate(
            "live".into(),
            Port::try_new(listener.local_addr().unwrap().port()),
            None,
            None,
            None,
        );
        let stale = SessionInfo::generate("stale".into(), None, None, None, None);
        let live_path = store.save(&live).unwrap();
        let stale_path = store.save(&stale).unwrap();

        let active: Vec<SessionId> = store
            .iter_active_sessions(None)
            .map(|session| session.session_id)
            .collect();
        assert_eq!(active, vec![live.session_id.clone()]);
        assert!(live_path.exists(), "a live session must survive the scan");
        assert!(
            !stale_path.exists(),
            "a session without a control port should be deleted"
        );

        store.delete(&live).unwrap();
    }

    /// Stores at different directories are fully isolated: a session saved
    /// in one store is invisible to another. This is the property that lets
    /// dependent crates' tests avoid touching the real per-user sessions dir.
    #[test]
    fn test_stores_are_isolated_by_directory() {
        let store_a = isolated_store();
        let store_b = isolated_store();

        let session = SessionInfo::generate(
            "isolated-session-id".into(),
            Port::try_new(12345),
            None,
            Some(RequestType::Launch),
            None,
        );
        store_a.save(&session).unwrap();

        assert!(
            store_a
                .iter_sessions()
                .any(|s| s.session_id == session.session_id),
            "session saved in store A must be visible in store A"
        );
        assert!(
            store_b
                .iter_sessions()
                .all(|s| s.session_id != session.session_id),
            "session saved in store A must not be visible in store B"
        );

        store_a.delete(&session).unwrap();
    }

    #[test]
    fn test_session_info_parent_session_id_default_none() {
        // generate() produces a root session with no parent linkage.
        let mut session = SessionInfo::generate(
            "child-session-id".into(),
            Port::try_new(12345),
            Some("test-scope".into()),
            Some(RequestType::Launch),
            None,
        );
        assert!(session.parent_session_id.is_none());

        // When None, `parent_session_id` is omitted from serialization via
        // `skip_serializing_if = "Option::is_none"`. Clear `command_line_args`
        // first: under `buck test` it carries the test name, which embeds the
        // substring "parent_session_id" and would otherwise defeat the
        // key-absence check below.
        session.command_line_args.clear();
        let json = serde_json::to_string(&session).unwrap();
        assert!(
            !json.contains("parent_session_id"),
            "None parent_session_id should be omitted from JSON: {json}"
        );

        // It round-trips back to None.
        let reparsed: SessionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(reparsed.parent_session_id, None);

        // Backward compatibility: session JSON written before this field
        // existed (no `parent_session_id` key) still deserializes, defaulting
        // to None via `#[serde(default)]`.
        let legacy_json = r#"{
            "session_id": "legacy",
            "pid": 1,
            "control_plane_port": null,
            "started_at": 0,
            "command_line_args": [],
            "current_working_directory": null,
            "scope_id": null
        }"#;
        let legacy: SessionInfo = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.parent_session_id, None);
    }

    #[test]
    fn test_session_info_with_parent_session_id() {
        let parent = SessionId::new("parent-session-id");
        let session = SessionInfo::generate(
            "child-session-id".into(),
            Port::try_new(12345),
            Some("test-scope".into()),
            Some(RequestType::Attach),
            None,
        )
        .with_parent_session_id(Some(parent.clone()));
        assert_eq!(session.parent_session_id, Some(parent.clone()));

        // Present parent_session_id round-trips through serialization.
        let json = serde_json::to_string(&session).unwrap();
        let reparsed: SessionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(reparsed.parent_session_id, Some(parent));
    }

    #[test]
    fn test_resolve_socket_addr_literals() {
        // IPv4 and IPv6 literals resolve without DNS, so this is deterministic.
        let v4 = resolve_socket_addr("127.0.0.1", 8080).unwrap();
        assert_eq!(v4, "127.0.0.1:8080".parse().unwrap());

        let v6 = resolve_socket_addr("::1", 8080).unwrap();
        assert_eq!(v6, "[::1]:8080".parse().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn iter_sessions_rejects_writable_dir_symlink_dir_and_writable_session_file() {
        use std::os::unix::fs::PermissionsExt;

        let store = isolated_store();
        let store_dir = store.dir.clone();

        let good = SessionInfo::generate("good-session".into(), None, None, None, None);
        let good_path = store.save(&good).unwrap();
        let bad = SessionInfo::generate("writable-session".into(), None, None, None, None);
        let bad_path = store.save(&bad).unwrap();

        // A group/world-writable session file must be skipped while private ones are read.
        fs::set_permissions(&bad_path, fs::Permissions::from_mode(0o666)).unwrap();
        let ids: Vec<SessionId> = store.iter_sessions().map(|s| s.session_id).collect();
        assert_eq!(ids, vec![good.session_id.clone()]);
        assert!(
            bad_path.exists(),
            "untrusted session file must be skipped rather than deleted"
        );

        // Restore file permissions, then make the store directory world-writable: all reads refused.
        fs::set_permissions(&bad_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&store_dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            store.iter_sessions().count(),
            0,
            "world-writable sessions directory must not be trusted"
        );
        fs::set_permissions(&store_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(good_path.exists());

        // A symlinked sessions directory must also be refused.
        let link_dir = store_dir.with_extension("link");
        let _ = fs::remove_file(&link_dir);
        std::os::unix::fs::symlink(&store_dir, &link_dir).unwrap();
        let link_count = SessionStore::at(&link_dir).iter_sessions().count();
        let _ = fs::remove_file(&link_dir);
        assert_eq!(
            link_count, 0,
            "symlinked sessions directory must not be trusted"
        );
    }
}
