// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::HashMap;

use dapper_access::Operation;
use dapper_access::Policy;
use dapper_access::operations_needed_by;
use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::events::EventKind;
use dapper_dap_protocol::oversized::DroppedKind;
use dapper_dap_protocol::protocol as dap;
use dapper_dap_protocol::requests::RequestCommandDiscriminants as Command;
use dapper_dap_protocol::responses::ResponseBody;
use dapper_session::ExecutionStatus;
use dapper_session::observation::inspection::Inspection;
use dapper_session::observation::inspection::ReadRequest;

use super::DebugSessionTracker;
use super::DispatchStamp;
use super::ReadTarget;
use super::drain::Drain;
use super::execution_state::ExecutionState;
use crate::observation::Evidence;
use crate::observation::Execution;
use crate::observation::Observation;
use crate::observation::Origin;
use crate::observation::Read;

mod movements;

use movements::Movements;

const MAX_PENDING: usize = 256;

#[derive(Debug, Default)]
struct Writes {
    // A full page of pending reads must never cost us the identity of a write.
    // Keep one bit per outstanding backend sequence, not a copy of its request.
    blocks: HashMap<i64, u64>,
    // Beyond the exact budget, drain a contiguous window of *all* backend
    // requests. A response to a read cannot discharge a missing write.
    overflow: Overflow,
}

// A drain spanning a lifetime boundary cannot be split retroactively: its
// checksum no longer says which side an unanswered request was on.
#[derive(Debug, Default)]
struct Overflow {
    sealed: Vec<Drain>,
    active: Option<Drain>,
}

impl Overflow {
    fn dispatch(&mut self, seq: Seq, spill: bool) {
        if spill && self.active.is_none() {
            self.active = Some(Drain::new(seq));
        }
        if let Some(drain) = &mut self.active {
            drain.dispatch(seq, spill);
        }
    }

    fn seal(&mut self) {
        // At capacity keep the mixed drain fenced until it is wholly covered.
        if self.sealed.len() < MAX_PENDING
            && let Some(drain) = self.active.take()
        {
            self.sealed.push(drain);
        }
    }

    fn retire_through(&mut self, seq: i64) {
        self.sealed.retain(|d| d.through > seq);
        if self.active.as_ref().is_some_and(|d| d.through <= seq) {
            self.active = None;
        }
    }

    fn answered(&mut self, seq: Seq) -> Option<i64> {
        if self.active.as_mut().is_some_and(|d| d.answered(seq)) {
            return self.active.take().map(|d| d.through);
        }
        let i = self.sealed.iter_mut().position(|d| d.answered(seq))?;
        Some(self.sealed.swap_remove(i).through)
    }

    fn is_clear(&self) -> bool {
        self.sealed.is_empty() && self.active.is_none()
    }
}

impl Writes {
    fn bit(seq: Seq) -> (i64, u64) {
        (seq.as_i64() >> 6, 1 << (seq.as_i64() & 63))
    }

    fn dispatch(&mut self, seq: Seq, write: bool) {
        let (block, bit) = Self::bit(seq);
        let spill = write && self.blocks.len() == MAX_PENDING && !self.blocks.contains_key(&block);
        self.overflow.dispatch(seq, spill);
        if write && !spill {
            *self.blocks.entry(block).or_default() |= bit;
        }
    }

    fn retire_through(&mut self, seq: i64) {
        let (block, bit) = Self::bit(Seq(seq));
        self.blocks.retain(|&id, bits| {
            if id == block {
                *bits &= !(bit | (bit - 1));
            }
            id >= block && *bits != 0
        });
        self.overflow.retire_through(seq);
    }

    fn remove(&mut self, seq: Seq) -> bool {
        self.overflow.answered(seq);
        let (block, bit) = Self::bit(seq);
        let Some(bits) = self.blocks.get_mut(&block) else {
            return false;
        };
        if *bits & bit == 0 {
            return false;
        }
        *bits &= !bit;
        if *bits == 0 {
            self.blocks.remove(&block);
        }
        true
    }

