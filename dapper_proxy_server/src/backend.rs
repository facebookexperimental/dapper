// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::path::Path;
use std::process::ExitStatus;
use std::process::Stdio;
use std::time::Duration;

use dapper_access::OverrideToken;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::transport::DuplexChannel;

/// Maximum bytes buffered for a single adapter stderr line before flushing a chunk.
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
/// Buffer capacity retained between stderr lines so a long chunk does not stay pinned.
const RETAINED_STDERR_LINE_CAPACITY: usize = 4 * 1024;

/// Owns the task waiting on a spawned adapter child process and aborts it on
/// drop so the `kill_on_drop` child is never orphaned when the proxy tears down.
pub(crate) struct AdapterHandle {
    handle: Option<JoinHandle<()>>,
}

impl AdapterHandle {
    pub(crate) fn new(handle: JoinHandle<()>) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    pub(crate) async fn wait_or_kill(
        mut self,
        timeout: Duration,
    ) -> Result<(), tokio::task::JoinError> {
        let Some(handle) = self.handle.as_mut() else {
            return Ok(());
        };
        match tokio::time::timeout(timeout, handle).await {
            Ok(result) => {
                self.handle = None;
                result
            }
            Err(_) => {
                tracing::warn!("Backend adapter did not exit within {timeout:?}; killing it");
                if let Some(handle) = self.handle.take() {
                    handle.abort();
                    let _ = handle.await;
                }
                Ok(())
            }
        }
    }
}

impl Drop for AdapterHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

pub struct Backend {
    pub(crate) duplex: DuplexChannel,
    pub(crate) handle: Option<AdapterHandle>,
    pub(crate) process_id: Option<u32>,
    pub(crate) exit_status: Option<oneshot::Receiver<ExitStatus>>,
    pub(crate) adapter: Option<String>,
}

impl Backend {
    /// The file name of the debug adapter this backend spawned (`lldb-dap`);
    /// `None` when it connected to an adapter that was already running.
    pub fn adapter(&self) -> Option<&str> {
        self.adapter.as_deref()
    }

    /// The pid of the debug adapter process this backend spawned; `None` when
    /// it connected to an adapter that was already running.
    pub fn process_id(&self) -> Option<u32> {
        self.process_id
    }

    /// The exit status of the debug adapter process this backend spawned, once
    /// it exits; `None` when it connected to an adapter that was already
    /// running, or when already taken.
    pub fn take_exit_status(&mut self) -> Option<oneshot::Receiver<ExitStatus>> {
        self.exit_status.take()
    }

    pub async fn from_tcp(host: &str, port: u16) -> anyhow::Result<Self> {
        tracing::debug!("Backend: connecting to TCP {}:{}", host, port);

        let duplex = DuplexChannel::from_tcp_client(host, port).await?;
        tracing::info!("Backend: connected to TCP {}:{}", host, port);

        Ok(Self {
            duplex,
            handle: None,
            process_id: None,
            exit_status: None,
            adapter: None,
        })
    }

    #[cfg(unix)]
    pub async fn from_uds(path: &Path) -> anyhow::Result<Self> {
        tracing::debug!("Backend: connecting to Unix socket {:?}", path);

        let duplex = DuplexChannel::from_uds_client(path).await?;
        tracing::info!("Backend: connected to Unix socket {:?}", path);

        Ok(Self {
            duplex,
            handle: None,
            process_id: None,
            exit_status: None,
            adapter: None,
        })
    }

    pub async fn from_process(
        program: &str,
        args: &[String],
        new_session: bool,
    ) -> anyhow::Result<Self> {
        tracing::debug!("Backend: starting {} {:?}", program, args);

        let mut process = adapter_command(program, args, new_session).spawn()?;
        let process_id = process.id();
        tracing::info!("Backend: started {:?}", process_id.unwrap_or_default());

        let stdin = process
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("Failed to take stdin"))?;
        let stdout = process
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("Failed to take stdout"))?;
        let stderr = process
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("Failed to take stderr"))?;

        let duplex = DuplexChannel::from_streams(Box::new(stdin), Box::new(stdout));

        tokio::spawn(async move {
            if let Err(e) =
                relay_lines(stderr, |line| tracing::warn!("Backend stderr: {line}")).await
            {
                tracing::warn!("Failed to read backend stderr: {e}");
            }
        });
        let (exit_status_tx, exit_status_rx) = oneshot::channel();
        let handle = tokio::spawn(async move {
            let result = process.wait().await;
            if let Ok(status) = &result {
                let _ = exit_status_tx.send(*status);
            }
            match result {
                Ok(status) if status.success() => {
                    tracing::info!("Backend process exited successfully");
                }
                Ok(status) => {
                    tracing::error!("Backend process exited unsuccessfully ({status})");
                }
                Err(e) => {
                    tracing::error!("Failed to wait for the backend process: {e}");
                    if let Err(e) = process.kill().await {
                        tracing::error!("Failed to kill backend process: {e}");
                    }
                }
            }
        });

        Ok(Self {
            duplex,
            handle: Some(AdapterHandle::new(handle)),
            process_id,
            exit_status: Some(exit_status_rx),
            adapter: Path::new(program)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
        })
    }
}

async fn relay_lines(
    reader: impl AsyncRead + Unpin,
    mut on_line: impl FnMut(&str),
) -> std::io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    while (&mut reader)
        .take(MAX_STDERR_LINE_BYTES as u64)
        .read_until(b'\n', &mut line)
        .await?
        > 0
    {
        on_line(String::from_utf8_lossy(&line).trim_end());
        line.clear();
        line.shrink_to(RETAINED_STDERR_LINE_CAPACITY);
    }
    Ok(())
}

