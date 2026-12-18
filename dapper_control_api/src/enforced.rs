// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::sync::Arc;

use dapper_access::NotPermitted;
use dapper_access::Operation;
use dapper_access::Policy;
use dapper_access::operation_names;
use dapper_access::operations_needed_by;
use dapper_dap_protocol::data_types::Breakpoint;
use dapper_dap_protocol::data_types::FrameId;
use dapper_dap_protocol::data_types::Module;
use dapper_dap_protocol::data_types::Scope;
use dapper_dap_protocol::data_types::Source;
use dapper_dap_protocol::data_types::SourceBreakpoint;
use dapper_dap_protocol::data_types::StackFrame;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::data_types::VariablesReference;
use dapper_dap_protocol::enums::EvaluateContext;
use dapper_dap_protocol::events::EventKind;
use dapper_dap_protocol::events::ExitedEventBody;
use dapper_dap_protocol::events::StoppedEventBody;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_dap_protocol::responses::ResponseBody;
use dapper_dap_protocol::responses::UnknownResponseBody;
use dapper_session::BreakpointInfo;
use dapper_session::BufferedOutput;
use dapper_session::CapabilitiesResult;
use dapper_session::ExecutionStateSummary;
use dapper_session::Expansion;
use dapper_session::NavigateResult;
use dapper_session::NavigationResult;
use dapper_session::NavigationType;
use dapper_session::RawDapResult;
use dapper_session::ResponseContext;
use dapper_session::ScopesResult;
use dapper_session::SessionInfo;
use dapper_session::SetBreakpointsResult;
use dapper_session::SetExceptionBreakpointsResult;
use dapper_session::SetVariableResult;
use dapper_session::StackTraceResult;
use dapper_session::StatusResult;
use dapper_session::ThreadsResult;
use dapper_session::VariablesResult;
use dapper_session::VersionedExecutionStateSummary;
use dapper_session::WaitedEvent;
use dapper_tracing::events::TelemetryEvent;
use enumset::EnumSet;
use serde_json::Value;

use crate::ControlPlaneResult;
use crate::DapperControlPlane;

/// A control plane that refuses the calls `policy` does not allow before they
/// reach `inner`, and keeps the program's values out of what it answers when
/// `policy` does not allow `read_values`.
pub(crate) struct Enforced<T> {
    pub(crate) inner: Arc<T>,
    pub(crate) policy: Policy,
    /// The call carried the session's override token: `policy` is reported
    /// but not enforced.
    pub(crate) overridden: bool,
}

impl<T> Enforced<T> {
    fn check(&self, call: &str, needed: impl Into<EnumSet<Operation>>) -> Result<(), NotPermitted> {
        let checked = self.policy.check(call, needed.into());
        if self.overridden {
            let missing = checked
                .err()
                .map_or(EnumSet::empty(), |refusal| refusal.missing);
            tracing::info!(
                dapper_event = %TelemetryEvent::ControlPlaneCallOverridden,
                call,
                missing = %operation_names(&missing),
                "`{call}` carried the override token, so the access policy does not apply to it"
            );
            return Ok(());
        }
        checked.inspect_err(|refusal| {
            tracing::warn!(
                dapper_event = %TelemetryEvent::ControlPlaneCallRefused,
                call,
                missing = %operation_names(&refusal.missing),
                "{refusal}"
            );
        })
    }

    /// `value`, or what `strip` leaves of it when the policy withholds the
    /// program's values.
    fn shown<V>(&self, value: V, strip: impl FnOnce(V) -> V) -> V {
        if self.overridden || self.policy.allowed().contains(Operation::ReadValues) {
            value
        } else {
            strip(value)
        }
    }
}

fn without_locals(expansion: Expansion) -> Expansion {
    Expansion {
        locals: false,
        ..expansion
    }
}

/// `result` without the program's values: `strip` takes them out of the
/// result itself, [`context_without_values`] out of its context.
fn result_without_values<R>(
    ControlPlaneResult { result, context }: ControlPlaneResult<R>,
    strip: impl FnOnce(R) -> R,
) -> ControlPlaneResult<R> {
    ControlPlaneResult {
        result: strip(result),
        context: context.map(context_without_values),
    }
}

/// `session` without `debugger_args` or `command_line_args`, which may carry
/// debuggee environment secrets and launch arguments.
fn session_without_values(session: SessionInfo) -> SessionInfo {
    let SessionInfo {
        session_id,
        pid,
        control_plane_port,
        started_at,
        command_line_args: _,
        current_working_directory,
        scope_id,
        request_type,
        session_type,
        program_path,
        debuggee_process_id,
        debugger_args: _,
        parent_session_id,
    } = session;
    SessionInfo {
        session_id,
        pid,
        control_plane_port,
        started_at,
        command_line_args: Vec::new(),
        current_working_directory,
        scope_id,
        request_type,
        session_type,
        program_path,
        debuggee_process_id,
        debugger_args: None,
        parent_session_id,
    }
}

fn breakpoint_without_values(breakpoint: BreakpointInfo) -> BreakpointInfo {
    let BreakpointInfo {
        line,
        verified,
        id,
        column,
        condition,
        hit_condition,
        log_message,
        mode,
        message: _,
        requested,
        adapter_source: _,
        extra: _,
    } = breakpoint;
    BreakpointInfo {
        line,
        verified,
        id,
        column,
        condition,
        hit_condition,
        log_message,
        mode,
        message: None,
        requested,
        adapter_source: None,
        extra: Default::default(),
    }
}

fn source_without_values(source: Source) -> Source {
    let Source {
        name,
        path,
        source_reference,
        presentation_hint,
        origin,
        sources,
        adapter_data: _,
        checksums,
        extra: _,
    } = source;
    Source {
        name,
        path,
        source_reference,
        presentation_hint,
        origin,
        sources: sources.map(|nested| nested.into_iter().map(source_without_values).collect()),
        adapter_data: None,
        checksums,
        extra: Default::default(),
    }
}

fn scope_without_values(mut scope: Scope) -> Scope {
    scope.source = scope.source.map(source_without_values);
    scope.extra.clear();
    scope
}

fn stack_frame_without_values(mut frame: StackFrame) -> StackFrame {
    frame.source = frame.source.map(source_without_values);
    frame.extra.clear();
    frame
}

fn scopes_without_values(scopes_result: ScopesResult) -> ScopesResult {
    let ScopesResult {
        scopes,
        locals: _,
        locals_reference: _,
        frame_id,
        extra: _,
    } = scopes_result;
    ScopesResult {
        scopes: scopes.into_iter().map(scope_without_values).collect(),
        locals: None,
        locals_reference: None,
        frame_id,
        extra: Default::default(),
    }
}

fn stack_trace_without_values(stack_trace: StackTraceResult) -> StackTraceResult {
    let StackTraceResult {
        stack_frames,
        start_frame,
        has_more_frames,
        scopes,
        thread_id,
        extra: _,
    } = stack_trace;
    StackTraceResult {
        stack_frames: stack_frames
            .into_iter()
            .map(stack_frame_without_values)
            .collect(),
        start_frame,
        has_more_frames,
        scopes: scopes.map(scopes_without_values),
        thread_id,
        extra: Default::default(),
    }
}

