// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! End-to-end coverage for how a headless proxy handles the debug adapter
//! process it spawns, using `fake_dap_adapter` as the adapter.

use std::time::Duration;

use anyhow::Context;
use dapper_dap_protocol::protocol::MAX_DAP_MESSAGE_SIZE;
use dapper_e2e_support::ProgressEvent;
use dapper_e2e_support::generate_test_scope_id;
use dapper_e2e_support::parse_progress_event;
use dapper_e2e_support::run_debug_command;
use dapper_e2e_support::spawn_proxy_from_config;
use dapper_session::config::DebugRequest;
use dapper_session::config::DebugSessionConfig;
use dapper_session::config::SpawnConfig;
use dapper_session::config::StdioSpawnConfig;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::process::Child;

const EVENTS_TIMEOUT: Duration = Duration::from_secs(60);

fn adapter_path() -> anyhow::Result<String> {
    std::env::var("DAPPER_TEST_ADAPTER_EXECUTABLE")
        .context("DAPPER_TEST_ADAPTER_EXECUTABLE must name the DAP adapter")
}

fn headless_config(spawn_config: SpawnConfig) -> anyhow::Result<DebugSessionConfig> {
    Ok(DebugSessionConfig::builder()
        .spawn_config(spawn_config)
        .debug_request(DebugRequest::Launch(serde_json::from_value(json!({}))?))
        .install_default_exception_breakpoints(false)
        .build())
}