/// The command that starts a debug adapter, with its stdio piped to dapper.
fn adapter_command(program: &str, args: &[String], new_session: bool) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The debuggee inherits the adapter's environment, where a caller allowed
    // to read the program's values could find the session's override token.
    cmd.env_remove(OverrideToken::ENV_VAR);

    // Start the debug adapter in a new session so that neither it nor its
    // descendants (the debuggee) can steal the terminal's foreground
    // process group via tcsetpgrp(). Without this, the debuggee becomes
    // the foreground group and Ctrl+C never reaches dapper.
    //
    // Only enabled for `from-config` mode (where the proxy is launched by
    // another tool). In direct `process` mode users may rely on the
    // debug adapter sharing the terminal session.
    //
    // SAFETY: pre_exec runs between fork() and exec(), where only
    // async-signal-safe functions may be called (See
    // https://doc.rust-lang.org/std/os/unix/process/trait.CommandExt.html#tymethod.pre_exec).
    // Rust marks it unsafe because the compiler can't verify that the closure
    // only calls async-signal-safe functions, libc::setsid() is on the
    // POSIX async-signal-safe list (See
    // https://man7.org/linux/man-pages/man7/signal-safety.7.html)
    #[cfg(unix)]
    if new_session {
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn relay_lines_continues_past_invalid_utf8() {
        let mut lines = Vec::new();
        relay_lines(&b"bad \xff byte\nnext\n"[..], |line| {
            lines.push(line.to_owned())
        })
        .await
        .unwrap();

        assert_eq!(lines, ["bad \u{fffd} byte", "next"]);
    }

    #[tokio::test]
    async fn relay_lines_caps_newline_free_stderr_chunks() {
        let payload = vec![b'a'; MAX_STDERR_LINE_BYTES * 2 + 17];
        let mut lengths = Vec::new();
        relay_lines(payload.as_slice(), |line| lengths.push(line.len()))
            .await
            .unwrap();

        assert_eq!(
            lengths,
            [MAX_STDERR_LINE_BYTES, MAX_STDERR_LINE_BYTES, 17],
            "newline-free stderr must be split into bounded chunks"
        );
    }

    #[cfg(unix)]
    async fn wait_until_process_exits(pid: u32, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // SAFETY: kill(pid, 0) only probes process existence without delivering a signal.
            if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_backend_kills_spawned_adapter_process() {
        let backend =
            Backend::from_process("sh", &["-c".to_owned(), "exec sleep 60".to_owned()], false)
                .await
                .unwrap();
        let pid = backend.process_id().expect("spawned adapter has a pid");
        // SAFETY: kill(pid, 0) only probes process existence without delivering a signal.
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);

        drop(backend);

        assert!(
            wait_until_process_exits(pid, Duration::from_secs(5)).await,
            "dropping Backend must kill the spawned adapter process (pid {pid})"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wait_or_kill_kills_stubborn_adapter_after_timeout() {
        let mut backend =
            Backend::from_process("sh", &["-c".to_owned(), "exec sleep 60".to_owned()], false)
                .await
                .unwrap();
        let pid = backend.process_id().expect("spawned adapter has a pid");
        let handle = backend.handle.take().expect("spawned adapter has a handle");

        handle
            .wait_or_kill(Duration::from_millis(50))
            .await
            .expect("wait_or_kill should not panic");

        assert!(
            wait_until_process_exits(pid, Duration::from_secs(5)).await,
            "wait_or_kill must kill an adapter that outlives the grace period (pid {pid})"
        );
    }

    #[test]
    fn an_adapter_never_inherits_the_override_token() {
        let command = adapter_command("lldb-dap", &[], false);
        assert!(
            command
                .as_std()
                .get_envs()
                .any(|(key, value)| key == OverrideToken::ENV_VAR && value.is_none()),
            "the program being debugged could read the token from its environment"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn from_process_reports_the_pid_of_the_adapter_it_spawned() {
        let backend = Backend::from_process("cat", &[], false).await.unwrap();

        let pid = backend.process_id().expect("a spawned adapter has a pid");
        let comm = tokio::fs::read_to_string(format!("/proc/{pid}/comm"))
            .await
            .unwrap();
        assert_eq!(
            comm.trim_end(),
            "cat",
            "the pid should name the spawned adapter"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn from_process_names_the_adapter_by_its_file_name() {
        let backend =
            Backend::from_process("/bin/sh", &["-c".to_owned(), "exit 0".to_owned()], false)
                .await
                .unwrap();

        assert_eq!(
            backend.adapter(),
            Some("sh"),
            "the adapter is named by its file name, not its full path"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn from_process_reports_how_the_adapter_exited() {
        let mut backend =
            Backend::from_process("sh", &["-c".to_owned(), "exit 3".to_owned()], false)
                .await
                .unwrap();

        let status = backend
            .take_exit_status()
            .expect("a spawned adapter reports its exit")
            .await
            .unwrap();
        assert_eq!(status.code(), Some(3));
    }

    #[tokio::test]
    async fn a_backend_that_connects_to_a_running_adapter_has_no_pid_or_exit_status() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let mut backend = Backend::from_tcp("127.0.0.1", port).await.unwrap();

        assert_eq!(backend.process_id(), None);
        assert!(backend.take_exit_status().is_none());
        assert_eq!(
            backend.adapter(),
            None,
            "a running adapter reached over TCP has no command to name it by"
        );
    }
}