fn threads_without_values(threads_result: ThreadsResult) -> ThreadsResult {
    let ThreadsResult {
        threads,
        stack_trace,
        extra: _,
    } = threads_result;
    ThreadsResult {
        threads,
        stack_trace: stack_trace.map(stack_trace_without_values),
        extra: Default::default(),
    }
}

fn set_breakpoints_without_values(result: SetBreakpointsResult) -> SetBreakpointsResult {
    let SetBreakpointsResult {
        breakpoints,
        source_path,
        new_count,
        existing_count,
        extra: _,
    } = result;
    SetBreakpointsResult {
        breakpoints: breakpoints
            .into_iter()
            .map(breakpoint_without_values)
            .collect(),
        source_path,
        new_count,
        existing_count,
        extra: Default::default(),
    }
}

fn set_exception_breakpoints_without_values(
    result: SetExceptionBreakpointsResult,
) -> SetExceptionBreakpointsResult {
    let SetExceptionBreakpointsResult {
        installed,
        new_count,
        existing_count,
        extra: _,
    } = result;
    SetExceptionBreakpointsResult {
        installed,
        new_count,
        existing_count,
        extra: Default::default(),
    }
}

fn capabilities_without_values(
    CapabilitiesResult(capabilities): CapabilitiesResult,
) -> CapabilitiesResult {
    CapabilitiesResult(capabilities.map(|mut caps| {
        caps.extra.clear();
        caps
    }))
}

fn status_without_values(result: StatusResult) -> StatusResult {
    let StatusResult { access, extra: _ } = result;
    StatusResult {
        access,
        extra: Default::default(),
    }
}

/// `context` without what the program printed, what the adapter said about
/// why it stopped, which may quote its data, launch arguments or environment
/// secrets in session metadata, and fields this dapper does not know, which
/// could hold anything.
fn context_without_values(context: ResponseContext) -> ResponseContext {
    let ResponseContext {
        session,
        other_sessions,
        execution_state,
        breakpoints,
        installed_exception_filters,
        output: _,
        output_history_file: _,
        extra: _,
    } = context;
    ResponseContext {
        session: session.map(session_without_values),
        other_sessions: other_sessions
            .into_iter()
            .map(session_without_values)
            .collect(),
        execution_state: execution_state.map(
            |VersionedExecutionStateSummary { version, state }| VersionedExecutionStateSummary {
                version,
                state: state_without_values(state),
            },
        ),
        breakpoints: breakpoints
            .into_iter()
            .map(|(path, bps)| {
                (
                    path,
                    bps.into_iter().map(breakpoint_without_values).collect(),
                )
            })
            .collect(),
        installed_exception_filters,
        output: BufferedOutput::default(),
        output_history_file: None,
        extra: Default::default(),
    }
}

fn state_without_values(state: ExecutionStateSummary) -> ExecutionStateSummary {
    let ExecutionStateSummary {
        status,
        thread_id,
        stop_reason,
        description: _,
        additional_information: _,
    } = state;
    ExecutionStateSummary {
        status,
        thread_id,
        stop_reason,
        description: None,
        additional_information: None,
    }
}

/// `stop` without the adapter's description of it, which may quote the
/// program's data (an exception's message, say).
fn stop_without_values(stop: StoppedEventBody) -> StoppedEventBody {
    let StoppedEventBody {
        reason,
        description: _,
        thread_id,
        preserve_focus_hint,
        text: _,
        all_threads_stopped,
        hit_breakpoint_ids,
        extra: _,
    } = stop;
    StoppedEventBody {
        reason,
        description: None,
        thread_id,
        preserve_focus_hint,
        text: None,
        all_threads_stopped,
        hit_breakpoint_ids,
        extra: Default::default(),
    }
}

/// `exited` with nothing but its exit code.
fn exit_without_values(
    ExitedEventBody {
        exit_code,
        extra: _,
    }: ExitedEventBody,
) -> ExitedEventBody {
    ExitedEventBody {
        exit_code,
        extra: Default::default(),
    }
}

fn navigation_without_values(navigation: NavigationResult) -> NavigationResult {
    let NavigationResult {
        result,
        navigation_type,
        extra: _,
    } = navigation;
    let result = match result {
        NavigateResult::Stopped(stop) => NavigateResult::Stopped(stop_without_values(stop)),
        NavigateResult::Exited(exited) => NavigateResult::Exited(exit_without_values(exited)),
        NavigateResult::Unknown(_) => NavigateResult::Unknown(Value::Null),
        result @ (NavigateResult::CommandExecuted
        | NavigateResult::Terminated
        | NavigateResult::TimedOut { .. }) => result,
    };
    NavigationResult {
        result,
        navigation_type,
        extra: Default::default(),
    }
}

fn dap_breakpoint_without_values(mut breakpoint: Breakpoint) -> Breakpoint {
    breakpoint.message = None;
    breakpoint.source = breakpoint.source.map(source_without_values);
    breakpoint.extra.clear();
    breakpoint
}

fn breakpoints_without_values(breakpoints: Vec<Breakpoint>) -> Vec<Breakpoint> {
    breakpoints
        .into_iter()
        .map(dap_breakpoint_without_values)
        .collect()
}

fn module_without_values(mut module: Module) -> Module {
    module.extra.clear();
    module
}

