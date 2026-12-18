// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::HashMap;
use std::hash::Hash;

use dapper_access::Operation;
use dapper_access::Policy;
use dapper_access::operations_needed_by;
use dapper_dap_protocol::data_types::FrameId;
use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::data_types::VariablesReference;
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
const MAX_HANDLES: usize = 512;
// Bound work under the execution lock separately from the number of distinct IDs.
const MAX_ROWS_SCANNED: usize = 4096;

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
        parent: Option<Seq>,
    },
}

#[derive(Debug, Clone, Copy)]
struct Parent {
    seq: Seq,
    thread: ThreadId,
}

#[derive(Debug, Default)]
struct Namespace<Id> {
    // None is a tombstone even if the first issuer was unobserved.
    parents: HashMap<Id, Option<Parent>>,
    blocked: bool,
}

impl<Id: Eq + Hash> Namespace<Id> {
    fn issue(&mut self, rows: impl ExactSizeIterator<Item = Option<Id>>, parent: Option<Parent>) {
        // An unchecked suffix could alias any previously issued handle.
        if rows.len() > MAX_ROWS_SCANNED {
            self.blocked = true;
        }
        if self.blocked {
            return;
        }
        for id in rows.flatten() {
            if self.parents.len() == MAX_HANDLES && !self.parents.contains_key(&id) {
                self.blocked = true;
                return;
            }
            self.parents
                .entry(id)
                .and_modify(|issuer| *issuer = None)
                .or_insert(parent);
        }
    }

    fn revoke(&mut self) {
        for parent in self.parents.values_mut() {
            *parent = None;
        }
    }

    fn get(&self, id: &Id) -> Option<&Parent> {
        if self.blocked {
            return None;
        }
        self.parents.get(id)?.as_ref()
    }
}

#[derive(Debug, Default)]
struct Lineage {
    last_claim_after: Option<i64>,
    frames: Namespace<FrameId>,
    variables: Namespace<VariablesReference>,
}

impl Lineage {
    // An early stop may already have issued handles for the new process.
    // A late confirmation cannot erase claims made since its dispatch.
    fn retire_through(&mut self, through: i64) {
        if self.last_claim_after.is_some_and(|id| id > through) {
            self.revoke();
        } else {
            *self = Self::default();
        }
    }

    fn revoke(&mut self) {
        self.frames.revoke();
        self.variables.revoke();
    }

    fn resolve(&self, request: &ReadRequest) -> Option<(ReadTarget, Option<Seq>)> {
        let parent = match request {
            ReadRequest::Threads => return Some((ReadTarget::AnyThread, None)),
            ReadRequest::StackTrace { thread_id, .. } => {
                return Some((ReadTarget::Thread(*thread_id), None));
            }
            ReadRequest::Scopes { frame_id } => self.frames.get(frame_id)?,
            ReadRequest::Variables {
                variables_reference,
                ..
            } => self.variables.get(variables_reference)?,
        };
        Some((ReadTarget::Thread(parent.thread), Some(parent.seq)))
    }

    fn disown(&mut self, reference: Option<VariablesReference>) {
        if let Some(id) = reference.filter(|r| r.has_children()) {
            self.variables.issue(std::iter::once(Some(id)), None);
        }
    }

    fn issuer(&self, seq: Seq, read: &Read) -> Option<Parent> {
        // A truncated page cannot prove uniqueness even for its retained prefix.
        let truncated = match &read.inspection {
            Inspection::Threads(_) => return None,
            Inspection::StackTrace { frames, .. } => frames.truncated(),
            Inspection::Scopes(page) => page.truncated(),
            Inspection::Variables(page) => page.truncated(),
        };
        let (ReadTarget::Thread(thread), _) = self.resolve(&read.request)? else {
            return None;
        };
        (!truncated).then_some(Parent { seq, thread })
    }