    fn is_clear(&self) -> bool {
        self.blocks.is_empty() && self.overflow.is_clear()
    }
}

#[derive(Debug, Clone, Copy)]
enum Boundary {
    Restart,
    Start,
    Disconnect,
}

#[derive(Debug)]
enum Pending {
    Other,
    Read {
        request: ReadRequest,
        stamp: DispatchStamp,
    },
}

/// Within a debuggee lifetime only a matching adapter reply resolves a mutation.
#[derive(Debug)]
pub(super) struct Observed {
    policy: Policy,
    pending: HashMap<Seq, Pending>,
    // A restart replaces the debuggee, not the adapter. Arbitrary evaluation
    // and configuration requests can still change the adapter across it.
    target_writes: Writes,
    adapter_writes: Writes,
    movements: Movements,
    last_dispatch: i64,
}

impl Observed {
    pub(super) fn new(policy: Policy) -> Self {
        Self {
            policy,
            pending: HashMap::new(),
            target_writes: Writes::default(),
            adapter_writes: Writes::default(),
            movements: Movements::default(),
            last_dispatch: 0,
        }
    }

    fn execution(&self, state: &ExecutionState) -> Execution {
        let mut execution = state.observed_execution();
        execution.moving |= !self.movements.is_clear();
        if self.movements.uncertain() {
            execution.status = ExecutionStatus::Unknown;
            execution.thread = None;
            execution.reason = None;
            execution.all_stopped = false;
        }
        execution
    }

    pub(super) fn dispatch(
        &mut self,
        state: &ExecutionState,
        request: &dap::Request,
        origin: Origin,
    ) -> Observation {
        let seq = request.seq;
        let command = Command::from(&request.command);
        let needed = operations_needed_by(&request.command);
        let movement = needed.contains(Operation::Navigate)
            || needed.contains(Operation::Stop)
            || matches!(
                request.command_name().parse(),
                Ok(Command::Launch | Command::Attach | Command::Restart)
            );
        let mutation = command == Command::Unknown
            || !needed
                .is_subset(Operation::Inspect | Operation::ReadValues | Operation::ReadMemory);
        let overflow = self.pending.len() == MAX_PENDING;
        if mutation || overflow {
            self.invalidate();
        }
        self.last_dispatch = seq.as_i64();
        let boundary = match command {
            Command::Restart => Some(Boundary::Restart),
            Command::Launch | Command::Attach => Some(Boundary::Start),
            Command::Disconnect if DebugSessionTracker::ends_session(request) => {
                Some(Boundary::Disconnect)
            }
            _ => None,
        };
        if boundary.is_some() {
            self.target_writes.overflow.seal();
            self.adapter_writes.overflow.seal();
        }
        let target_write = matches!(
            command,
            Command::SetVariable | Command::SetExpression | Command::WriteMemory
        );
        self.target_writes.dispatch(seq, target_write);
        self.adapter_writes
            .dispatch(seq, mutation && !movement && !target_write);
        self.movements
            .dispatch(seq, movement.then_some(command), boundary);
        if !mutation
            && !overflow
            && self.movements.is_clear()
            && self.target_writes.is_clear()
            && self.adapter_writes.is_clear()
            && self.policy.allowed().is_superset(needed)
            && !matches!(origin, Origin::Call { overridden, .. } if overridden)
            && let Some(pending) = self.pending_read(state, request)
        {
            self.pending.insert(seq, pending);
        }
        Observation::Dispatch {
            seq,
            origin,
            command,
            execution: self.execution(state),
            invalidates: mutation || overflow,
        }
    }