async fn events_until_ready(proxy: &mut Child) -> anyhow::Result<Vec<ProgressEvent>> {
    let stdout = proxy.stdout.take().context("proxy has no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut events = Vec::new();
    tokio::time::timeout(EVENTS_TIMEOUT, async {
        while let Some(line) = lines.next_line().await? {
            let Some(event) = parse_progress_event(&line) else {
                continue;
            };
            let ready = matches!(event, ProgressEvent::SessionReady { .. });
            events.push(event);
            if ready {
                return Ok(());
            }
        }
        anyhow::bail!("proxy stdout closed before SESSION_READY")
    })
    .await
    .context("timed out waiting for SESSION_READY")??;
    Ok(events)
}

#[tokio::test]
async fn headless_session_reports_the_adapter_pid_first() -> anyhow::Result<()> {
    let scope_id = generate_test_scope_id("headless-adapter-pid");
    let config = headless_config(SpawnConfig::Stdio(StdioSpawnConfig {
        cmd: adapter_path()?,
        args: vec![],
        new_session: true,
    }))?;
    let (mut proxy, _config_file, _adapter_log) =
        spawn_proxy_from_config(&config, &scope_id).await?;

    let events = events_until_ready(&mut proxy).await?;

    let Some(ProgressEvent::AdapterStarted { pid, .. }) = events.first() else {
        anyhow::bail!("ADAPTER_STARTED should be the first event, got {events:?}");
    };
    if cfg!(target_os = "linux") {
        assert_eq!(
            tokio::fs::canonicalize(format!("/proc/{pid}/exe")).await?,
            tokio::fs::canonicalize(adapter_path()?).await?,
            "the pid should be the adapter the proxy spawned"
        );
    }

    proxy.kill().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn headless_session_reports_an_adapter_that_exits_during_the_handshake() -> anyhow::Result<()>
{
    let scope_id = generate_test_scope_id("headless-adapter-exit");
    let config = headless_config(SpawnConfig::Stdio(StdioSpawnConfig {
        cmd: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "read -r _; exit 3".to_owned()],
        new_session: true,
    }))?;
    let (mut proxy, _config_file, _adapter_log) =
        spawn_proxy_from_config(&config, &scope_id).await?;

    let stdout = proxy.stdout.take().context("proxy has no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut events = Vec::new();
    tokio::time::timeout(EVENTS_TIMEOUT, async {
        while let Some(line) = lines.next_line().await? {
            events.extend(parse_progress_event(&line));
        }
        anyhow::Ok(())
    })
    .await
    .context("timed out waiting for the proxy to exit")??;
    let status = proxy.wait().await?;

    let [
        ..,
        failed,
        ProgressEvent::AdapterExited {
            exit_code, signal, ..
        },
    ] = events.as_slice()
    else {
        anyhow::bail!("ADAPTER_EXITED should be the last event, got {events:?}");
    };
    assert_eq!(
        serde_json::to_value(failed)?["status"],
        "failed",
        "got {events:?}"
    );
    assert_eq!((*exit_code, *signal), (Some(3), None), "got {events:?}");
    assert_eq!(status.code(), Some(1), "a failed handshake should exit 1");
    Ok(())
}

#[tokio::test]
async fn a_disconnect_gets_the_response_the_adapter_sends_after_terminated() -> anyhow::Result<()> {
    let scope_id = generate_test_scope_id("headless-disconnect-response");
    let config = headless_config(SpawnConfig::Stdio(StdioSpawnConfig {
        cmd: adapter_path()?,
        args: vec![
            "--disconnect-response-delay-ms".to_owned(),
            "500".to_owned(),
        ],
        new_session: true,
    }))?;
    let (mut proxy, _config_file, _adapter_log) =
        spawn_proxy_from_config(&config, &scope_id).await?;
    let events = events_until_ready(&mut proxy).await?;
    let control_port = events
        .iter()
        .find_map(|event| match event {
            ProgressEvent::DapperReady { control_port, .. } => Some(control_port.get()),
            _ => None,
        })
        .with_context(|| format!("DAPPER_READY should precede SESSION_READY, got {events:?}"))?;

    let disconnect = run_debug_command(
        Some(scope_id),
        &[
            "--control-port",
            &control_port.to_string(),
            "dap",
            "disconnect",
        ],
    )
    .await?;

    assert!(
        disconnect.success,
        "the disconnect should get the response the adapter sends after `terminated`, stderr: {}",
        disconnect.stderr
    );
    let status = tokio::time::timeout(EVENTS_TIMEOUT, proxy.wait())
        .await
        .context("the proxy should exit once the adapter has")??;
    assert!(
        status.success(),
        "the proxy should exit cleanly, got {status:?}"
    );
    Ok(())
}

#[tokio::test]
async fn an_oversized_response_fails_its_request_and_the_session_goes_on() -> anyhow::Result<()> {
    let scope_id = generate_test_scope_id("headless-oversized-response");
    let config = headless_config(SpawnConfig::Stdio(StdioSpawnConfig {
        cmd: adapter_path()?,
        args: vec![
            "--evaluate-result-bytes".to_owned(),
            (MAX_DAP_MESSAGE_SIZE + 1).to_string(),
        ],
        new_session: true,
    }))?;
    let (mut proxy, _config_file, _adapter_log) =
        spawn_proxy_from_config(&config, &scope_id).await?;
    let events = events_until_ready(&mut proxy).await?;
    let control_port = events
        .iter()
        .find_map(|event| match event {
            ProgressEvent::DapperReady { control_port, .. } => Some(control_port.to_string()),
            _ => None,
        })
        .with_context(|| format!("DAPPER_READY should precede SESSION_READY, got {events:?}"))?;

    let eval = run_debug_command(
        Some(scope_id.clone()),
        &[
            "--control-port",
            &control_port,
            "eval",
            "image dump objfile",
        ],
    )
    .await?;
    let threads = run_debug_command(
        Some(scope_id),
        &["--control-port", &control_port, "threads"],
    )
    .await?;

    assert!(
        !eval.success && eval.stderr.contains("so dapper dropped it"),
        "the eval should fail saying its response was too large, stderr: {}",
        eval.stderr
    );
    assert!(
        threads.success,
        "the session should go on after the dropped response, stderr: {}",
        threads.stderr
    );
    proxy.kill().await?;
    Ok(())
}