    fn record(&mut self, body: &ResponseBody, parent: Option<Parent>, through: i64) {
        let child = |id: VariablesReference| id.has_children().then_some(id);
        match body {
            ResponseBody::StackTrace(body) => self
                .frames
                .issue(body.stack_frames.iter().map(|f| Some(f.id)), parent),
            ResponseBody::Scopes(body) => self.variables.issue(
                body.scopes.iter().map(|s| child(s.variables_reference)),
                parent,
            ),
            ResponseBody::Variables(body) => self.variables.issue(
                body.variables.iter().map(|v| child(v.variables_reference)),
                parent,
            ),
            ResponseBody::Evaluate(body) => self.disown(Some(body.variables_reference)),
            ResponseBody::SetVariable(body) => self.disown(body.variables_reference),
            ResponseBody::SetExpression(body) => self.disown(body.variables_reference),
            ResponseBody::Unknown(body) => self.block_issuers(&body.command),
            _ => return,
        }
        self.last_claim_after = Some(through);
    }

    // An unscanned issuer may have claimed even IDs we have not seen yet.
    fn block_all(&mut self) {
        self.frames.blocked = true;
        self.variables.blocked = true;
    }

    fn block_issuers(&mut self, command: &str) {
        match command.parse() {
            Ok(Command::StackTrace) => self.frames.blocked = true,
            Ok(
                Command::Scopes
                | Command::Variables
                | Command::Evaluate
                | Command::SetVariable
                | Command::SetExpression,
            ) => self.variables.blocked = true,
            Err(_) | Ok(Command::Unknown) => self.block_all(),
            _ => {}
        }
    }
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
    lineage: Lineage,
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
            lineage: Lineage::default(),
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
        expected_parent: Option<Seq>,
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
        let overflow = !mutation && self.pending.len() == MAX_PENDING;
        if mutation || overflow {
            self.pending.clear();
        }
        if overflow {
            self.lineage.block_all();
            self.lineage.last_claim_after = Some(seq.as_i64());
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
        if mutation
            && (!self.target_writes.overflow.is_clear()
                || !self.adapter_writes.overflow.is_clear()
                || self.movements.uncertain())
        {
            // A drain proves completion but cannot prove rejection.
            self.lineage.revoke();
        }
        if !mutation
            && !overflow
            && self.mutations_clear()
            && self.policy.allowed().is_superset(needed)
            && !matches!(origin, Origin::Call { overridden, .. } if overridden)
            && let Some(pending) = self.pending_read(state, request, expected_parent)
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

    fn pending_read(
        &self,
        state: &ExecutionState,
        request: &dap::Request,
        expected_parent: Option<Seq>,
    ) -> Option<Pending> {
        let Some(read) = ReadRequest::from_command(&request.command) else {
            return Some(Pending::Other);
        };
        let (target, parent) = self.lineage.resolve(&read)?;
        if expected_parent.is_some() && expected_parent != parent {
            return None;
        }
        Some(Pending::Read {
            request: read,
            stamp: state.dispatch_stamp(target),
            parent,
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
        if response.success {
            let issuer = match &evidence {
                Evidence::Read(read) => self.lineage.issuer(response.request_seq, read),
                _ => None,
            };
            // Handle grants affect future expansions, not the evidence just read.
            self.lineage
                .record(&response.body, issuer, self.last_dispatch);
        }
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
            self.lineage.retire_through(seq.as_i64() - 1);
            return Some(Evidence::None);
        }
        let moved = matches!(movement, movements::Reply::Answered);
        if moved || target_write || adapter_write {
            if response.success && moved && state.is_all_running() {
                self.lineage.retire_through(seq.as_i64() - 1);
            } else if response.success {
                self.lineage.revoke();
            }
            return Some(Evidence::None);
        }
        let (request, stamp, parent) = match self.pending.remove(&response.request_seq)? {
            Pending::Other => return Some(Evidence::None),
            Pending::Read {
                request,
                stamp,
                parent,
            } => (request, stamp, parent),
        };
        if !response.success {
            return Some(Evidence::None);
        }
        stamp.attribute(&state.reply_stamp())?;
        if self.lineage.resolve(&request)?.1 != parent {
            return None;
        }
        let Some(inspection) = Inspection::capture(
            &request,
            &response.body,
            self.policy.allowed().contains(Operation::ReadValues),
        ) else {
            return Some(Evidence::Unavailable { request, parent });
        };
        Some(Evidence::Read(Box::new(Read {
            request,
            parent,
            inspection,
        })))
    }

    pub(super) fn event(
        &mut self,
        state: &ExecutionState,
        event: &dap::Event,
    ) -> Option<Observation> {
        match &event.event {
            EventKind::Stopped(stop) => {
                // Another thread can stop without any previous handle expiring.
                self.lineage.revoke();
                self.movements
                    .stopped(stop.all_threads_stopped == Some(true));
            }
            EventKind::Continued(resume) if resume.all_threads_continued.unwrap_or(true) => {
                self.lineage = Lineage::default();
                self.movements.continued();
            }
            EventKind::Exited(_) | EventKind::Terminated(_) => {
                // During relaunch this can be the old process exiting. Requests
                // sent after the start may already target its successor.
                let through = self.movements.end(self.last_dispatch);
                self.target_writes.retire_through(through);
                self.adapter_writes.retire_through(through);
                self.lineage.retire_through(through);
            }
            EventKind::Continued(_)
            | EventKind::Thread(_)
            | EventKind::Invalidated(_)
            | EventKind::Memory(_)
            | EventKind::Process(_) => self.lineage.revoke(),
            EventKind::Output(output) => {
                if output
                    .variables_reference
                    .is_some_and(|id| id.has_children())
                {
                    self.lineage.last_claim_after = Some(self.last_dispatch);
                    self.lineage.disown(output.variables_reference);
                }
                return None;
            }
            EventKind::Unknown(body) if body.event == "output" => {
                self.lineage.last_claim_after = Some(self.last_dispatch);
                self.lineage.variables.blocked = true;
                return None;
            }
            EventKind::Unknown(body) if matches!(body.event.as_str(), "invalidated" | "memory") => {
                self.lineage.revoke();
            }
            _ => return None,
        }
        self.pending.clear();
        Some(Observation::Execution(self.execution(state)))
    }

    pub(super) fn dropped(&mut self, state: &ExecutionState, kind: &DroppedKind) -> Observation {
        self.lineage.last_claim_after = Some(self.last_dispatch);
        match kind {
            DroppedKind::Response {
                request_seq,
                command,
            } => {
                if !self.mutations_clear() {
                    self.lineage.revoke();
                }
                self.lineage.block_issuers(command);
                // The proxy fabricates a failure for the caller, not the adapter.
                self.movements.dropped_reply(*request_seq);
            }
            DroppedKind::Event { event }
                if matches!(
                    event.as_str(),
                    "stopped" | "continued" | "exited" | "terminated" | "thread" | "process"
                ) =>
            {
                self.lineage.revoke();
                self.movements.lost_state(self.last_dispatch);
            }
            DroppedKind::Unidentified => {
                self.lineage.block_all();
                self.movements.lost_state(self.last_dispatch);
            }
            DroppedKind::Event { event } if event == "output" => {
                self.lineage.variables.blocked = true
            }
            DroppedKind::Event { event } if matches!(event.as_str(), "invalidated" | "memory") => {
                self.lineage.revoke()
            }
            DroppedKind::Event { .. } | DroppedKind::Request { .. } => {}
        }
        self.pending.clear();
        Observation::Execution(self.execution(state))
    }

    fn mutations_clear(&self) -> bool {
        self.movements.is_clear() && self.target_writes.is_clear() && self.adapter_writes.is_clear()
    }
}

#[cfg(test)]
mod tests;