    fn pending_read(&self, state: &ExecutionState, request: &dap::Request) -> Option<Pending> {
        let Some(read) = ReadRequest::from_command(&request.command) else {
            return Some(Pending::Other);
        };
        let target = match read {
            ReadRequest::Threads => ReadTarget::AnyThread,
            ReadRequest::StackTrace { thread_id, .. } => ReadTarget::Thread(thread_id),
            ReadRequest::Scopes { .. } | ReadRequest::Variables { .. } => return None,
        };
        Some(Pending::Read {
            request: read,
            stamp: state.dispatch_stamp(target),
        })
    }

    pub(super) fn reply(
        &mut self,
        state: &ExecutionState,
        response: &dap::Response,
    ) -> Observation {
        let evidence = self
            .evidence(state, response)
            .unwrap_or(Evidence::Uncertain);
        Observation::Reply {
            seq: response.request_seq,
            success: response.success,
            execution: self.execution(state),
            evidence,
        }
    }

    fn evidence(&mut self, state: &ExecutionState, response: &dap::Response) -> Option<Evidence> {
        let seq = response.request_seq;
        let target_write = self.target_writes.remove(seq);
        let adapter_write = self.adapter_writes.remove(seq);
        let movement = self.movements.reply(response);
        if let movements::Reply::Boundary(boundary) = movement {
            self.target_writes.retire_through(seq.as_i64());
            if !matches!(boundary, Boundary::Restart) {
                self.adapter_writes.retire_through(seq.as_i64());
            }
        }
        if target_write || adapter_write || !matches!(movement, movements::Reply::Other) {
            return Some(Evidence::None);
        }
        let (request, stamp) = match self.pending.remove(&response.request_seq)? {
            Pending::Other => return Some(Evidence::None),
            Pending::Read { request, stamp } => (request, stamp),
        };
        if !response.success {
            return Some(Evidence::None);
        }
        stamp.attribute(&state.reply_stamp())?;
        let Some(inspection) = Inspection::capture(
            &request,
            &response.body,
            self.policy.allowed().contains(Operation::ReadValues),
        ) else {
            return Some(Evidence::Unavailable {
                request,
                parent: None,
            });
        };
        Some(Evidence::Read(Box::new(Read {
            request,
            parent: None,
            inspection,
        })))
    }

    pub(super) fn event(
        &mut self,
        state: &ExecutionState,
        event: &dap::Event,
    ) -> Option<Observation> {
        match &event.event {
            EventKind::Stopped(stop) => self
                .movements
                .stopped(stop.all_threads_stopped == Some(true)),
            EventKind::Continued(resume) if resume.all_threads_continued.unwrap_or(true) => {
                self.movements.continued()
            }
            EventKind::Exited(_) | EventKind::Terminated(_) => {
                // During relaunch this can be the old process exiting. Requests
                // sent after the start may already target its successor.
                let through = self.movements.end(self.last_dispatch);
                self.target_writes.retire_through(through);
                self.adapter_writes.retire_through(through);
            }
            EventKind::Continued(_)
            | EventKind::Thread(_)
            | EventKind::Invalidated(_)
            | EventKind::Memory(_)
            | EventKind::Process(_) => {}
            _ => return None,
        }
        self.invalidate();
        Some(Observation::Execution(self.execution(state)))
    }

    pub(super) fn dropped(&mut self, state: &ExecutionState, kind: &DroppedKind) -> Observation {
        match kind {
            DroppedKind::Response { request_seq, .. } => {
                // The proxy fabricates a failure for the caller, not the adapter.
                self.movements.dropped_reply(*request_seq);
            }
            DroppedKind::Event { event }
                if matches!(
                    event.as_str(),
                    "stopped" | "continued" | "exited" | "terminated" | "thread" | "process"
                ) =>
            {
                self.movements.lost_state(self.last_dispatch)
            }
            DroppedKind::Unidentified => self.movements.lost_state(self.last_dispatch),
            DroppedKind::Event { .. } | DroppedKind::Request { .. } => {}
        }
        self.invalidate();
        Observation::Execution(self.execution(state))
    }

    fn invalidate(&mut self) {
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests;
