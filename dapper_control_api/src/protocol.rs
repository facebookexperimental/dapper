// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use dapper_dap_protocol::data_types::FrameId;
use dapper_dap_protocol::data_types::SourceBreakpoint;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::data_types::VariablesReference;
use dapper_dap_protocol::enums::EvaluateContext;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_session::CapabilitiesResult;
use dapper_session::Expansion;
use dapper_session::NavigationResult;
use dapper_session::RawDapResult;
use dapper_session::ScopesResult;
use dapper_session::SetBreakpointsResult;
use dapper_session::SetExceptionBreakpointsResult;
use dapper_session::SetVariableResult;
use dapper_session::StackTraceResult;
use dapper_session::StatusResult;
use dapper_session::ThreadsResult;
use dapper_session::VariablesResult;
use dapper_session::observation::CallKind;
use dapper_session::observation::Labels;

use crate::CallGuard;
use crate::ControlPlaneResult;

#[async_trait::async_trait]
pub trait DapperControlPlane: Send + Sync {
    /// Allows the server to skip decoding caller metadata when nobody observes calls.
    fn observation_enabled(&self) -> bool {
        false
    }

    /// Scope a copy to this call before policy checks. `overridden` means the
    /// server accepted the override token, not just that the caller sent one.
    fn observe_call(
        &self,
        _kind: CallKind,
        _labels: Labels,
        _overridden: bool,
    ) -> Option<(Self, CallGuard)>
    where
        Self: Sized,
    {
        None
    }

    /// Evaluate an expression or command in the given DAP evaluate context
    /// (`Repl` for a debugger console command, `Watch` for the value alone).
    async fn eval_repl(
        &self,
        command: &str,
        frame_id: Option<FrameId>,
        context: EvaluateContext,
    ) -> anyhow::Result<String>;

    /// Request the server to shutdown
    async fn stop(&self) -> anyhow::Result<()>;

    /// List all available threads in the debugged process, expanding nested
    /// results as far as `expansion` and the proxy's config allow
    async fn threads(
        &self,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<ThreadsResult>>;

    /// Get stack trace for a specific thread, expanding nested results as far
    /// as `expansion` and the proxy's config allow
    async fn stack_trace(
        &self,
        thread_id: ThreadId,
        start_frame: Option<i64>,
        levels: Option<i64>,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<StackTraceResult>>;

    /// Get scopes for a specific stack frame, expanding the locals when
    /// `expansion` and the proxy's config allow
    async fn scopes(
        &self,
        frame_id: FrameId,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<ScopesResult>>;

    /// Get variables for a specific variables reference
    async fn variables(
        &self,
        variables_reference: VariablesReference,
    ) -> anyhow::Result<ControlPlaneResult<VariablesResult>>;

    /// Navigate debugger execution (step in/over/out/back, continue, reverse
    /// continue, or pause) for all threads or specified thread id.
    /// When `single_thread` is true, all other suspended threads are not resumed.
    /// Requires the adapter to advertise `supportsSingleThreadExecutionRequests`.
    async fn navigate(
        &self,
        navigation_type: dapper_session::NavigationType,
        thread_id: ThreadId,
        single_thread: Option<bool>,
    ) -> anyhow::Result<ControlPlaneResult<NavigationResult>>;

    /// Set a variable value in a specific variables reference
    async fn set_variable(
        &self,
        variables_reference: VariablesReference,
        name: &str,
        value: &str,
    ) -> anyhow::Result<ControlPlaneResult<SetVariableResult>>;

    /// Add breakpoints at specific lines in a source file
    ///
    /// Each SourceBreakpoint specifies a line and optional per-breakpoint condition/log_message.
    /// When clear_existing is false (default), new breakpoints are appended to existing ones
    /// When clear_existing is true, all existing breakpoints in the file are removed before adding new ones
    async fn set_breakpoints(
        &self,
        source_path: &str,
        clear_existing: bool,
        breakpoint_specs: &[SourceBreakpoint],
    ) -> anyhow::Result<ControlPlaneResult<SetBreakpointsResult>>;

    /// Set the active exception breakpoint filters at the debug adapter.
    ///
    /// `filters` is a list of adapter-advertised filter ids (e.g.
    /// "raised", "uncaught"). With `clear_existing=true`, the new set
    /// replaces the active filters verbatim. With `clear_existing=false`,
    /// the explicit list is merged with the currently-installed set;
    /// existing conditions on re-specified filters are preserved (since
    /// the v1 surface has no way to express conditions).
    ///
    /// Empty filters with `clear_existing=false` is a permissive no-op
    /// at the library boundary (returns the current installed state).
    /// Empty filters with `clear_existing=true` clears all filters.
    async fn set_exception_breakpoints(
        &self,
        filters: &[String],
        clear_existing: bool,
    ) -> anyhow::Result<ControlPlaneResult<SetExceptionBreakpointsResult>>;

    /// Send a DAP request to the debug adapter as given
    async fn send_dap_request(
        &self,
        command: RequestCommand,
        wait_for_event: bool,
        timeout_seconds: u64,
    ) -> anyhow::Result<RawDapResult>;

    /// Query the debug adapter's capabilities
    async fn capabilities(&self) -> anyhow::Result<ControlPlaneResult<CapabilitiesResult>>;

    /// Get session status and context (execution state, stop reason, breakpoints, etc.)
    async fn status(&self) -> anyhow::Result<ControlPlaneResult<StatusResult>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DapperControlPlaneClient;

    #[test]
    fn observation_is_opt_in() {
        let client = DapperControlPlaneClient::for_port(dapper_session::Port::try_new(1).unwrap());
        assert!(!client.observation_enabled());
        assert!(
            client
                .observe_call(CallKind::Status, Labels::Withheld, false)
                .is_none()
        );
    }
}