fn response_body_without_values(body: ResponseBody) -> ResponseBody {
    match body {
        unit @ (ResponseBody::Cancel
        | ResponseBody::ConfigurationDone
        | ResponseBody::Launch
        | ResponseBody::Attach
        | ResponseBody::Restart
        | ResponseBody::Disconnect
        | ResponseBody::Terminate
        | ResponseBody::Next
        | ResponseBody::StepIn
        | ResponseBody::StepOut
        | ResponseBody::StepBack
        | ResponseBody::ReverseContinue
        | ResponseBody::RestartFrame
        | ResponseBody::Goto
        | ResponseBody::Pause
        | ResponseBody::TerminateThreads
        | ResponseBody::StartDebugging) => unit,
        ResponseBody::Threads(mut body) => {
            body.extra.clear();
            ResponseBody::Threads(body)
        }
        ResponseBody::StackTrace(mut body) => {
            body.stack_frames = body
                .stack_frames
                .into_iter()
                .map(stack_frame_without_values)
                .collect();
            body.extra.clear();
            ResponseBody::StackTrace(body)
        }
        ResponseBody::Scopes(mut body) => {
            body.scopes = body.scopes.into_iter().map(scope_without_values).collect();
            body.extra.clear();
            ResponseBody::Scopes(body)
        }
        ResponseBody::SetBreakpoints(mut body) => {
            body.breakpoints = breakpoints_without_values(body.breakpoints);
            body.extra.clear();
            ResponseBody::SetBreakpoints(body)
        }
        ResponseBody::SetFunctionBreakpoints(mut body) => {
            body.breakpoints = breakpoints_without_values(body.breakpoints);
            body.extra.clear();
            ResponseBody::SetFunctionBreakpoints(body)
        }
        ResponseBody::SetExceptionBreakpoints(body) => {
            ResponseBody::SetExceptionBreakpoints(body.map(|mut body| {
                body.breakpoints = body.breakpoints.map(breakpoints_without_values);
                body.extra.clear();
                body
            }))
        }
        ResponseBody::SetDataBreakpoints(mut body) => {
            body.breakpoints = breakpoints_without_values(body.breakpoints);
            body.extra.clear();
            ResponseBody::SetDataBreakpoints(body)
        }
        ResponseBody::SetInstructionBreakpoints(mut body) => {
            body.breakpoints = breakpoints_without_values(body.breakpoints);
            body.extra.clear();
            ResponseBody::SetInstructionBreakpoints(body)
        }
        ResponseBody::DataBreakpointInfo(mut body) => {
            body.extra.clear();
            ResponseBody::DataBreakpointInfo(body)
        }
        ResponseBody::Continue(mut body) => {
            body.extra.clear();
            ResponseBody::Continue(body)
        }
        ResponseBody::Source(mut body) => {
            body.extra.clear();
            ResponseBody::Source(body)
        }
        ResponseBody::Modules(mut body) => {
            body.modules = body
                .modules
                .into_iter()
                .map(module_without_values)
                .collect();
            body.extra.clear();
            ResponseBody::Modules(body)
        }
        ResponseBody::LoadedSources(mut body) => {
            body.sources = body
                .sources
                .into_iter()
                .map(source_without_values)
                .collect();
            body.extra.clear();
            ResponseBody::LoadedSources(body)
        }
        ResponseBody::Locations(body) => ResponseBody::Locations(body.map(|mut body| {
            body.source = source_without_values(body.source);
            body.extra.clear();
            body
        })),
        ResponseBody::BreakpointLocations(mut body) => {
            body.extra.clear();
            ResponseBody::BreakpointLocations(body)
        }
        ResponseBody::StepInTargets(mut body) => {
            body.extra.clear();
            ResponseBody::StepInTargets(body)
        }
        ResponseBody::GotoTargets(mut body) => {
            body.extra.clear();
            ResponseBody::GotoTargets(body)
        }
        ResponseBody::WriteMemory(body) => ResponseBody::WriteMemory(body.map(|mut body| {
            body.extra.clear();
            body
        })),
        ResponseBody::Unknown(UnknownResponseBody {
            command,
            body: _,
            extra: _,
        }) => ResponseBody::Unknown(UnknownResponseBody {
            command,
            body: None,
            extra: Default::default(),
        }),
        redacted @ (ResponseBody::Initialize(_)
        | ResponseBody::Variables(_)
        | ResponseBody::Evaluate(_)
        | ResponseBody::SetVariable(_)
        | ResponseBody::SetExpression(_)
        | ResponseBody::Completions(_)
        | ResponseBody::ExceptionInfo(_)
        | ResponseBody::ReadMemory(_)
        | ResponseBody::Disassemble(_)
        | ResponseBody::RunInTerminal(_)) => ResponseBody::Unknown(UnknownResponseBody {
            command: redacted.as_ref().to_owned(),
            body: None,
            extra: Default::default(),
        }),
    }
}

/// `raw` without the program's data in its response body or waited-for event,
/// stripping unvetted adapter fields and redacting value-bearing or unparsed
/// payloads.
fn raw_without_values(raw: RawDapResult) -> RawDapResult {
    let RawDapResult {
        body,
        event,
        extra: _,
    } = raw;
    RawDapResult {
        body: response_body_without_values(body),
        event: event.map(waited_event_without_values),
        extra: Default::default(),
    }
}

/// `event` without the program's data: a stop without its description, an
/// exit with only its code, a termination without the adapter's restart data.
/// A raw request waits only for those, so any other event is dropped rather
/// than vetted.
fn waited_event_without_values(event: WaitedEvent) -> WaitedEvent {
    match event {
        WaitedEvent::Received(EventKind::Stopped(stop)) => {
            WaitedEvent::Received(EventKind::Stopped(stop_without_values(stop)))
        }
        WaitedEvent::Received(EventKind::Exited(exited)) => {
            WaitedEvent::Received(EventKind::Exited(exit_without_values(exited)))
        }
        WaitedEvent::Received(EventKind::Terminated(_)) => {
            WaitedEvent::Received(EventKind::Terminated(None))
        }
        timed_out @ WaitedEvent::TimedOut { .. } => timed_out,
        WaitedEvent::Received(_) | WaitedEvent::Unknown(_) => WaitedEvent::Unknown(Value::Null),
    }
}

