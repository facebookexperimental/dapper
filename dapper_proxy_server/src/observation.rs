// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Read-only evidence from a debug session. No adapter or control-plane handles.

mod current;
mod feed;
mod history;

pub use current::Current;
use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::enums::StoppedReason;
use dapper_dap_protocol::requests::RequestCommandDiscriminants;
use dapper_session::ExecutionStatus;
use dapper_session::observation::CallId;
use dapper_session::observation::CallKind;
use dapper_session::observation::CallOutcome;
use dapper_session::observation::Label;
use dapper_session::observation::Labels;
use dapper_session::observation::inspection::Inspection;
use dapper_session::observation::inspection::MAX_INSPECTION_BYTES;
use dapper_session::observation::inspection::ReadRequest;
pub(crate) use feed::Publisher;
pub use feed::Reader;
pub use feed::Snapshot;
pub use history::Cursor;
pub use history::Entry;
pub use history::ReadError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Main,
    Secondary,
    Call { id: CallId, overridden: bool },
}

/// Standard DAP stop reasons only. Adapter-defined reasons can contain program data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Step,
    Breakpoint,
    Exception,
    Pause,
    Entry,
    Goto,
    FunctionBreakpoint,
    DataBreakpoint,
    InstructionBreakpoint,
}

impl StopReason {
    pub fn from_dap(reason: &StoppedReason) -> Option<Self> {
        Some(match reason {
            StoppedReason::Step => Self::Step,
            StoppedReason::Breakpoint => Self::Breakpoint,
            StoppedReason::Exception => Self::Exception,
            StoppedReason::Pause => Self::Pause,
            StoppedReason::Entry => Self::Entry,
            StoppedReason::Goto => Self::Goto,
            StoppedReason::FunctionBreakpoint => Self::FunctionBreakpoint,
            StoppedReason::DataBreakpoint => Self::DataBreakpoint,
            StoppedReason::InstructionBreakpoint => Self::InstructionBreakpoint,
            StoppedReason::Other(_) => return None,
        })
    }
}

/// The tracker's view at this exact position, not a second execution model.
#[derive(Debug, Clone, PartialEq)]
pub struct Execution {
    pub version: u64,
    pub generation: u64,
    pub status: ExecutionStatus,
    pub thread: Option<ThreadId>,
    pub reason: Option<StopReason>,
    pub all_stopped: bool,
    pub moving: bool,
}

#[derive(Debug, PartialEq)]
pub struct Read {
    pub request: ReadRequest,
    /// Backend request that supplied the handle, not the reusable handle itself.
    pub parent: Option<Seq>,
    pub inspection: Inspection,
}

#[derive(Debug, PartialEq)]
pub enum Evidence {
    None,
    /// No trustworthy link to a read at the current stop.
    Uncertain,
    /// A known read succeeded but its body could not be projected.
    Unavailable {
        request: ReadRequest,
        parent: Option<Seq>,
    },
    Read(Box<Read>),
}

/// `Dispatch` means the proxy committed to a write, not that the adapter received it.
#[derive(Debug, PartialEq)]
pub enum Observation {
    Started {
        id: CallId,
        kind: CallKind,
        labels: Labels,
    },
    Finished {
        id: CallId,
        outcome: CallOutcome,
    },
    Dispatch {
        seq: Seq,
        origin: Origin,
        command: RequestCommandDiscriminants,
        execution: Execution,
        invalidates: bool,
    },
    Reply {
        seq: Seq,
        success: bool,
        execution: Execution,
        evidence: Evidence,
    },
    Execution(Execution),
}

impl Observation {
    /// Upper bound before enqueueing. Only labels and a boxed read own heap data,
    /// and no observation carries both.
    pub const MAX_RETAINED_BYTES: usize = {
        assert!(!std::mem::needs_drop::<Execution>());
        assert!(!std::mem::needs_drop::<ReadRequest>());
        assert!(!std::mem::needs_drop::<RequestCommandDiscriminants>());
        let labels = 2 * Label::MAX_BYTES;
        let read = size_of::<Read>() - size_of::<Inspection>() + MAX_INSPECTION_BYTES;
        size_of::<Self>() + if labels > read { labels } else { read }
    };

    /// Charge the entire captured page even when the ring and summary share it.
    pub fn retained_bytes(&self) -> usize {
        let heap = match self {
            Self::Started {
                labels: Labels::Visible { caller, reason },
                ..
            } => caller.iter().chain(reason).map(|text| text.len()).sum(),
            Self::Reply {
                evidence: Evidence::Read(read),
                ..
            } => size_of::<Read>() - size_of::<Inspection>() + read.inspection.retained_bytes(),
            Self::Started {
                labels: Labels::Withheld,
                ..
            }
            | Self::Finished { .. }
            | Self::Dispatch { .. }
            | Self::Reply {
                evidence: Evidence::None | Evidence::Uncertain | Evidence::Unavailable { .. },
                ..
            }
            | Self::Execution(_) => 0,
        };
        size_of::<Self>() + heap
    }
}

#[cfg(test)]
mod tests {
    use dapper_access::Policy;
    use dapper_dap_protocol::responses::ResponseBody;

    use super::*;

    #[test]
    fn only_standard_dap_reasons_can_enter_a_snapshot() {
        assert_eq!(
            StopReason::from_dap(&StoppedReason::Breakpoint),
            Some(StopReason::Breakpoint)
        );
        for vendor in ["breakpoint".to_owned(), "secret".repeat(32 * 1024)] {
            assert_eq!(StopReason::from_dap(&StoppedReason::Other(vendor)), None);
        }
    }

    #[test]
    fn an_empty_page_only_allocates_the_boxed_read() {
        let request = ReadRequest::Threads;
        let body = ResponseBody::Threads(Default::default());
        let inspection = Inspection::capture(&request, &body, true).unwrap();
        let reply = Observation::Reply {
            seq: Seq(1),
            success: true,
            execution: Execution {
                version: 1,
                generation: 0,
                status: ExecutionStatus::Stopped,
                thread: None,
                reason: None,
                all_stopped: true,
                moving: false,
            },
            evidence: Evidence::Read(Box::new(Read {
                request,
                parent: None,
                inspection,
            })),
        };
        assert_eq!(
            reply.retained_bytes(),
            size_of::<Observation>() + size_of::<Read>()
        );
    }

    #[test]
    fn charge_the_allowed_utf8_bytes_not_the_input_length() {
        let call = |overridden| Observation::Started {
            id: CallId(9),
            kind: CallKind::Threads,
            labels: CallKind::Threads.labels(
                Policy::UNRESTRICTED,
                overridden,
                Some("agent"),
                Some(&"界".repeat(300)),
            ),
        };
        assert_eq!(call(true).retained_bytes(), size_of::<Observation>());
        assert_eq!(
            call(false).retained_bytes() - call(true).retained_bytes(),
            5 + 798
        );
    }
}
