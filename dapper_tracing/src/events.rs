// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Stable names for the events Dapper records in telemetry, such as the
//! outcome of an MCP tool call or a debug session, so telemetry layers can
//! select them by a structured field instead of matching log message text.
//!
//! Each outcome event carries a [`TelemetryEvent::field_name`] field whose
//! value is the event's [`Display`] representation. Telemetry consumers persist
//! these values, so renaming one is a schema change for that data: add a new
//! name instead.

use strum::Display;

/// An event Dapper records in telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display)]
#[strum(serialize_all = "snake_case")]
pub enum TelemetryEvent {
    /// An MCP tool call completed successfully.
    ToolCallSuccess,
    /// An MCP tool call ran but its result reported an error. When the debug
    /// adapter rejected the tool's request, or answered it with more than
    /// Dapper reads in a message, the event also carries
    /// `rejected_by_debugger = true`; when the session's access policy refused
    /// it, `denied_by_access_policy = true`.
    ToolCallError,
    /// An MCP tool call failed at the protocol level, e.g. an unknown tool.
    ToolCallFailed,
    /// A headless debug session finished the DAP handshake.
    DapInitSuccess,
    /// A headless debug session ended in failure; see [`SessionFailureKind`].
    DapSessionFailed,
    /// The session's access policy refused a control-plane call. The event
    /// carries the refused `call` and the `missing` operations.
    ControlPlaneCallRefused,
    /// A control-plane call carried the session's override token, so its access
    /// policy did not apply. The event carries the `call` and the `missing`
    /// operations the policy would have refused.
    /// A call that fails before it reaches the control plane, such as one with
    /// malformed arguments, gains nothing from the token and logs no event.
    ControlPlaneCallOverridden,
    /// A control-plane call presented an override token the session did not
    /// issue, and was held to the access policy.
    OverrideTokenRejected,
    /// The proxy read past a message from the debug adapter that was over the
    /// size limit, instead of parsing it. A dropped response is answered with
    /// a failed one, so its request does not wait for it. The event carries
    /// the message's `length` and what it was, as `kind`.
    DapMessageDropped,
}

impl TelemetryEvent {
    /// The tracing field that names an outcome event.
    pub const fn field_name() -> &'static str {
        "dapper_event"
    }
}

/// The failure classification of a [`TelemetryEvent::DapSessionFailed`] event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display)]
#[strum(serialize_all = "snake_case")]
pub enum SessionFailureKind {
    /// The DAP handshake failed, so no tool call could run.
    Handshake,
    /// The handshake completed, but the adapter then went silent past the idle
    /// timeout.
    Hung,
    /// The session initializer task panicked.
    Panicked,
}

impl SessionFailureKind {
    /// The tracing field that classifies a failed debug session.
    pub const fn field_name() -> &'static str {
        "session_failure_kind"
    }
}