#[async_trait::async_trait]
impl<T> DapperControlPlane for Enforced<T>
where
    T: DapperControlPlane,
{
    async fn eval_repl(
        &self,
        command: &str,
        frame_id: Option<FrameId>,
        context: EvaluateContext,
    ) -> anyhow::Result<String> {
        self.check("eval_repl", Operation::Evaluate)?;
        self.inner.eval_repl(command, frame_id, context).await
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.check("stop", Operation::Stop)?;
        self.inner.stop().await
    }

    async fn threads(
        &self,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<ThreadsResult>> {
        self.check("threads", Operation::Inspect)?;
        let result = self
            .inner
            .threads(self.shown(expansion, without_locals))
            .await?;
        Ok(self.shown(result, |result| {
            result_without_values(result, threads_without_values)
        }))
    }

    async fn stack_trace(
        &self,
        thread_id: ThreadId,
        start_frame: Option<i64>,
        levels: Option<i64>,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<StackTraceResult>> {
        self.check("stack_trace", Operation::Inspect)?;
        let result = self
            .inner
            .stack_trace(
                thread_id,
                start_frame,
                levels,
                self.shown(expansion, without_locals),
            )
            .await?;
        Ok(self.shown(result, |result| {
            result_without_values(result, stack_trace_without_values)
        }))
    }

    async fn scopes(
        &self,
        frame_id: FrameId,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<ScopesResult>> {
        self.check("scopes", Operation::Inspect)?;
        let result = self
            .inner
            .scopes(frame_id, self.shown(expansion, without_locals))
            .await?;
        Ok(self.shown(result, |result| {
            result_without_values(result, scopes_without_values)
        }))
    }

    async fn variables(
        &self,
        variables_reference: VariablesReference,
    ) -> anyhow::Result<ControlPlaneResult<VariablesResult>> {
        self.check("variables", Operation::ReadValues)?;
        self.inner.variables(variables_reference).await
    }

    async fn navigate(
        &self,
        navigation_type: NavigationType,
        thread_id: ThreadId,
        single_thread: Option<bool>,
    ) -> anyhow::Result<ControlPlaneResult<NavigationResult>> {
        self.check("navigate", Operation::Navigate)?;
        let result = self
            .inner
            .navigate(navigation_type, thread_id, single_thread)
            .await?;
        Ok(self.shown(result, |result| {
            result_without_values(result, navigation_without_values)
        }))
    }

    async fn set_variable(
        &self,
        variables_reference: VariablesReference,
        name: &str,
        value: &str,
    ) -> anyhow::Result<ControlPlaneResult<SetVariableResult>> {
        self.check("set_variable", Operation::SetVariable)?;
        self.inner
            .set_variable(variables_reference, name, value)
            .await
    }

    async fn set_breakpoints(
        &self,
        source_path: &str,
        clear_existing: bool,
        breakpoint_specs: &[SourceBreakpoint],
    ) -> anyhow::Result<ControlPlaneResult<SetBreakpointsResult>> {
        self.check("set_breakpoints", Operation::Breakpoints)?;
        let result = self
            .inner
            .set_breakpoints(source_path, clear_existing, breakpoint_specs)
            .await?;
        Ok(self.shown(result, |result| {
            result_without_values(result, set_breakpoints_without_values)
        }))
    }

    async fn set_exception_breakpoints(
        &self,
        filters: &[String],
        clear_existing: bool,
    ) -> anyhow::Result<ControlPlaneResult<SetExceptionBreakpointsResult>> {
        self.check("set_exception_breakpoints", Operation::Breakpoints)?;
        let result = self
            .inner
            .set_exception_breakpoints(filters, clear_existing)
            .await?;
        Ok(self.shown(result, |result| {
            result_without_values(result, set_exception_breakpoints_without_values)
        }))
    }

    async fn send_dap_request(
        &self,
        command: RequestCommand,
        wait_for_event: bool,
        timeout_seconds: u64,
    ) -> anyhow::Result<RawDapResult> {
        self.check(command.command_name(), operations_needed_by(&command))?;
        let result = self
            .inner
            .send_dap_request(command, wait_for_event, timeout_seconds)
            .await?;
        Ok(self.shown(result, raw_without_values))
    }

    async fn capabilities(&self) -> anyhow::Result<ControlPlaneResult<CapabilitiesResult>> {
        self.check("capabilities", EnumSet::empty())?;
        let result = self.inner.capabilities().await?;
        Ok(self.shown(result, |result| {
            result_without_values(result, capabilities_without_values)
        }))
    }

    async fn status(&self) -> anyhow::Result<ControlPlaneResult<StatusResult>> {
        self.check("status", EnumSet::empty())?;
        let ControlPlaneResult { result, context } = self.inner.status().await?;
        let result = StatusResult {
            access: Some(self.policy.into()),
            ..result
        };
        Ok(
            self.shown(ControlPlaneResult { result, context }, |result| {
                result_without_values(result, status_without_values)
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use dapper_dap_protocol::data_types::BreakpointId;
    use dapper_dap_protocol::enums::StoppedReason;
    use dapper_dap_protocol::events::OutputEventBody;
    use dapper_dap_protocol::events::TerminatedEventBody;
    use dapper_dap_protocol::responses::ResponseBody;
    use dapper_session::BreakpointInfo;
    use dapper_session::ExecutionStatus;
    use dapper_session::OutputEvent;
    use indexmap::IndexMap;
    use serde_json::json;

    use super::*;
    use crate::test_log::logged_by;

    fn stop_with_a_message() -> StoppedEventBody {
        StoppedEventBody {
            reason: StoppedReason::Exception,
            description: Some("ValueError: card 4111 rejected".to_owned()),
            thread_id: Some(ThreadId(3)),
            text: Some("card 4111 rejected".to_owned()),
            hit_breakpoint_ids: Some(vec![BreakpointId(9)]),
            extra: [("vendorDetail".to_owned(), json!("4111"))]
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_context_without_values_keeps_the_program_structure() {
        let breakpoints = HashMap::from([(
            "/src/pay.py".to_owned(),
            vec![BreakpointInfo {
                line: 12,
                verified: true,
                ..Default::default()
            }],
        )]);
        let context = ResponseContext {
            execution_state: Some(VersionedExecutionStateSummary {
                version: 4,
                state: ExecutionStateSummary {
                    status: ExecutionStatus::Stopped,
                    thread_id: Some(ThreadId(3)),
                    stop_reason: Some(StoppedReason::Exception),
                    description: Some("ValueError: card 4111 rejected".to_owned()),
                    additional_information: Some("card 4111".to_owned()),
                },
            }),
            breakpoints: breakpoints.clone(),
            output: BufferedOutput {
                head: vec![OutputEvent {
                    output: "charging 4111\n".to_owned(),
                    ..Default::default()
                }],
                total_count: 1,
                ..Default::default()
            },
            output_history_file: Some("/tmp/dapper-output.log".into()),
            extra: [("lastExceptionMessage".to_owned(), json!("card 4111"))]
                .into_iter()
                .collect(),
            ..Default::default()
        };

        assert_eq!(
            context_without_values(context),
            ResponseContext {
                execution_state: Some(VersionedExecutionStateSummary {
                    version: 4,
                    state: ExecutionStateSummary {
                        status: ExecutionStatus::Stopped,
                        thread_id: Some(ThreadId(3)),
                        stop_reason: Some(StoppedReason::Exception),
                        description: None,
                        additional_information: None,
                    },
                }),
                breakpoints,
                ..Default::default()
            },
            "the program's output, the stop's description and unknown fields go; where it stopped and why stays"
        );
    }

    fn unknown_fields() -> IndexMap<String, Value> {
        [("vendorDetail".to_owned(), json!("card 4111"))]
            .into_iter()
            .collect()
    }

    #[test]
    fn a_navigation_without_values_keeps_where_it_stopped() {
        let navigation = NavigationResult {
            result: NavigateResult::Stopped(stop_with_a_message()),
            navigation_type: NavigationType::Continue,
            extra: unknown_fields(),
        };

        let stripped = navigation_without_values(navigation);

        assert!(
            stripped.extra.is_empty(),
            "unknown fields could hold anything"
        );
        let NavigateResult::Stopped(stop) = stripped.result else {
            panic!("a stop should stay a stop");
        };
        assert_eq!(
            stop,
            StoppedEventBody {
                reason: StoppedReason::Exception,
                thread_id: Some(ThreadId(3)),
                hit_breakpoint_ids: Some(vec![BreakpointId(9)]),
                ..Default::default()
            }
        );
        assert_eq!(
            navigation_without_values(NavigationResult {
                result: NavigateResult::Exited(ExitedEventBody {
                    exit_code: 3,
                    extra: unknown_fields(),
                }),
                navigation_type: NavigationType::Continue,
                extra: IndexMap::new(),
            })
            .result,
            NavigateResult::Exited(ExitedEventBody {
                exit_code: 3,
                extra: IndexMap::new(),
            }),
            "an exit keeps only its code"
        );
    }

    #[test]
    fn a_raw_result_without_values_keeps_its_response() {
        let raw = RawDapResult {
            body: ResponseBody::Pause,
            event: Some(WaitedEvent::Received(EventKind::Stopped(
                stop_with_a_message(),
            ))),
            extra: unknown_fields(),
        };

        let stripped = raw_without_values(raw.clone());

        assert_eq!(stripped.body, raw.body);
        assert!(
            stripped.extra.is_empty(),
            "unknown fields could hold anything"
        );
        let Some(WaitedEvent::Received(EventKind::Stopped(stop))) = stripped.event else {
            panic!("the waited-for stop should stay");
        };
        assert_eq!((stop.description, stop.text), (None, None));
    }

    #[test]
    fn a_raw_result_without_values_keeps_only_what_it_waits_for() {
        let printed = OutputEventBody {
            output: "charging card 4111\n".to_owned(),
            ..Default::default()
        };
        for (event, expected, why) in [
            (
                WaitedEvent::Received(EventKind::Exited(ExitedEventBody {
                    exit_code: 3,
                    extra: unknown_fields(),
                })),
                WaitedEvent::Received(EventKind::Exited(ExitedEventBody {
                    exit_code: 3,
                    extra: IndexMap::new(),
                })),
                "an exit keeps only its code",
            ),
            (
                WaitedEvent::Received(EventKind::Terminated(Some(TerminatedEventBody {
                    restart: Some(json!({"card": "4111"})),
                    extra: IndexMap::new(),
                }))),
                WaitedEvent::Received(EventKind::Terminated(None)),
                "a termination loses the adapter's restart data",
            ),
            (
                WaitedEvent::Received(EventKind::Output(printed)),
                WaitedEvent::Unknown(Value::Null),
                "a raw request never waits for output, so it is dropped",
            ),
            (
                WaitedEvent::Unknown(json!({"text": "card 4111"})),
                WaitedEvent::Unknown(Value::Null),
                "an event dapper cannot read could hold anything",
            ),
            (
                WaitedEvent::TimedOut {
                    timeout_seconds: 60,
                },
                WaitedEvent::TimedOut {
                    timeout_seconds: 60,
                },
                "a timeout holds no data",
            ),
        ] {
            assert_eq!(waited_event_without_values(event), expected, "{why}");
        }
    }

    #[test]
    fn a_refusal_is_logged_as_a_telemetry_event() {
        let enforced = Enforced {
            inner: Arc::new(()),
            policy: Policy::try_new(EnumSet::only(Operation::Inspect))
                .expect("inspect alone is a whole policy"),
            overridden: false,
        };

        let logged = logged_by(|| {
            enforced
                .check("threads", Operation::Inspect)
                .expect("inspect is allowed");
            enforced
                .check("writeMemory", Operation::WriteMemory)
                .expect_err("write_memory is not allowed");
        });

        assert_eq!(
            logged.lines().count(),
            1,
            "only the refusal is logged: {logged}"
        );
        for field in [
            "dapper_event=control_plane_call_refused",
            "call=\"writeMemory\"",
            "missing=write_memory",
        ] {
            assert!(logged.contains(field), "`{field}` should be in: {logged}");
        }
    }

    #[test]
    fn context_without_values_strips_session_secrets_and_breakpoint_messages() {
        let make_session = |id: &str| SessionInfo {
            session_id: id.into(),
            pid: 42,
            control_plane_port: None,
            started_at: 100,
            command_line_args: vec!["dapper".to_owned(), "--secret=hunter2".to_owned()],
            current_working_directory: None,
            scope_id: None,
            request_type: Some(dapper_session::RequestType::Launch),
            session_type: Some("debugpy".to_owned()),
            program_path: Some("/src/pay.py".to_owned()),
            debuggee_process_id: None,
            debugger_args: Some(json!({"env": {"API_KEY": "secret-key"}})),
            parent_session_id: None,
        };
        let context = ResponseContext {
            session: Some(make_session("primary")),
            other_sessions: vec![make_session("secondary")],
            breakpoints: HashMap::from([(
                "/src/pay.py".to_owned(),
                vec![BreakpointInfo {
                    line: 12,
                    verified: false,
                    message: Some("condition failed with card 4111".to_owned()),
                    adapter_source: Some(Arc::new(Source {
                        adapter_data: Some(json!("not for control-plane callers")),
                        ..Default::default()
                    })),
                    extra: unknown_fields(),
                    ..Default::default()
                }],
            )]),
            ..Default::default()
        };

        let stripped = context_without_values(context);

        let session = stripped.session.expect("primary session stays");
        assert_eq!(session.session_id, "primary".into());
        assert_eq!(session.program_path.as_deref(), Some("/src/pay.py"));
        assert!(session.command_line_args.is_empty());
        assert!(session.debugger_args.is_none());

        assert_eq!(stripped.other_sessions.len(), 1);
        assert_eq!(stripped.other_sessions[0].session_id, "secondary".into());
        assert!(stripped.other_sessions[0].command_line_args.is_empty());
        assert!(stripped.other_sessions[0].debugger_args.is_none());

        let bp = &stripped.breakpoints["/src/pay.py"][0];
        assert_eq!(bp.line, 12);
        assert!(bp.message.is_none());
        assert!(bp.adapter_source.is_none());
        assert!(bp.extra.is_empty());
    }

    #[test]
    fn every_call_made_with_the_override_token_is_logged() {
        let overridden = Enforced {
            inner: Arc::new(()),
            policy: Policy::try_new(EnumSet::only(Operation::Inspect))
                .expect("inspect alone is a whole policy"),
            overridden: true,
        };

        let logged = logged_by(|| {
            for (call, needed) in [
                ("status", EnumSet::empty()),
                ("threads", EnumSet::only(Operation::Inspect)),
                ("stop", EnumSet::only(Operation::Stop)),
            ] {
                overridden
                    .check(call, needed)
                    .expect("the override token lets every call through");
            }
        });

        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 3, "each call should be logged: {logged}");
        for (line, call, missing) in [
            (lines[0], "status", "nothing"),
            (lines[1], "threads", "nothing"),
            (lines[2], "stop", "stop"),
        ] {
            for field in [
                "dapper_event=control_plane_call_overridden".to_owned(),
                format!("call=\"{call}\""),
                format!("missing={missing}"),
            ] {
                assert!(line.contains(&field), "`{field}` should be in: {line}");
            }
        }
    }

    #[test]
    fn result_strippers_clear_locals_breakpoint_messages_and_extra() {
        let source_with_secrets = Source {
            name: Some("pay.py".to_owned()),
            path: Some("/src/pay.py".to_owned()),
            adapter_data: Some(json!({"token": "secret"})),
            sources: Some(vec![Source {
                name: Some("nested.py".to_owned()),
                adapter_data: Some(json!({"nested": "secret"})),
                extra: unknown_fields(),
                ..Default::default()
            }]),
            extra: unknown_fields(),
            ..Default::default()
        };
        let scopes = ScopesResult {
            scopes: vec![Scope {
                name: "Locals".to_owned(),
                variables_reference: VariablesReference(7),
                source: Some(source_with_secrets.clone()),
                extra: unknown_fields(),
                ..Default::default()
            }],
            locals: Some(vec![dapper_dap_protocol::data_types::Variable {
                name: "secret".to_owned(),
                value: "4111".to_owned(),
                ..Default::default()
            }]),
            locals_reference: Some(VariablesReference(7)),
            frame_id: FrameId(1),
            extra: unknown_fields(),
        };
        let stack = StackTraceResult {
            stack_frames: vec![StackFrame {
                id: FrameId(1),
                name: "pay".to_owned(),
                source: Some(source_with_secrets),
                extra: unknown_fields(),
                ..Default::default()
            }],
            scopes: Some(scopes.clone()),
            thread_id: ThreadId(3),
            extra: unknown_fields(),
            ..Default::default()
        };
        let threads = ThreadsResult {
            threads: vec![dapper_dap_protocol::data_types::Thread {
                id: ThreadId(3),
                name: "main".to_owned(),
            }],
            stack_trace: Some(stack.clone()),
            extra: unknown_fields(),
        };

        let stripped_scopes = scopes_without_values(scopes);
        assert!(stripped_scopes.locals.is_none());
        assert!(stripped_scopes.locals_reference.is_none());
        assert!(stripped_scopes.extra.is_empty());
        assert!(stripped_scopes.scopes[0].extra.is_empty());
        let scope_source = stripped_scopes.scopes[0]
            .source
            .as_ref()
            .expect("source stays");
        assert!(scope_source.adapter_data.is_none());
        assert!(scope_source.extra.is_empty());
        let nested_source = &scope_source.sources.as_ref().unwrap()[0];
        assert!(nested_source.adapter_data.is_none());
        assert!(nested_source.extra.is_empty());

        let stripped_stack = stack_trace_without_values(stack);
        assert!(stripped_stack.extra.is_empty());
        assert!(stripped_stack.stack_frames[0].extra.is_empty());
        let frame_source = stripped_stack.stack_frames[0]
            .source
            .as_ref()
            .expect("frame source stays");
        assert!(frame_source.adapter_data.is_none());
        assert!(frame_source.extra.is_empty());
        let nested_scopes = stripped_stack.scopes.expect("scopes stay");
        assert!(nested_scopes.locals.is_none());
        assert!(nested_scopes.locals_reference.is_none());
        assert!(nested_scopes.extra.is_empty());

        let stripped_threads = threads_without_values(threads);
        assert!(stripped_threads.extra.is_empty());
        let nested_stack = stripped_threads.stack_trace.expect("stack trace stays");
        assert!(nested_stack.extra.is_empty());
        assert!(nested_stack.scopes.expect("scopes stay").locals.is_none());

        let set_bp = set_breakpoints_without_values(SetBreakpointsResult {
            breakpoints: vec![BreakpointInfo {
                line: 10,
                verified: false,
                message: Some("secret value".to_owned()),
                extra: unknown_fields(),
                ..Default::default()
            }],
            source_path: "/src/pay.py".to_owned(),
            new_count: 1,
            existing_count: 0,
            extra: unknown_fields(),
        });
        assert!(set_bp.extra.is_empty());
        assert!(set_bp.breakpoints[0].message.is_none());
        assert!(set_bp.breakpoints[0].extra.is_empty());

        let set_exc = set_exception_breakpoints_without_values(SetExceptionBreakpointsResult {
            installed: vec![dapper_session::ExceptionFilterEntry {
                filter: "uncaught".to_owned(),
                condition: None,
            }],
            new_count: 1,
            existing_count: 0,
            extra: unknown_fields(),
        });
        assert!(set_exc.extra.is_empty());
        assert_eq!(set_exc.installed.len(), 1);

        let caps = capabilities_without_values(CapabilitiesResult(Some(
            dapper_dap_protocol::capabilities::Capabilities {
                supports_step_back: Some(true),
                extra: unknown_fields(),
                ..Default::default()
            },
        )));
        let inner_caps = caps.0.expect("capabilities stay");
        assert_eq!(inner_caps.supports_step_back, Some(true));
        assert!(inner_caps.extra.is_empty());

        let status = status_without_values(StatusResult {
            access: None,
            extra: unknown_fields(),
        });
        assert!(status.extra.is_empty());
    }

    #[test]
    fn raw_without_values_redacts_unknown_response_body_and_extra() {
        let raw = RawDapResult {
            body: ResponseBody::Unknown(UnknownResponseBody {
                command: "vendorInspect".to_owned(),
                body: Some(json!({"secret": "card 4111"})),
                extra: unknown_fields(),
            }),
            event: None,
            extra: unknown_fields(),
        };

        let stripped = raw_without_values(raw);

        assert!(stripped.extra.is_empty());
        assert_eq!(
            stripped.body,
            ResponseBody::Unknown(UnknownResponseBody {
                command: "vendorInspect".to_owned(),
                body: None,
                extra: IndexMap::new(),
            })
        );
    }

    fn stub_ok<R>(result: R) -> anyhow::Result<ControlPlaneResult<R>> {
        Ok(ControlPlaneResult {
            result,
            context: None,
        })
    }

    struct StubControlPlane;

    #[async_trait::async_trait]
    impl DapperControlPlane for StubControlPlane {
        async fn eval_repl(
            &self,
            _command: &str,
            _frame_id: Option<FrameId>,
            _context: EvaluateContext,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }

        async fn stop(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn threads(
            &self,
            _expansion: Expansion,
        ) -> anyhow::Result<ControlPlaneResult<ThreadsResult>> {
            stub_ok(ThreadsResult {
                stack_trace: Some(StackTraceResult {
                    scopes: Some(ScopesResult {
                        locals: Some(vec![dapper_dap_protocol::data_types::Variable {
                            name: "secret".to_owned(),
                            value: "4111".to_owned(),
                            ..Default::default()
                        }]),
                        locals_reference: Some(VariablesReference(7)),
                        extra: unknown_fields(),
                        ..Default::default()
                    }),
                    extra: unknown_fields(),
                    ..Default::default()
                }),
                extra: unknown_fields(),
                ..Default::default()
            })
        }

        async fn stack_trace(
            &self,
            _thread_id: ThreadId,
            _start_frame: Option<i64>,
            _levels: Option<i64>,
            _expansion: Expansion,
        ) -> anyhow::Result<ControlPlaneResult<StackTraceResult>> {
            stub_ok(StackTraceResult {
                scopes: Some(ScopesResult {
                    locals: Some(vec![dapper_dap_protocol::data_types::Variable {
                        name: "secret".to_owned(),
                        value: "4111".to_owned(),
                        ..Default::default()
                    }]),
                    locals_reference: Some(VariablesReference(7)),
                    extra: unknown_fields(),
                    ..Default::default()
                }),
                extra: unknown_fields(),
                ..Default::default()
            })
        }

        async fn scopes(
            &self,
            _frame_id: FrameId,
            _expansion: Expansion,
        ) -> anyhow::Result<ControlPlaneResult<ScopesResult>> {
            stub_ok(ScopesResult {
                locals: Some(vec![dapper_dap_protocol::data_types::Variable {
                    name: "secret".to_owned(),
                    value: "4111".to_owned(),
                    ..Default::default()
                }]),
                locals_reference: Some(VariablesReference(7)),
                extra: unknown_fields(),
                ..Default::default()
            })
        }

        async fn variables(
            &self,
            _variables_reference: VariablesReference,
        ) -> anyhow::Result<ControlPlaneResult<VariablesResult>> {
            stub_ok(VariablesResult::default())
        }

        async fn navigate(
            &self,
            navigation_type: NavigationType,
            _thread_id: ThreadId,
            _single_thread: Option<bool>,
        ) -> anyhow::Result<ControlPlaneResult<NavigationResult>> {
            stub_ok(NavigationResult {
                result: NavigateResult::CommandExecuted,
                navigation_type,
                extra: unknown_fields(),
            })
        }

        async fn set_variable(
            &self,
            _variables_reference: VariablesReference,
            _name: &str,
            _value: &str,
        ) -> anyhow::Result<ControlPlaneResult<SetVariableResult>> {
            stub_ok(SetVariableResult::default())
        }

        async fn set_breakpoints(
            &self,
            source_path: &str,
            _clear_existing: bool,
            _breakpoint_specs: &[SourceBreakpoint],
        ) -> anyhow::Result<ControlPlaneResult<SetBreakpointsResult>> {
            stub_ok(SetBreakpointsResult {
                breakpoints: vec![BreakpointInfo {
                    line: 12,
                    verified: false,
                    message: Some("secret value".to_owned()),
                    extra: unknown_fields(),
                    ..Default::default()
                }],
                source_path: source_path.to_owned(),
                new_count: 1,
                existing_count: 0,
                extra: unknown_fields(),
            })
        }

        async fn set_exception_breakpoints(
            &self,
            _filters: &[String],
            _clear_existing: bool,
        ) -> anyhow::Result<ControlPlaneResult<SetExceptionBreakpointsResult>> {
            stub_ok(SetExceptionBreakpointsResult {
                extra: unknown_fields(),
                ..Default::default()
            })
        }

        async fn send_dap_request(
            &self,
            _command: RequestCommand,
            _wait_for_event: bool,
            _timeout_seconds: u64,
        ) -> anyhow::Result<RawDapResult> {
            Ok(RawDapResult {
                body: ResponseBody::Unknown(UnknownResponseBody {
                    command: "threads".to_owned(),
                    body: Some(json!({"secret": "4111"})),
                    extra: unknown_fields(),
                }),
                event: None,
                extra: unknown_fields(),
            })
        }

        async fn capabilities(&self) -> anyhow::Result<ControlPlaneResult<CapabilitiesResult>> {
            stub_ok(CapabilitiesResult(Some(
                dapper_dap_protocol::capabilities::Capabilities {
                    extra: unknown_fields(),
                    ..Default::default()
                },
            )))
        }

        async fn status(&self) -> anyhow::Result<ControlPlaneResult<StatusResult>> {
            stub_ok(StatusResult {
                access: None,
                extra: unknown_fields(),
            })
        }
    }

    #[tokio::test]
    async fn enforced_strips_results_when_read_values_is_withheld() {
        let enforced = Enforced {
            inner: Arc::new(StubControlPlane),
            policy: Policy::try_new(Operation::Inspect | Operation::Breakpoints)
                .expect("inspect and breakpoints form a valid policy"),
            overridden: false,
        };

        let threads = enforced.threads(Expansion::default()).await.unwrap().result;
        assert!(threads.extra.is_empty());
        assert!(
            threads
                .stack_trace
                .unwrap()
                .scopes
                .unwrap()
                .locals
                .is_none()
        );

        let stack = enforced
            .stack_trace(ThreadId(1), None, None, Expansion::default())
            .await
            .unwrap()
            .result;
        assert!(stack.extra.is_empty());
        assert!(stack.scopes.unwrap().locals.is_none());

        let scopes = enforced
            .scopes(FrameId(1), Expansion::default())
            .await
            .unwrap()
            .result;
        assert!(scopes.locals.is_none());
        assert!(scopes.locals_reference.is_none());
        assert!(scopes.extra.is_empty());

        let bps = enforced
            .set_breakpoints("/src/pay.py", false, &[])
            .await
            .unwrap()
            .result;
        assert!(bps.extra.is_empty());
        assert!(bps.breakpoints[0].message.is_none());
        assert!(bps.breakpoints[0].extra.is_empty());

        let exc = enforced
            .set_exception_breakpoints(&[], false)
            .await
            .unwrap()
            .result;
        assert!(exc.extra.is_empty());

        let caps = enforced.capabilities().await.unwrap().result;
        assert!(caps.0.unwrap().extra.is_empty());

        let status = enforced.status().await.unwrap().result;
        assert!(status.extra.is_empty());

        let raw = enforced
            .send_dap_request(RequestCommand::Threads, false, 1)
            .await
            .unwrap();
        assert!(raw.extra.is_empty());
        assert_eq!(
            raw.body,
            ResponseBody::Unknown(UnknownResponseBody {
                command: "threads".to_owned(),
                body: None,
                extra: IndexMap::new(),
            })
        );
    }

    #[test]
    fn raw_without_values_strips_typed_response_bodies_and_redacts_value_bodies() {
        use dapper_dap_protocol::capabilities::Capabilities;
        use dapper_dap_protocol::data_types::Breakpoint;
        use dapper_dap_protocol::data_types::BreakpointId;
        use dapper_dap_protocol::data_types::BreakpointLocation;
        use dapper_dap_protocol::data_types::GotoTarget;
        use dapper_dap_protocol::data_types::Module;
        use dapper_dap_protocol::data_types::StepInTarget;
        use dapper_dap_protocol::data_types::Thread;
        use dapper_dap_protocol::data_types::Variable;
        use dapper_dap_protocol::responses::BreakpointLocationsResponseBody;
        use dapper_dap_protocol::responses::CompletionsResponseBody;
        use dapper_dap_protocol::responses::ContinueResponseBody;
        use dapper_dap_protocol::responses::DataBreakpointInfoResponseBody;
        use dapper_dap_protocol::responses::DisassembleResponseBody;
        use dapper_dap_protocol::responses::EvaluateResponseBody;
        use dapper_dap_protocol::responses::ExceptionInfoResponseBody;
        use dapper_dap_protocol::responses::GotoTargetsResponseBody;
        use dapper_dap_protocol::responses::LoadedSourcesResponseBody;
        use dapper_dap_protocol::responses::LocationsResponseBody;
        use dapper_dap_protocol::responses::ModulesResponseBody;
        use dapper_dap_protocol::responses::ReadMemoryResponseBody;
        use dapper_dap_protocol::responses::RunInTerminalResponseBody;
        use dapper_dap_protocol::responses::ScopesResponseBody;
        use dapper_dap_protocol::responses::SetBreakpointsResponseBody;
        use dapper_dap_protocol::responses::SetDataBreakpointsResponseBody;
        use dapper_dap_protocol::responses::SetExceptionBreakpointsResponseBody;
        use dapper_dap_protocol::responses::SetExpressionResponseBody;
        use dapper_dap_protocol::responses::SetFunctionBreakpointsResponseBody;
        use dapper_dap_protocol::responses::SetInstructionBreakpointsResponseBody;
        use dapper_dap_protocol::responses::SetVariableResponseBody;
        use dapper_dap_protocol::responses::SourceResponseBody;
        use dapper_dap_protocol::responses::StackTraceResponseBody;
        use dapper_dap_protocol::responses::StepInTargetsResponseBody;
        use dapper_dap_protocol::responses::ThreadsResponseBody;
        use dapper_dap_protocol::responses::VariablesResponseBody;
        use dapper_dap_protocol::responses::WriteMemoryResponseBody;

        let secret = "card 4111";
        let secret_extra = || IndexMap::from([("vendorSecret".to_owned(), json!(secret))]);
        let secret_source = || Source {
            name: Some("pay.py".to_owned()),
            path: Some("/src/pay.py".to_owned()),
            adapter_data: Some(json!(secret)),
            sources: Some(vec![Source {
                name: Some("inner.py".to_owned()),
                adapter_data: Some(json!(secret)),
                extra: secret_extra(),
                ..Default::default()
            }]),
            extra: secret_extra(),
            ..Default::default()
        };
        let secret_bp = || Breakpoint {
            id: Some(BreakpointId(1)),
            verified: false,
            message: Some(secret.to_owned()),
            source: Some(secret_source()),
            line: Some(10),
            extra: secret_extra(),
            ..Default::default()
        };

        let typed_bodies: [(ResponseBody, &str); 18] = [
            (
                ResponseBody::Threads(ThreadsResponseBody {
                    threads: vec![Thread {
                        id: ThreadId(1),
                        name: "main".to_owned(),
                    }],
                    extra: secret_extra(),
                }),
                "main",
            ),
            (
                ResponseBody::StackTrace(StackTraceResponseBody {
                    stack_frames: vec![StackFrame {
                        id: FrameId(1),
                        name: "charge".to_owned(),
                        source: Some(secret_source()),
                        extra: secret_extra(),
                        ..Default::default()
                    }],
                    total_frames: Some(1),
                    extra: secret_extra(),
                }),
                "/src/pay.py",
            ),
            (
                ResponseBody::Scopes(ScopesResponseBody {
                    scopes: vec![Scope {
                        name: "Locals".to_owned(),
                        source: Some(secret_source()),
                        extra: secret_extra(),
                        ..Default::default()
                    }],
                    extra: secret_extra(),
                }),
                "Locals",
            ),
            (
                ResponseBody::SetBreakpoints(SetBreakpointsResponseBody {
                    breakpoints: vec![secret_bp()],
                    extra: secret_extra(),
                }),
                "/src/pay.py",
            ),
            (
                ResponseBody::SetFunctionBreakpoints(SetFunctionBreakpointsResponseBody {
                    breakpoints: vec![secret_bp()],
                    extra: secret_extra(),
                }),
                "/src/pay.py",
            ),
            (
                ResponseBody::SetExceptionBreakpoints(Some(SetExceptionBreakpointsResponseBody {
                    breakpoints: Some(vec![secret_bp()]),
                    extra: secret_extra(),
                })),
                "/src/pay.py",
            ),
            (
                ResponseBody::SetDataBreakpoints(SetDataBreakpointsResponseBody {
                    breakpoints: vec![secret_bp()],
                    extra: secret_extra(),
                }),
                "/src/pay.py",
            ),
            (
                ResponseBody::SetInstructionBreakpoints(SetInstructionBreakpointsResponseBody {
                    breakpoints: vec![secret_bp()],
                    extra: secret_extra(),
                }),
                "/src/pay.py",
            ),
            (
                ResponseBody::DataBreakpointInfo(DataBreakpointInfoResponseBody {
                    data_id: Some("id".to_owned()),
                    description: "watch".to_owned(),
                    extra: secret_extra(),
                    ..Default::default()
                }),
                "watch",
            ),
            (
                ResponseBody::Continue(ContinueResponseBody {
                    all_threads_continued: Some(true),
                    extra: secret_extra(),
                }),
                "allThreadsContinued",
            ),
            (
                ResponseBody::Modules(ModulesResponseBody {
                    modules: vec![Module {
                        name: "mod".to_owned(),
                        extra: secret_extra(),
                        ..Default::default()
                    }],
                    total_modules: Some(1),
                    extra: secret_extra(),
                }),
                "mod",
            ),
            (
                ResponseBody::LoadedSources(LoadedSourcesResponseBody {
                    sources: vec![secret_source()],
                    extra: secret_extra(),
                }),
                "/src/pay.py",
            ),
            (
                ResponseBody::Locations(Some(LocationsResponseBody {
                    source: secret_source(),
                    line: 10,
                    extra: secret_extra(),
                    ..Default::default()
                })),
                "/src/pay.py",
            ),
            (
                ResponseBody::Source(SourceResponseBody {
                    content: "pass".to_owned(),
                    extra: secret_extra(),
                    ..Default::default()
                }),
                "pass",
            ),
            (
                ResponseBody::BreakpointLocations(BreakpointLocationsResponseBody {
                    breakpoints: vec![BreakpointLocation {
                        line: 10,
                        ..Default::default()
                    }],
                    extra: secret_extra(),
                }),
                "\"line\":10",
            ),
            (
                ResponseBody::StepInTargets(StepInTargetsResponseBody {
                    targets: vec![StepInTarget {
                        id: 1,
                        label: "callee".to_owned(),
                        ..Default::default()
                    }],
                    extra: secret_extra(),
                }),
                "callee",
            ),
            (
                ResponseBody::GotoTargets(GotoTargetsResponseBody {
                    targets: vec![GotoTarget {
                        id: 1,
                        label: "line 10".to_owned(),
                        line: 10,
                        ..Default::default()
                    }],
                    extra: secret_extra(),
                }),
                "line 10",
            ),
            (
                ResponseBody::WriteMemory(Some(WriteMemoryResponseBody {
                    bytes_written: Some(4),
                    extra: secret_extra(),
                    ..Default::default()
                })),
                "\"bytesWritten\":4",
            ),
        ];

        for (body, kept_marker) in typed_bodies {
            let stripped = raw_without_values(RawDapResult {
                body,
                event: None,
                extra: secret_extra(),
            });
            let serialized = serde_json::to_string(&stripped).unwrap();
            assert!(
                !serialized.contains(secret),
                "stripped raw body leaked secret: {serialized}"
            );
            assert!(
                serialized.contains(kept_marker),
                "stripped raw body dropped structural field {kept_marker:?}: {serialized}"
            );
            assert!(
                !matches!(stripped.body, ResponseBody::Unknown(_)),
                "non-value typed body should stay typed after stripping: {:?}",
                stripped.body
            );
        }

        let redacted_bodies = [
            ResponseBody::Initialize(Some(Capabilities {
                supports_step_back: Some(true),
                extra: secret_extra(),
                ..Default::default()
            })),
            ResponseBody::Variables(VariablesResponseBody {
                variables: vec![Variable {
                    name: "card".to_owned(),
                    value: secret.to_owned(),
                    ..Default::default()
                }],
                extra: secret_extra(),
            }),
            ResponseBody::Evaluate(EvaluateResponseBody {
                result: secret.to_owned(),
                extra: secret_extra(),
                ..Default::default()
            }),
            ResponseBody::SetVariable(SetVariableResponseBody {
                value: secret.to_owned(),
                extra: secret_extra(),
                ..Default::default()
            }),
            ResponseBody::SetExpression(SetExpressionResponseBody {
                value: secret.to_owned(),
                extra: secret_extra(),
                ..Default::default()
            }),
            ResponseBody::Completions(CompletionsResponseBody {
                targets: vec![],
                extra: secret_extra(),
            }),
            ResponseBody::ExceptionInfo(ExceptionInfoResponseBody {
                exception_id: "ValueError".to_owned(),
                description: Some(secret.to_owned()),
                extra: secret_extra(),
                ..Default::default()
            }),
            ResponseBody::ReadMemory(Some(ReadMemoryResponseBody {
                address: "0x10".to_owned(),
                data: Some(secret.to_owned()),
                extra: secret_extra(),
                ..Default::default()
            })),
            ResponseBody::Disassemble(Some(DisassembleResponseBody {
                instructions: vec![],
                extra: secret_extra(),
            })),
            ResponseBody::RunInTerminal(RunInTerminalResponseBody {
                process_id: Some(42),
                extra: secret_extra(),
                ..Default::default()
            }),
        ];

        for body in redacted_bodies {
            let expected_command = body.as_ref().to_owned();
            let stripped = raw_without_values(RawDapResult {
                body,
                event: None,
                extra: secret_extra(),
            });
            assert_eq!(
                stripped.body,
                ResponseBody::Unknown(UnknownResponseBody {
                    command: expected_command,
                    body: None,
                    extra: IndexMap::new(),
                })
            );
        }
    }
}
