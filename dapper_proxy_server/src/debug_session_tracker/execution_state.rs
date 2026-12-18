// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::RangeBounds;

use dapper_dap_protocol::capabilities::Capabilities;
use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::enums::StoppedReason;
use dapper_dap_protocol::enums::ThreadReason;
use dapper_dap_protocol::events::EventKind;
use dapper_dap_protocol::events::StoppedEventBody;
use dapper_dap_protocol::protocol::Event;
use dapper_dap_protocol::protocol::Request;
use dapper_dap_protocol::protocol::Response;
use dapper_dap_protocol::requests::ContinueArguments;
use dapper_dap_protocol::requests::NextArguments;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_dap_protocol::requests::ReverseContinueArguments;
use dapper_dap_protocol::requests::StepBackArguments;
use dapper_dap_protocol::requests::StepInArguments;
use dapper_dap_protocol::requests::StepOutArguments;
use dapper_dap_protocol::responses::ResponseBody;

use super::drain::Drain;
use crate::observation::Execution;
use crate::observation::StopReason;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingExecutionRequest {
    thread_id: ThreadId,
    single_thread: Option<bool>,
    generation_before_dispatch: u64,
    /// An all-threads stop or exit supersedes the entire reply. A partial stop
    /// supersedes it only for that thread, even when it's the requested thread.
    superseded: bool,
    concurrent_stopped_threads: HashSet<ThreadId>,
    /// A step that might instead belong to a restartFrame dispatched no later
    /// than this backend sequence number, if the resume is rejected.
    deferred_step: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RemainderStatus {
    Running,
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
struct StopInfo {
    thread_id: Option<ThreadId>,
    reason: StoppedReason,
    description: Option<String>,
    additional_information: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum ExecutionStatus {
    Unknown,
    Live {
        running_threads: HashSet<ThreadId>,
        stopped_threads: HashSet<ThreadId>,
        remainder_status: RemainderStatus,
        stop_info: Option<StopInfo>,
    },
    Exited,
}

/// Which thread(s) a read inspects, for checking whether that target was
/// stopped when the read was dispatched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadTarget {
    AllThreads,
    Thread(ThreadId),
    AnyThread,
}

/// Execution snapshot when a read request is dispatched to the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchStamp {
    pub version: u64,
    pub resume_generation: u64,
    pub target_stopped: bool,
    pub resume_in_flight: bool,
}

/// Execution snapshot when a read response arrives from the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyStamp {
    pub version: u64,
    pub resume_generation: u64,
}

impl DispatchStamp {
    /// The stop version this read belongs to when the target was stopped at
    /// dispatch, no move was in flight, and neither execution version nor
    /// resume generation changed before `reply`.
    pub fn attribute(self, reply: &ReplyStamp) -> Option<u64> {
        (self.target_stopped
            && !self.resume_in_flight
            && self.version == reply.version
            && self.resume_generation == reply.resume_generation)
            .then_some(self.version)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Move {
    Goto(ThreadId),
    // DAP names a frame, not its thread. Only infer the thread for step stops.
    RestartFrame { step_thread: Option<ThreadId> },
}

impl Move {
    fn goto_thread(self) -> Option<ThreadId> {
        match self {
            Self::Goto(tid) => Some(tid),
            Self::RestartFrame { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveStop {
    Goto(ThreadId),
    Restart,
    Step(ThreadId),
    AllThreads(Option<ThreadId>),
}

impl MoveStop {
    fn matches(self, movement: Move) -> bool {
        match self {
            Self::Goto(tid) => movement == Move::Goto(tid),
            Self::Restart => matches!(movement, Move::RestartFrame { .. }),
            Self::Step(tid) => {
                matches!(movement, Move::RestartFrame { step_thread: Some(thread) } if thread == tid)
            }
            Self::AllThreads(thread) => {
                thread.is_none() || movement.goto_thread().is_none_or(|tid| Some(tid) == thread)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OutstandingMove {
    movement: Move,
    supersedable_since: Option<u64>,
}

impl OutstandingMove {
    fn new(movement: Move) -> Self {
        Self {
            movement,
            supersedable_since: None,
        }
    }
}

const MAX_PENDING_RESTARTS: usize = 256;

#[derive(Debug, Default, Clone, PartialEq)]
struct Restarts {
    pending: BTreeSet<i64>,
    overflow: Option<Drain>,
    // A pending rejection cannot make two disjoint successes overlap.
    overlap_through: Option<i64>,
    stops: RestartStops,
}

impl Restarts {
    fn in_flight(&self) -> bool {
        !self.pending.is_empty() || self.overflow.is_some()
    }

    fn dispatch(&mut self, request: &Request) {
        let restart = matches!(request.command, RequestCommand::Restart(_));
        let spill = restart && self.pending.len() == MAX_PENDING_RESTARTS;
        if spill && self.overflow.is_none() {
            self.overflow = Some(Drain::new(request.seq));
        }
        if let Some(drain) = &mut self.overflow {
            drain.dispatch(request.seq, spill);
        }
        if restart && !spill {
            self.pending.insert(request.seq.as_i64());
        }
    }
}

// A stopped event has no request ID. Keep the live process intact until a
// restart succeeds, and record which dispatches each piece of evidence follows.
#[derive(Debug, Default, Clone, PartialEq)]
struct RestartStops {
    latest: Option<i64>,
    all: Option<i64>,
    info: Option<i64>,
    threads: HashMap<ThreadId, i64>,
}

impl RestartStops {
    fn record(&mut self, through: i64, stop: &StoppedEventBody) {
        if stop.all_threads_stopped == Some(true) {
            self.threads.clear();
            self.all = Some(through);
        } else if let Some(tid) = stop.thread_id {
            self.threads.insert(tid, through);
        } else {
            return;
        }
        self.latest = Some(through);
        if ExecutionState::is_valid_stopped_event(stop) {
            self.info = Some(through);
        }
    }

    fn retain_since(&self, seq: i64, current: &mut ExecutionStatus) {
        let ExecutionStatus::Live {
            running_threads,
            stopped_threads,
            remainder_status,
            stop_info,
        } = current
        else {
            return;
        };
        if self.info.is_none_or(|id| id < seq) {
            *stop_info = None;
        }
        if self.all.is_some_and(|id| id >= seq) {
            return;
        }
        // An old all-threads stop makes partial stops implicit in `current`.
        // Rebuild from the explicit stops that are still live instead.
        *stopped_threads = self
            .threads
            .iter()
            .filter_map(|(&tid, &through)| (through >= seq).then_some(tid))
            .collect();
        running_threads.clear();
        *remainder_status = RemainderStatus::Running;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExecutionState {
    current: ExecutionStatus,
    pub(crate) pending_execution_requests: HashMap<Seq, PendingExecutionRequest>,
    restarts: Restarts,
    version: u64,
    /// Advances whenever any client dispatches a request that moves the
    /// debuggee, before it is written to the adapter.
    resume_generation: u64,
    /// Moves still waiting for a stop, in backend dispatch order.
    moves: BTreeMap<i64, OutstandingMove>,
    /// If an unanswered move is rejected, its stop can only be reassigned
    /// to an earlier move matching the original evidence.
    early_move_stops: HashMap<i64, MoveStop>,
}

impl Default for ExecutionState {
    fn default() -> Self {
        Self {
            current: ExecutionStatus::Unknown,
            pending_execution_requests: HashMap::new(),
            restarts: Restarts::default(),
            version: 1,
            resume_generation: 0,
            moves: BTreeMap::new(),
            early_move_stops: HashMap::new(),
        }
    }
}

impl ExecutionState {
    pub(crate) fn is_all_running(&self) -> bool {
        match &self.current {
            ExecutionStatus::Live {
                stopped_threads,
                remainder_status,
                ..
            } => stopped_threads.is_empty() && *remainder_status == RemainderStatus::Running,
            _ => false,
        }
    }

    pub(super) fn is_all_stopped(&self) -> bool {
        match &self.current {
            ExecutionStatus::Live {
                running_threads,
                remainder_status,
                ..
            } => running_threads.is_empty() && *remainder_status == RemainderStatus::Stopped,
            _ => false,
        }
    }

    fn any_thread_stopped(&self) -> bool {
        match &self.current {
            ExecutionStatus::Live {
                stopped_threads,
                remainder_status,
                ..
            } => !stopped_threads.is_empty() || *remainder_status == RemainderStatus::Stopped,
            _ => false,
        }
    }

    pub(super) fn is_thread_stopped(&self, thread_id: ThreadId) -> bool {
        match &self.current {
            ExecutionStatus::Live {
                running_threads,
                stopped_threads,
                remainder_status,
                ..
            } => {
                if stopped_threads.contains(&thread_id) {
                    return true;
                }
                if running_threads.contains(&thread_id) {
                    return false;
                }
                *remainder_status == RemainderStatus::Stopped
            }
            _ => false,
        }
    }

    #[cfg(test)]
    fn version(&self) -> u64 {
        self.version
    }

    /// The stamp of a read dispatched now that reads `target`.
    pub(super) fn dispatch_stamp(&self, target: ReadTarget) -> DispatchStamp {
        DispatchStamp {
            version: self.version,
            resume_generation: self.resume_generation,
            target_stopped: match target {
                ReadTarget::AllThreads => self.is_all_stopped(),
                ReadTarget::Thread(thread_id) => self.is_thread_stopped(thread_id),
                ReadTarget::AnyThread => self.any_thread_stopped(),
            },
            resume_in_flight: self
                .pending_execution_requests
                .values()
                .any(|request| !request.superseded)
                || self.restarts.in_flight()
                || !self.moves.is_empty(),
        }
    }

    pub(super) fn reply_stamp(&self) -> ReplyStamp {
        ReplyStamp {
            version: self.version,
            resume_generation: self.resume_generation,
        }
    }

    fn status(&self) -> dapper_session::ExecutionStatus {
        match &self.current {
            ExecutionStatus::Unknown => dapper_session::ExecutionStatus::Unknown,
            ExecutionStatus::Exited => dapper_session::ExecutionStatus::Exited,
            ExecutionStatus::Live { .. } if self.is_all_running() => {
                dapper_session::ExecutionStatus::Running
            }
            ExecutionStatus::Live { .. } => dapper_session::ExecutionStatus::Stopped,
        }
    }

    pub(super) fn observed_execution(&self) -> Execution {
        let stamp = self.dispatch_stamp(ReadTarget::AllThreads);
        let (thread, reason) = match &self.current {
            ExecutionStatus::Live {
                stop_info: Some(info),
                ..
            } => (info.thread_id, StopReason::from_dap(&info.reason)),
            _ => (None, None),
        };
        Execution {
            version: stamp.version,
            generation: stamp.resume_generation,
            status: self.status(),
            thread,
            reason,
            all_stopped: stamp.target_stopped,
            moving: stamp.resume_in_flight,
        }
    }

    pub(super) fn summary(&self) -> dapper_session::VersionedExecutionStateSummary {
        let status = self.status();
        let (thread_id, stop_reason, description, additional_information) = match &self.current {
            ExecutionStatus::Live {
                stop_info: Some(info),
                ..
            } => (
                info.thread_id,
                Some(info.reason.clone()),
                info.description.clone(),
                info.additional_information.clone(),
            ),
            _ => (None, None, None, None),
        };
        dapper_session::VersionedExecutionStateSummary {
            version: self.version,
            state: dapper_session::ExecutionStateSummary {
                status,
                thread_id,
                stop_reason,
                description,
                additional_information,
            },
        }
    }

    fn set_all_running(&mut self) {
        self.restarts.stops.threads.clear();
        for pending in self.pending_execution_requests.values_mut() {
            pending.concurrent_stopped_threads.clear();
        }
        match &mut self.current {
            ExecutionStatus::Live {
                running_threads,
                stopped_threads,
                remainder_status,
                stop_info,
            } => {
                running_threads.clear();
                stopped_threads.clear();
                *remainder_status = RemainderStatus::Running;
                *stop_info = None;
            }
            _ => {
                self.current = ExecutionStatus::Live {
                    running_threads: HashSet::new(),
                    stopped_threads: HashSet::new(),
                    remainder_status: RemainderStatus::Running,
                    stop_info: None,
                };
            }
        }
        self.version += 1;
    }

    fn set_all_running_except(&mut self, preserved_stopped: &HashSet<ThreadId>) {
        if preserved_stopped.is_empty() {
            self.set_all_running();
            return;
        }
        self.restarts
            .stops
            .threads
            .retain(|tid, _| preserved_stopped.contains(tid));
        for pending in self.pending_execution_requests.values_mut() {
            pending
                .concurrent_stopped_threads
                .retain(|tid| preserved_stopped.contains(tid));
        }
        match &mut self.current {
            ExecutionStatus::Live {
                running_threads,
                stopped_threads,
                remainder_status,
                stop_info,
            } => {
                running_threads.clear();
                *stopped_threads = preserved_stopped.clone();
                *remainder_status = RemainderStatus::Running;
                if !stop_info
                    .as_ref()
                    .and_then(|info| info.thread_id)
                    .is_some_and(|tid| preserved_stopped.contains(&tid))
                {
                    *stop_info = None;
                }
            }
            _ => {
                self.current = ExecutionStatus::Live {
                    running_threads: HashSet::new(),
                    stopped_threads: preserved_stopped.clone(),
                    remainder_status: RemainderStatus::Running,
                    stop_info: None,
                };
            }
        }
        self.version += 1;
    }

    fn set_all_stopped(&mut self, stopped: &StoppedEventBody) {
        match &mut self.current {
            ExecutionStatus::Live {
                running_threads,
                stopped_threads,
                remainder_status,
                stop_info,
            } => {
                running_threads.clear();
                stopped_threads.clear();
                if let Some(tid) = stopped.thread_id {
                    stopped_threads.insert(tid);
                }
                *remainder_status = RemainderStatus::Stopped;
                Self::update_stop_info(stop_info, stopped);
            }
            _ => {
                let mut new_stop_info = None;
                Self::update_stop_info(&mut new_stop_info, stopped);
                let mut stopped_threads = HashSet::new();
                if let Some(tid) = stopped.thread_id {
                    stopped_threads.insert(tid);
                }
                self.current = ExecutionStatus::Live {
                    running_threads: HashSet::new(),
                    stopped_threads,
                    remainder_status: RemainderStatus::Stopped,
                    stop_info: new_stop_info,
                };
            }
        }
        self.version += 1;
    }

    pub(super) fn track_request(&mut self, request: &Request) {
        self.restarts.dispatch(request);
        match &request.command {
            RequestCommand::Launch(_) | RequestCommand::Attach(_) => {
                self.pending_execution_requests.clear();
                self.moves.clear();
                self.early_move_stops.clear();
                self.restarts = Restarts::default();
                self.set_all_running();
            }
            RequestCommand::Restart(_) => {}
            RequestCommand::Goto(args) => {
                self.moves.insert(
                    request.seq.as_i64(),
                    OutstandingMove::new(Move::Goto(args.thread_id)),
                );
            }
            RequestCommand::RestartFrame(_) => {
                let step_thread = match &self.current {
                    ExecutionStatus::Live {
                        stopped_threads,
                        remainder_status: RemainderStatus::Running,
                        ..
                    } if stopped_threads.len() == 1 => stopped_threads.iter().next().copied(),
                    ExecutionStatus::Live {
                        stop_info: Some(info),
                        ..
                    } => info.thread_id,
                    _ => None,
                };
                self.moves.insert(
                    request.seq.as_i64(),
                    OutstandingMove::new(Move::RestartFrame { step_thread }),
                );
            }
            RequestCommand::Continue(ContinueArguments {
                thread_id,
                single_thread,
                ..
            })
            | RequestCommand::ReverseContinue(ReverseContinueArguments {
                thread_id,
                single_thread,
                ..
            })
            | RequestCommand::Next(NextArguments {
                thread_id,
                single_thread,
                ..
            })
            | RequestCommand::StepIn(StepInArguments {
                thread_id,
                single_thread,
                ..
            })
            | RequestCommand::StepOut(StepOutArguments {
                thread_id,
                single_thread,
                ..
            })
            | RequestCommand::StepBack(StepBackArguments {
                thread_id,
                single_thread,
                ..
            }) => {
                self.pending_execution_requests.insert(
                    request.seq,
                    PendingExecutionRequest {
                        thread_id: *thread_id,
                        single_thread: *single_thread,
                        generation_before_dispatch: self.resume_generation,
                        superseded: false,
                        concurrent_stopped_threads: HashSet::new(),
                        deferred_step: None,
                    },
                );
            }
            _ => return,
        }
        self.resume_generation += 1;
        tracing::trace!(state = ?self, "Execution state changed");
    }

    pub(super) fn track_response(
        &mut self,
        response: &Response,
        capabilities: Option<&Capabilities>,
    ) {
        let seq = response.request_seq.as_i64();
        if self
            .restarts
            .overflow
            .as_mut()
            .is_some_and(|d| d.answered(response.request_seq))
        {
            // The overflow barrier proves completion, not which process survived.
            self.restarts.overflow = None;
            self.restarts.overlap_through = self.restarts.pending.last().copied();
            self.restarts.stops = RestartStops::default();
            self.forget_membership();
            self.version += 1;
        }
        if let Some(stop) = self.early_move_stops.remove(&seq) {
            if !response.success {
                self.consume_move_stop(stop, ..seq);
            }
            return;
        }
        if !response.success {
            self.moves.remove(&seq);
        } else if let Some(entry) = self.moves.get_mut(&seq) {
            entry.supersedable_since = Some(self.resume_generation);
        }
        // Check pending restart by request_seq before matching ResponseBody: failed,
        // error-body, or oversized restart responses parse as ResponseBody::Unknown,
        // and unmatched restart responses must not clobber a newer pending restart.
        if self.restarts.pending.remove(&seq) {
            let stopped_during_restart = self.restarts.stops.latest.is_some_and(|id| id >= seq);
            if response.success {
                if !stopped_during_restart {
                    self.set_all_running();
                } else {
                    if self
                        .restarts
                        .overlap_through
                        .is_some_and(|through| seq <= through)
                        && self.any_thread_stopped()
                    {
                        // Even the last early stop could belong to the other process.
                        self.forget_membership();
                    } else {
                        self.restarts.stops.retain_since(seq, &mut self.current);
                    }
                    self.version += 1;
                }
                self.restarts.overlap_through = self.restarts.pending.last().copied();
                self.pending_execution_requests
                    .retain(|req_seq, _| req_seq.as_i64() > seq);
                self.moves.retain(|&move_seq, _| move_seq > seq);
                self.early_move_stops.retain(|&move_seq, _| move_seq > seq);
            }
            if !self.restarts.in_flight() {
                self.restarts = Restarts::default();
            }
            tracing::debug!(
                command = %response.command_name(),
                success = response.success,
                stopped_during_restart,
                state = ?self.current,
                "Execution state after restart response"
            );
            tracing::trace!(state = ?self, "Execution state changed");
            return;
        }

        // Not inside the match arms: a failed response's error body parses as
        // `ResponseBody::Unknown`, and its pending entry must still be dropped.
        let pending = self
            .pending_execution_requests
            .remove(&response.request_seq);
        if let Some(pending) = pending.as_ref() {
            if !response.success
                && let Some(last_move) = pending.deferred_step
            {
                self.consume_step(pending.thread_id, last_move, ..seq);
            } else if response.success && !pending.superseded && pending.deferred_step.is_none() {
                // An older resume may succeed before the newer one that was
                // provisionally assigned the step. It explains the same stop.
                if let Some((_, competing)) = self
                    .pending_execution_requests
                    .iter_mut()
                    .filter(|(other, request)| {
                        other.as_i64() > seq
                            && request.thread_id == pending.thread_id
                            && request.deferred_step.is_some()
                    })
                    .min_by_key(|(other, _)| other.as_i64())
                {
                    competing.deferred_step = None;
                }
            }
        }
        match &response.body {
            ResponseBody::Continue(body) => {
                if response.success
                    && let Some(pending) = pending
                {
                    let all_threads_continued = body.all_threads_continued.unwrap_or(true);
                    self.apply_resume(&pending, all_threads_continued);
                    tracing::debug!(
                        command = %response.command_name(),
                        thread_id = pending.thread_id.as_i64(),
                        state = ?self.current,
                        "Execution state changed from response"
                    );
                }
            }
            ResponseBody::ReverseContinue
            | ResponseBody::Next
            | ResponseBody::StepIn
            | ResponseBody::StepOut
            | ResponseBody::StepBack => {
                if response.success
                    && let Some(pending) = pending
                {
                    let supports_single_thread = capabilities.is_some_and(|caps| {
                        caps.supports_single_thread_execution_requests == Some(true)
                    });
                    let all_threads_continued =
                        !supports_single_thread || !pending.single_thread.unwrap_or(false);

                    self.apply_resume(&pending, all_threads_continued);

                    tracing::debug!(
                        command = %response.command_name(),
                        thread_id = pending.thread_id.as_i64(),
                        single_thread = ?pending.single_thread,
                        supports_single_thread,
                        all_threads_continued = all_threads_continued,
                        state = ?self.current,
                        "Execution state changed from response"
                    );
                }
            }
            _ => return,
        }
        tracing::trace!(state = ?self, "Execution state changed");
    }

    fn apply_resume(&mut self, pending: &PendingExecutionRequest, all_threads_continued: bool) {
        self.moves.retain(|_, entry| {
            entry
                .supersedable_since
                .is_none_or(|generation| generation > pending.generation_before_dispatch)
                || (!all_threads_continued
                    && entry.movement.goto_thread() != Some(pending.thread_id))
        });
        if pending.superseded {
            return;
        }
        if all_threads_continued {
            self.set_all_running_except(&pending.concurrent_stopped_threads);
        } else if !pending
            .concurrent_stopped_threads
            .contains(&pending.thread_id)
        {
            self.mark_thread_running(pending.thread_id);
        }
    }

    fn consume_move_stop(&mut self, stop: MoveStop, eligible: impl RangeBounds<i64>) -> bool {
        let mut candidates = self
            .moves
            .range(eligible)
            .rev()
            .filter(|(_, entry)| stop.matches(entry.movement));
        let Some((&seq, entry)) = candidates.next() else {
            return false;
        };
        if entry.supersedable_since.is_none() && candidates.next().is_some() {
            self.early_move_stops.insert(seq, stop);
        }
        self.moves.remove(&seq);
        true
    }

    fn consume_step(
        &mut self,
        tid: ThreadId,
        last_move: i64,
        eligible_resumes: impl RangeBounds<i64>,
    ) -> bool {
        let stop = MoveStop::Step(tid);
        if !self
            .moves
            .range(..=last_move)
            .any(|(_, entry)| stop.matches(entry.movement))
        {
            return false;
        }
        // Each resume can explain at most one step. On rejection, only
        // requests already dispatched when the step arrived can inherit it.
        let competing = self
            .pending_execution_requests
            .iter_mut()
            .filter(|(seq, pending)| {
                pending.thread_id == tid
                    && !pending.superseded
                    && pending.deferred_step.is_none()
                    && eligible_resumes.contains(&seq.as_i64())
            })
            .max_by_key(|(seq, _)| seq.as_i64());
        if let Some((_, pending)) = competing {
            pending.deferred_step = Some(last_move);
            return true;
        }
        self.consume_move_stop(stop, ..=last_move)
    }

    fn track_move_stop(&mut self, stopped: &StoppedEventBody) -> bool {
        let Some(&last_move) = self.moves.keys().next_back() else {
            return false;
        };
        let all_stopped = stopped.all_threads_stopped == Some(true);
        let matched = match (&stopped.reason, stopped.thread_id) {
            (StoppedReason::Goto, Some(tid)) => self.consume_move_stop(MoveStop::Goto(tid), ..),
            (StoppedReason::Other(name), _) if name == "restart" || name == "restartFrame" => {
                self.consume_move_stop(MoveStop::Restart, ..)
            }
            (StoppedReason::Step | StoppedReason::Entry, Some(tid))
                if !all_stopped && self.is_thread_stopped(tid) =>
            {
                self.consume_step(tid, last_move, ..)
            }
            _ => false,
        };
        if !all_stopped {
            return matched;
        }

        // An all-threads stop covers at most one move per thread, including
        // the move already matched by the explicit stop reason.
        let mut seen = HashSet::new();
        if matched {
            seen.insert(if stopped.reason == StoppedReason::Goto {
                stopped.thread_id
            } else {
                None
            });
        }
        let completed: Vec<_> = self
            .moves
            .iter()
            .rev()
            .filter_map(|(&seq, entry)| {
                (entry.supersedable_since.is_some() && seen.insert(entry.movement.goto_thread()))
                    .then_some(seq)
            })
            .collect();
        for seq in completed {
            self.moves.remove(&seq);
        }
        !seen.is_empty() || self.consume_move_stop(MoveStop::AllThreads(stopped.thread_id), ..)
    }

    fn forget_membership(&mut self) {
        self.restarts.stops.threads.clear();
        self.current = ExecutionStatus::Unknown;
        for pending in self.pending_execution_requests.values_mut() {
            pending.concurrent_stopped_threads.clear();
        }
    }

    pub(super) fn track_event(&mut self, event: &Event) {
        match &event.event {
            EventKind::Stopped(stopped) => {
                if let Some(&through) = self.restarts.pending.last() {
                    self.restarts.stops.record(through, stopped);
                }

                let all_stopped = stopped.all_threads_stopped.unwrap_or(false);
                let mut supersedes_resume = self.track_move_stop(stopped);
                for pending in self.pending_execution_requests.values_mut() {
                    if all_stopped {
                        pending.superseded = true;
                    } else if let Some(tid) = stopped.thread_id {
                        let first_stop = pending.concurrent_stopped_threads.insert(tid);
                        supersedes_resume |=
                            first_stop && !pending.superseded && pending.thread_id == tid;
                    }
                }
                if all_stopped {
                    self.set_all_stopped(stopped);
                } else {
                    self.mark_thread_stopped(stopped, supersedes_resume);
                }
            }
            EventKind::Continued(continued) => {
                let all_continued = continued.all_threads_continued.unwrap_or(true);
                if all_continued {
                    self.moves
                        .retain(|_, entry| entry.supersedable_since.is_none());
                    self.set_all_running();
                } else {
                    self.moves.retain(|_, entry| {
                        entry.supersedable_since.is_none()
                            || entry.movement.goto_thread() != Some(continued.thread_id)
                    });
                    self.mark_thread_running(continued.thread_id);
                }
            }
            EventKind::Thread(thread) if thread.reason == ThreadReason::Exited => {
                self.moves
                    .retain(|_, entry| entry.movement.goto_thread() != Some(thread.thread_id));
                self.early_move_stops.retain(|_, stop| {
                    !matches!(stop, MoveStop::Goto(tid) | MoveStop::Step(tid) if *tid == thread.thread_id)
                });
                self.forget_thread(thread.thread_id);
            }
            EventKind::Exited(_) | EventKind::Terminated(_) => {
                self.supersede_pending_requests(|_| true);
                self.moves.clear();
                self.early_move_stops.clear();
                self.restarts.stops.threads.clear();
                self.current = ExecutionStatus::Exited;
                self.version += 1;
            }
            _ => return,
        }
        tracing::trace!(state = ?self, "Execution state changed");
    }

    fn supersede_pending_requests(&mut self, covers: impl Fn(&PendingExecutionRequest) -> bool) {
        self.pending_execution_requests
            .values_mut()
            .filter(|pending| covers(pending))
            .for_each(|pending| pending.superseded = true);
    }

    fn is_valid_stopped_event(stopped: &StoppedEventBody) -> bool {
        if stopped.reason != StoppedReason::Exception {
            return true;
        }
        let Some(description) = stopped.description.as_deref() else {
            return true;
        };
        // Known issues in lldb-dap:
        // Attach to core files could result in spurious stopped events with reason "exception" and description "signal 0" from non crashing threads
        // Attach to running processes with "stopOnEntry": true, could result in spurious stopped events with reason "exception" and description "signal SIGSTOP" for all threads
        !contains_ascii_case_insensitive(description, "signal 0")
            && !contains_ascii_case_insensitive(description, "signal sigstop")
    }

    fn update_stop_info(stop_info: &mut Option<StopInfo>, stopped: &StoppedEventBody) -> bool {
        if Self::is_valid_stopped_event(stopped) {
            let new_info = Some(StopInfo {
                thread_id: stopped.thread_id,
                reason: stopped.reason.clone(),
                description: stopped.description.clone(),
                additional_information: stopped.text.clone(),
            });
            let changed = *stop_info != new_info;
            *stop_info = new_info;
            return changed;
        }
        false
    }

    /// A stop that ends a resume still awaiting its reply is a new stop even
    /// when it looks like the one before: the thread ran in between.
    fn mark_thread_stopped(&mut self, stopped: &StoppedEventBody, supersedes_resume: bool) {
        let Some(tid) = stopped.thread_id else {
            tracing::warn!(
                "Received stopped event without allThreadsStopped=true and without threadId"
            );
            return;
        };
        match &mut self.current {
            ExecutionStatus::Live {
                running_threads,
                stopped_threads,
                remainder_status,
                stop_info,
            } => {
                let removed_running = running_threads.remove(&tid);
                let inserted_stopped =
                    *remainder_status == RemainderStatus::Running && stopped_threads.insert(tid);
                let updated_info = Self::update_stop_info(stop_info, stopped);
                if removed_running || inserted_stopped || updated_info || supersedes_resume {
                    self.version += 1;
                }
            }
            ExecutionStatus::Unknown | ExecutionStatus::Exited => {
                let mut stop_info = None;
                Self::update_stop_info(&mut stop_info, stopped);
                self.current = ExecutionStatus::Live {
                    running_threads: HashSet::new(),
                    stopped_threads: HashSet::from([tid]),
                    remainder_status: RemainderStatus::Running,
                    stop_info,
                };
                self.version += 1;
            }
        }
    }

    fn mark_thread_running(&mut self, thread_id: ThreadId) {
        self.restarts.stops.threads.remove(&thread_id);
        for pending in self.pending_execution_requests.values_mut() {
            pending.concurrent_stopped_threads.remove(&thread_id);
        }
        match &mut self.current {
            ExecutionStatus::Live {
                running_threads,
                stopped_threads,
                remainder_status,
                stop_info,
            } => {
                stopped_threads.remove(&thread_id);
                if *remainder_status == RemainderStatus::Stopped {
                    running_threads.insert(thread_id);
                }
                if (*remainder_status == RemainderStatus::Running && stopped_threads.is_empty())
                    || stop_info
                        .as_ref()
                        .is_some_and(|info| info.thread_id == Some(thread_id))
                {
                    *stop_info = None;
                }
                self.version += 1;
            }
            _ => {
                // unreachable, but we ignore the error instead of calling
                // unreachable!(), just in case someone do crazy things
                // outside of spec. the state remains in the Unknown or Exited
                // state so it's okay
            }
        }
    }

    fn forget_thread(&mut self, thread_id: ThreadId) {
        self.restarts.stops.threads.remove(&thread_id);
        for pending in self.pending_execution_requests.values_mut() {
            pending.concurrent_stopped_threads.remove(&thread_id);
        }
        let ExecutionStatus::Live {
            running_threads,
            stopped_threads,
            stop_info,
            ..
        } = &mut self.current
        else {
            return;
        };
        let was_running = running_threads.remove(&thread_id);
        let was_stopped = stopped_threads.remove(&thread_id);
        let names_thread = stop_info
            .as_ref()
            .is_some_and(|info| info.thread_id == Some(thread_id));
        if names_thread {
            *stop_info = None;
        }
        if was_running || was_stopped || names_thread {
            self.version += 1;
        }
    }
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use dapper_dap_protocol::capabilities::Capabilities;
    use dapper_dap_protocol::data_types::FrameId;
    use dapper_dap_protocol::data_types::Seq;
    use dapper_dap_protocol::data_types::ThreadId;
    use dapper_dap_protocol::enums::StoppedReason;
    use dapper_dap_protocol::events::ContinuedEventBody;
    use dapper_dap_protocol::events::EventKind;
    use dapper_dap_protocol::events::ExitedEventBody;
    use dapper_dap_protocol::events::StoppedEventBody;
    use dapper_dap_protocol::events::ThreadEventBody;
    use dapper_dap_protocol::protocol::Event;
    use dapper_dap_protocol::protocol::Message;
    use dapper_dap_protocol::protocol::Request;
    use dapper_dap_protocol::protocol::Response;
    use dapper_dap_protocol::requests::ContinueArguments;
    use dapper_dap_protocol::requests::GotoArguments;
    use dapper_dap_protocol::requests::LaunchRequestArguments;
    use dapper_dap_protocol::requests::RequestCommand;
    use dapper_dap_protocol::requests::RestartArguments;
    use dapper_dap_protocol::requests::RestartFrameArguments;
    use dapper_dap_protocol::requests::ReverseContinueArguments;
    use dapper_dap_protocol::responses::ContinueResponseBody;
    use dapper_dap_protocol::responses::ResponseBody;

    use super::*;
    use crate::debug_session_tracker::tracker_inner::DebugSessionTrackerInner;

    fn make_test_inner() -> Mutex<DebugSessionTrackerInner> {
        let session_id: dapper_session::SessionId = "test".into();
        Mutex::new(DebugSessionTrackerInner::new(&session_id, 0))
    }

    fn es(inner: &Mutex<DebugSessionTrackerInner>) -> ExecutionState {
        inner.lock().unwrap().execution_state.clone()
    }

    fn track_from(inner: &Mutex<DebugSessionTrackerInner>, message: &Message) {
        let Message::Request(request) = message else {
            panic!("expected request");
        };
        inner.lock().unwrap().execution_state.track_request(request);
    }

    fn track_to(inner: &Mutex<DebugSessionTrackerInner>, message: &Message) {
        let mut guard = inner.lock().unwrap();
        let inner = &mut *guard;
        match message {
            Message::Response(response) => inner
                .execution_state
                .track_response(response, inner.adapter_capabilities.as_ref()),
            Message::Event(event) => inner.execution_state.track_event(event),
            other => panic!("expected response or event, got {:?}", other.message_type()),
        }
    }

    fn advertise_single_thread_execution(inner: &Mutex<DebugSessionTrackerInner>) {
        inner.lock().unwrap().adapter_capabilities = Some(Capabilities {
            supports_single_thread_execution_requests: Some(true),
            ..Default::default()
        });
    }

    fn stop_info(inner: &Mutex<DebugSessionTrackerInner>) -> Option<StopInfo> {
        match &es(inner).current {
            ExecutionStatus::Live { stop_info, .. } => stop_info.clone(),
            _ => None,
        }
    }

    fn breakpoint_stop_info_for(thread_id: Option<ThreadId>) -> Option<StopInfo> {
        Some(StopInfo {
            thread_id,
            reason: StoppedReason::Breakpoint,
            description: None,
            additional_information: None,
        })
    }

    fn stopped(reason: StoppedReason, thread_id: i64, all_threads_stopped: bool) -> Message {
        Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason,
                thread_id: Some(ThreadId(thread_id)),
                all_threads_stopped: Some(all_threads_stopped),
                ..Default::default()
            }),
        })
    }

    fn continue_request(seq: i64, thread_id: i64) -> Message {
        Message::Request(Request {
            seq: Seq(seq),
            command: RequestCommand::Continue(ContinueArguments {
                thread_id: ThreadId(thread_id),
                ..Default::default()
            }),
        })
    }

    fn continue_response(request_seq: i64, all_threads_continued: bool) -> Message {
        Message::Response(Response {
            seq: 200.into(),
            request_seq: Seq(request_seq),
            success: true,
            message: None,
            body: ResponseBody::Continue(ContinueResponseBody {
                all_threads_continued: Some(all_threads_continued),
                ..Default::default()
            }),
        })
    }

    fn restart_request(seq: i64) -> Message {
        Message::Request(Request {
            seq: Seq(seq),
            command: RequestCommand::Restart(None),
        })
    }

    #[test]
    fn removing_rejected_restarts_never_changes_thread_membership() {
        use crate::debug_session_tracker::restart_schedules::Step;
        use crate::debug_session_tracker::restart_schedules::schedules;

        schedules(|steps| {
            for successes in 0..8 {
                for all_stopped in 0..4 {
                    let run = |include_rejections: bool| {
                        let inner = make_test_inner();
                        track_to(&inner, &stopped(StoppedReason::Breakpoint, 3, true));
                        let succeeded = |seq: i64| successes & (1 << (seq - 1)) != 0;
                        for &step in steps {
                            match step {
                                Step::Dispatch(seq) if include_rejections || succeeded(seq) => {
                                    track_from(&inner, &restart_request(seq));
                                }
                                Step::Reply(seq) if include_rejections || succeeded(seq) => {
                                    track_to(
                                        &inner,
                                        &response(seq, succeeded(seq), ResponseBody::Restart),
                                    );
                                }
                                Step::Stop(tid) => {
                                    let all = all_stopped & (1 << (tid - 1)) != 0;
                                    track_to(&inner, &stopped(StoppedReason::Entry, tid, all));
                                }
                                _ => {}
                            }
                        }
                        let state = es(&inner);
                        assert!(!state.dispatch_stamp(ReadTarget::AnyThread).resume_in_flight);
                        state.current
                    };
                    assert_eq!(
                        run(true),
                        run(false),
                        "{steps:?} successes={successes:b} all_stopped={all_stopped:b}"
                    );
                }
            }
        });
    }

    fn restart_events() -> [Message; 7] {
        [
            stopped(StoppedReason::Breakpoint, 1, false),
            stopped(StoppedReason::Step, 2, false),
            stopped(StoppedReason::Entry, 3, true),
            Message::Event(Event {
                seq: Seq(100),
                event: EventKind::Stopped(StoppedEventBody {
                    reason: StoppedReason::Exception,
                    thread_id: Some(ThreadId(2)),
                    description: Some("signal 0".into()),
                    ..Default::default()
                }),
            }),
            Message::Event(Event {
                seq: Seq(100),
                event: EventKind::Continued(Default::default()),
            }),
            Message::Event(Event {
                seq: Seq(101),
                event: EventKind::Continued(ContinuedEventBody {
                    thread_id: ThreadId(2),
                    all_threads_continued: Some(false),
                    ..Default::default()
                }),
            }),
            Message::Event(Event {
                seq: Seq(102),
                event: EventKind::Thread(ThreadEventBody {
                    thread_id: ThreadId(2),
                    reason: ThreadReason::Exited,
                    ..Default::default()
                }),
            }),
        ]
    }

    #[test]
    fn rejecting_restarts_is_equivalent_to_never_dispatching_them() {
        let changes = restart_events();
        for first in &changes {
            for second in &changes {
                for all in [false, true] {
                    let run = |replies: &[i64]| {
                        let inner = make_test_inner();
                        track_from(&inner, &continue_request(9, 3));
                        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, all));
                        for &seq in [10, 11].iter().take(replies.len()) {
                            track_from(&inner, &restart_request(seq));
                        }
                        track_to(&inner, first);
                        track_to(&inner, second);
                        for &seq in replies {
                            track_to(&inner, &response(seq, false, ResponseBody::Restart));
                        }
                        let before = es(&inner);
                        track_to(&inner, &continue_response(9, true));
                        (
                            before.current,
                            before.pending_execution_requests,
                            es(&inner).current,
                        )
                    };
                    let expected = run(&[]);
                    for replies in [&[10][..], &[10, 11], &[11, 10]] {
                        assert_eq!(
                            run(replies),
                            expected,
                            "{all} {first:?} {second:?} {replies:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn moving_the_success_reply_past_early_events_preserves_the_restarted_process() {
        let events = restart_events();
        for first in &events {
            for second in &events {
                for third in &events {
                    let run = |early: bool| {
                        let inner = make_test_inner();
                        track_to(&inner, &stopped(StoppedReason::Breakpoint, 6, true));
                        track_from(&inner, &restart_request(10));
                        let success = response(10, true, ResponseBody::Restart);
                        if early {
                            track_to(&inner, &success);
                        }
                        for event in [first, second, third] {
                            track_to(&inner, event);
                        }
                        if !early {
                            track_to(&inner, &success);
                        }
                        es(&inner).current
                    };
                    assert_eq!(run(false), run(true), "{first:?} {second:?} {third:?}");
                }
            }
        }
    }

    #[test]
    fn the_successful_restart_defines_which_partial_stops_survive() {
        for accepted in [None, Some(10), Some(11)] {
            for order in [[10, 11], [11, 10]] {
                let inner = make_test_inner();
                track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
                track_from(&inner, &restart_request(10));
                track_to(&inner, &stopped(StoppedReason::Entry, 2, false));
                track_from(&inner, &restart_request(11));
                track_to(&inner, &stopped(StoppedReason::Step, 3, false));
                for seq in order {
                    track_to(
                        &inner,
                        &response(seq, accepted == Some(seq), ResponseBody::Restart),
                    );
                }
                let state = es(&inner);
                let attributable = |id| {
                    state
                        .dispatch_stamp(ReadTarget::Thread(ThreadId(id)))
                        .attribute(&state.reply_stamp())
                        .is_some()
                };
                assert_eq!(attributable(1), accepted.is_none());
                assert_eq!(attributable(2), accepted != Some(11));
                assert!(attributable(3));
            }
        }
    }

    #[test]
    fn overlapping_restarts_do_not_merge_threads_across_processes() {
        for replies in [[10, 11], [11, 10]] {
            for stops_before_first_reply in 0..=2 {
                let inner = make_test_inner();
                track_from(&inner, &restart_request(10));
                track_from(&inner, &restart_request(11));
                let stops = [
                    stopped(StoppedReason::Entry, 1, false),
                    stopped(StoppedReason::Entry, 5, false),
                ];
                let (before, after) = stops.split_at(stops_before_first_reply);
                for event in before {
                    track_to(&inner, event);
                }
                track_to(&inner, &response(replies[0], true, ResponseBody::Restart));
                for event in after {
                    track_to(&inner, event);
                }
                let state = es(&inner);
                let stamp = state.dispatch_stamp(ReadTarget::Thread(ThreadId(1)));
                assert_eq!(stamp.attribute(&state.reply_stamp()), None);
                track_to(&inner, &response(replies[1], true, ResponseBody::Restart));
                assert_eq!(es(&inner).current, ExecutionStatus::Unknown);
                track_to(&inner, &stopped(StoppedReason::Breakpoint, 7, false));
                let state = es(&inner);
                let attributable = |id| {
                    state
                        .dispatch_stamp(ReadTarget::Thread(ThreadId(id)))
                        .attribute(&state.reply_stamp())
                };
                assert_eq!(attributable(1), None);
                assert_eq!(attributable(5), None);
                assert_eq!(attributable(7), Some(state.version()));
            }
        }
    }

    #[test]
    fn one_rejection_preserves_the_only_successful_restart_stop() {
        for replies in [[10, 11], [11, 10]] {
            for accepted in [10, 11] {
                let inner = make_test_inner();
                track_from(&inner, &restart_request(10));
                track_from(&inner, &restart_request(11));
                track_to(&inner, &stopped(StoppedReason::Entry, 5, false));
                for seq in replies {
                    track_to(
                        &inner,
                        &response(seq, seq == accepted, ResponseBody::Restart),
                    );
                }
                let state = es(&inner);
                let stamp = state.dispatch_stamp(ReadTarget::Thread(ThreadId(5)));
                assert_eq!(stamp.attribute(&state.reply_stamp()), Some(state.version()));
            }
        }
    }

    #[test]
    fn a_rejected_restart_cannot_link_separate_successes() {
        for all in [false, true] {
            for replies in [[11, 12], [12, 11]] {
                let inner = make_test_inner();
                track_from(&inner, &restart_request(10));
                track_from(&inner, &restart_request(11));
                track_to(&inner, &response(10, true, ResponseBody::Restart));
                track_from(&inner, &restart_request(12));
                track_to(&inner, &stopped(StoppedReason::Entry, 9, all));
                for seq in replies {
                    track_to(&inner, &response(seq, seq == 12, ResponseBody::Restart));
                }
                let state = es(&inner);
                assert!(state.is_thread_stopped(ThreadId(9)));
                assert_eq!(state.is_all_stopped(), all);
            }
        }
    }

    #[test]
    fn losing_a_restart_cannot_leak_membership_after_the_tracked_replies_drain() {
        let inner = make_test_inner();
        let last = MAX_PENDING_RESTARTS as i64 + 1;
        for seq in 1..=last {
            track_from(&inner, &restart_request(seq));
        }
        for seq in 2..=last {
            track_to(&inner, &response(seq, false, ResponseBody::Restart));
        }
        track_from(&inner, &restart_request(last + 1));
        track_to(&inner, &stopped(StoppedReason::Entry, 8, false));
        track_to(&inner, &stopped(StoppedReason::Entry, 9, false));
        track_to(&inner, &response(1, true, ResponseBody::Restart));
        track_to(&inner, &response(last + 1, true, ResponseBody::Restart));
        assert_eq!(attributed_stop(&inner), None);
        track_to(&inner, &stopped(StoppedReason::Entry, 10, true));
        assert!(attributed_stop(&inner).is_some());
    }

    #[test]
    fn a_third_restart_cannot_inherit_a_stop_before_its_dispatch() {
        let inner = make_test_inner();
        track_from(&inner, &restart_request(10));
        track_from(&inner, &restart_request(11));
        track_to(&inner, &stopped(StoppedReason::Entry, 1, true));
        track_to(&inner, &response(10, true, ResponseBody::Restart));
        track_from(&inner, &restart_request(12));
        track_to(&inner, &response(12, true, ResponseBody::Restart));
        track_to(&inner, &response(11, false, ResponseBody::Restart));
        assert!(es(&inner).is_all_running());
    }

    #[test]
    fn a_late_resume_cannot_restore_threads_from_an_overlapping_restart() {
        let inner = make_test_inner();
        track_from(&inner, &restart_request(10));
        track_from(&inner, &restart_request(11));
        track_from(&inner, &continue_request(12, 3));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, false));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, false));
        track_to(&inner, &response(10, true, ResponseBody::Restart));
        track_to(&inner, &stopped(StoppedReason::Entry, 5, false));
        track_to(&inner, &response(11, true, ResponseBody::Restart));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 7, false));
        track_to(&inner, &continue_response(12, true));
        let state = es(&inner);
        assert!(!state.is_thread_stopped(ThreadId(1)));
        assert!(!state.is_thread_stopped(ThreadId(2)));
        assert!(!state.is_thread_stopped(ThreadId(5)));
        assert!(state.is_thread_stopped(ThreadId(7)));
    }

    #[test]
    fn distinct_partial_stops_during_one_restart_accumulate() {
        let inner = make_test_inner();
        track_from(&inner, &restart_request(10));
        track_to(&inner, &stopped(StoppedReason::Entry, 1, false));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 5, false));
        track_to(&inner, &response(10, true, ResponseBody::Restart));
        let state = es(&inner);
        assert!(state.is_thread_stopped(ThreadId(1)));
        assert!(state.is_thread_stopped(ThreadId(5)));
    }

    #[test]
    fn partial_stop_during_restart_replaces_previous_thread_membership() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, true));
        track_from(&inner, &restart_request(1));
        track_to(&inner, &stopped(StoppedReason::Entry, 1, false));
        track_to(&inner, &response(1, true, ResponseBody::Restart));
        let state = es(&inner);
        let attributable = |id| {
            state
                .dispatch_stamp(ReadTarget::Thread(ThreadId(id)))
                .attribute(&state.reply_stamp())
        };
        assert_eq!(attributable(1), Some(state.version()));
        assert_eq!(attributable(2), None);
        assert!(!state.is_all_stopped());
    }

    #[test]
    fn a_late_continue_reply_cannot_restore_pre_restart_threads() {
        let inner = make_test_inner();
        track_from(&inner, &continue_request(1, 1));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, false));
        track_from(&inner, &restart_request(2));
        track_to(&inner, &stopped(StoppedReason::Entry, 1, false));
        track_to(&inner, &continue_response(1, true));
        track_to(&inner, &response(2, true, ResponseBody::Restart));
        let state = es(&inner);
        assert!(state.is_thread_stopped(ThreadId(1)));
        assert!(!state.is_thread_stopped(ThreadId(2)));
    }

    #[test]
    fn a_restart_reply_cannot_retire_a_resume_dispatched_for_the_new_stop() {
        for resume_replies_first in [false, true] {
            let inner = make_test_inner();
            track_from(&inner, &continue_request(1, 1));
            track_from(&inner, &restart_request(2));
            track_to(&inner, &stopped(StoppedReason::Entry, 1, true));
            track_from(&inner, &continue_request(3, 1));
            let restart = response(2, true, ResponseBody::Restart);
            let resume = continue_response(3, true);
            if resume_replies_first {
                track_to(&inner, &resume);
                track_to(&inner, &restart);
            } else {
                track_to(&inner, &restart);
                assert!(
                    es(&inner)
                        .dispatch_stamp(ReadTarget::AllThreads)
                        .resume_in_flight
                );
                track_to(&inner, &resume);
            }
            assert!(es(&inner).is_all_running());
            assert!(es(&inner).pending_execution_requests.is_empty());
        }
    }

    #[test]
    fn test_execution_state_initial() {
        let state = ExecutionState::default();
        assert_eq!(state.current, ExecutionStatus::Unknown);
        assert!(!state.is_all_stopped());
    }

    #[test]
    fn test_execution_state_after_launch() {
        let inner = make_test_inner();

        let request = Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        };

        track_from(&inner, &Message::Request(request));
        assert!(es(&inner).is_all_running());
        assert!(!es(&inner).is_all_stopped());
    }

    #[test]
    fn test_execution_state_stopped_event() {
        let inner = make_test_inner();

        let event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };

        track_to(&inner, &Message::Event(event));
        assert!(es(&inner).is_all_stopped());
    }

    #[test]
    fn test_execution_state_continued_event() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));
        assert!(es(&inner).is_all_stopped());

        let continued_event = Event {
            seq: 101.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: 1.into(),
                all_threads_continued: None,
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(continued_event));
        assert!(es(&inner).is_all_running());
        assert!(!es(&inner).is_all_stopped());
    }

    #[test]
    fn test_execution_state_exited_event() {
        let inner = make_test_inner();

        let event = Event {
            seq: 100.into(),
            event: EventKind::Exited(ExitedEventBody {
                exit_code: 0,
                ..Default::default()
            }),
        };

        track_to(&inner, &Message::Event(event));
        assert_eq!(es(&inner).current, ExecutionStatus::Exited);
        assert!(!es(&inner).is_all_stopped());
    }

    #[test]
    fn test_execution_state_terminated_event() {
        let inner = make_test_inner();

        let event = Event {
            seq: 100.into(),
            event: EventKind::Terminated(None),
        };

        track_to(&inner, &Message::Event(event));
        assert_eq!(es(&inner).current, ExecutionStatus::Exited);
    }

    #[test]
    fn test_partial_stop() {
        let inner = make_test_inner();

        let launch_request = Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(launch_request));

        let event1 = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(event1));
        assert_eq!(
            es(&inner).current,
            ExecutionStatus::Live {
                running_threads: HashSet::new(),
                stopped_threads: HashSet::from([1.into()]),
                remainder_status: RemainderStatus::Running,
                stop_info: breakpoint_stop_info_for(Some(1.into())),
            }
        );

        let event2 = Event {
            seq: 101.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(3.into()),
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(event2));
        assert_eq!(
            es(&inner).current,
            ExecutionStatus::Live {
                running_threads: HashSet::new(),
                stopped_threads: HashSet::from([1.into(), 3.into()]),
                remainder_status: RemainderStatus::Running,
                stop_info: breakpoint_stop_info_for(Some(3.into())),
            }
        );
    }

    #[test]
    fn test_partial_continue() {
        let inner = make_test_inner();

        let launch_request = Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(launch_request));

        let stop1 = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stop1));

        let stop2 = Event {
            seq: 101.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(3.into()),
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stop2));
        assert_eq!(
            es(&inner).current,
            ExecutionStatus::Live {
                running_threads: HashSet::new(),
                stopped_threads: HashSet::from([1.into(), 3.into()]),
                remainder_status: RemainderStatus::Running,
                stop_info: breakpoint_stop_info_for(Some(3.into())),
            }
        );

        let cont = Event {
            seq: 102.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: 1.into(),
                all_threads_continued: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(cont));
        assert_eq!(
            es(&inner).current,
            ExecutionStatus::Live {
                running_threads: HashSet::new(),
                stopped_threads: HashSet::from([3.into()]),
                remainder_status: RemainderStatus::Running,
                stop_info: breakpoint_stop_info_for(Some(3.into())),
            }
        );
    }

    #[test]
    fn test_all_continued_clears_stopped_set() {
        let inner = make_test_inner();

        let launch_request = Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(launch_request));

        let stop1 = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stop1));

        let stop2 = Event {
            seq: 101.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(3.into()),
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stop2));
        assert_eq!(
            es(&inner).current,
            ExecutionStatus::Live {
                running_threads: HashSet::new(),
                stopped_threads: HashSet::from([1.into(), 3.into()]),
                remainder_status: RemainderStatus::Running,
                stop_info: breakpoint_stop_info_for(Some(3.into())),
            }
        );

        let cont = Event {
            seq: 102.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: 1.into(),
                all_threads_continued: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(cont));
        assert!(es(&inner).is_all_running());
    }

    #[test]
    fn test_all_stopped_then_continue_single_thread_keeps_others_stopped() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));
        assert!(es(&inner).is_all_stopped());

        let continued_event = Event {
            seq: 101.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: 1.into(),
                all_threads_continued: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(continued_event));

        let state = es(&inner);
        assert_eq!(
            state.current,
            ExecutionStatus::Live {
                running_threads: HashSet::from([1.into()]),
                stopped_threads: HashSet::new(),
                remainder_status: RemainderStatus::Stopped,
                stop_info: None,
            }
        );
        assert!(!state.is_thread_stopped(1.into()));
        assert!(state.is_thread_stopped(2.into()));
        assert!(state.is_thread_stopped(99.into()));
        assert!(!state.is_all_stopped());
        assert!(state.any_thread_stopped());
    }

    #[test]
    fn test_all_stopped_then_continue_multiple_threads_sequentially() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));

        let cont1 = Event {
            seq: 101.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: 1.into(),
                all_threads_continued: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(cont1));

        let cont2 = Event {
            seq: 102.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: 2.into(),
                all_threads_continued: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(cont2));

        let state = es(&inner);
        assert_eq!(
            state.current,
            ExecutionStatus::Live {
                running_threads: HashSet::from([1.into(), 2.into()]),
                stopped_threads: HashSet::new(),
                remainder_status: RemainderStatus::Stopped,
                stop_info: None,
            }
        );
        assert!(!state.is_thread_stopped(1.into()));
        assert!(!state.is_thread_stopped(2.into()));
        assert!(state.is_thread_stopped(3.into()));
    }

    #[test]
    fn test_partial_stop_then_all_stop_then_partial_continue() {
        let inner = make_test_inner();

        let launch_request = Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(launch_request));

        let partial_stop = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(partial_stop));
        assert_eq!(
            es(&inner).current,
            ExecutionStatus::Live {
                running_threads: HashSet::new(),
                stopped_threads: HashSet::from([1.into()]),
                remainder_status: RemainderStatus::Running,
                stop_info: breakpoint_stop_info_for(Some(1.into())),
            }
        );

        let all_stop = Event {
            seq: 101.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(2.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(all_stop));
        assert!(es(&inner).is_all_stopped());

        let partial_cont = Event {
            seq: 102.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: 5.into(),
                all_threads_continued: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(partial_cont));

        let state = es(&inner);
        assert!(!state.is_thread_stopped(5.into()));
        assert!(state.is_thread_stopped(1.into()));
        assert!(state.is_thread_stopped(2.into()));
        assert!(state.any_thread_stopped());
        assert!(!state.is_all_stopped());
    }

    #[test]
    fn test_continue_request_response_transitions_to_running() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));
        assert!(es(&inner).is_all_stopped());

        let continue_request = Request {
            seq: 10.into(),
            command: RequestCommand::Continue(ContinueArguments {
                thread_id: 1.into(),
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(continue_request));

        let continue_response = Response {
            seq: 200.into(),
            request_seq: 10.into(),
            success: true,
            message: None,
            body: ResponseBody::Continue(ContinueResponseBody {
                all_threads_continued: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Response(continue_response));

        assert!(es(&inner).is_all_running());
        assert!(!es(&inner).is_all_stopped());
    }

    #[test]
    fn test_failed_continue_response_does_not_transition_state() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));
        assert!(es(&inner).is_all_stopped());

        let continue_request = Request {
            seq: 10.into(),
            command: RequestCommand::Continue(ContinueArguments {
                thread_id: 1.into(),
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(continue_request));

        let failed_response = Response {
            seq: 200.into(),
            request_seq: 10.into(),
            success: false,
            message: Some("Thread not found".to_string()),
            body: ResponseBody::Continue(ContinueResponseBody {
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Response(failed_response));

        assert!(es(&inner).is_all_stopped());
    }

    #[test]
    fn test_continue_response_partial_threads_continued() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));

        let continue_request = Request {
            seq: 10.into(),
            command: RequestCommand::Continue(ContinueArguments {
                thread_id: 1.into(),
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(continue_request));

        let continue_response = Response {
            seq: 200.into(),
            request_seq: 10.into(),
            success: true,
            message: None,
            body: ResponseBody::Continue(ContinueResponseBody {
                all_threads_continued: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Response(continue_response));

        let state = es(&inner);
        assert!(!state.is_thread_stopped(1.into()));
        assert!(state.is_thread_stopped(2.into()));
        assert!(state.any_thread_stopped());
        assert!(!state.is_all_stopped());
    }

    #[test]
    fn test_stop_before_continue_response_is_not_overwritten() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(&inner, &continue_request(10, 1));
        track_to(&inner, &stopped(StoppedReason::Pause, 1, true));
        track_to(&inner, &continue_response(10, true));

        assert!(
            es(&inner).is_all_stopped(),
            "a continue response arriving after the next stop must not resume the debuggee"
        );
        assert_eq!(
            stop_info(&inner).map(|info| info.reason),
            Some(StoppedReason::Pause)
        );
        assert!(es(&inner).pending_execution_requests.is_empty());
    }

    #[test]
    fn test_exit_before_continue_response_is_not_overwritten() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(&inner, &continue_request(10, 1));
        track_to(
            &inner,
            &Message::Event(Event {
                seq: 101.into(),
                event: EventKind::Exited(ExitedEventBody {
                    exit_code: 0,
                    ..Default::default()
                }),
            }),
        );
        track_to(&inner, &continue_response(10, true));

        assert_eq!(es(&inner).current, ExecutionStatus::Exited);
    }

    #[test]
    fn test_stop_of_another_thread_does_not_supersede_continue() {
        let inner = make_test_inner();
        track_from(
            &inner,
            &Message::Request(Request {
                seq: 1.into(),
                command: RequestCommand::Launch(LaunchRequestArguments::default()),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, false));
        track_from(&inner, &continue_request(10, 1));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, false));
        track_to(&inner, &continue_response(10, false));

        let state = es(&inner);
        assert!(!state.is_thread_stopped(1.into()));
        assert!(state.is_thread_stopped(2.into()));
    }

    #[test]
    fn test_step_responses_transition_to_running() {
        let thread_id = ThreadId(1);
        for (command, body) in [
            (
                RequestCommand::Next(NextArguments {
                    thread_id,
                    ..Default::default()
                }),
                ResponseBody::Next,
            ),
            (
                RequestCommand::StepIn(StepInArguments {
                    thread_id,
                    ..Default::default()
                }),
                ResponseBody::StepIn,
            ),
            (
                RequestCommand::StepOut(StepOutArguments {
                    thread_id,
                    ..Default::default()
                }),
                ResponseBody::StepOut,
            ),
            (
                RequestCommand::StepBack(StepBackArguments {
                    thread_id,
                    ..Default::default()
                }),
                ResponseBody::StepBack,
            ),
        ] {
            let command_name = body.command_name().to_string();
            let inner = make_test_inner();
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            track_from(
                &inner,
                &Message::Request(Request {
                    seq: Seq(10),
                    command,
                }),
            );
            track_to(
                &inner,
                &Message::Response(Response {
                    seq: 200.into(),
                    request_seq: Seq(10),
                    success: true,
                    message: None,
                    body,
                }),
            );

            assert!(
                es(&inner).is_all_running(),
                "a {command_name} response should mark the debuggee running"
            );
        }
    }

    #[test]
    fn test_step_stop_before_next_response_is_not_overwritten() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(10),
                command: RequestCommand::Next(NextArguments {
                    thread_id: ThreadId(1),
                    ..Default::default()
                }),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Step, 1, true));
        track_to(
            &inner,
            &Message::Response(Response {
                seq: 200.into(),
                request_seq: Seq(10),
                success: true,
                message: None,
                body: ResponseBody::Next,
            }),
        );

        assert!(es(&inner).is_all_stopped());
        assert_eq!(
            stop_info(&inner).map(|info| info.reason),
            Some(StoppedReason::Step)
        );
    }

    #[test]
    fn test_reverse_continue_request_tracked() {
        let inner = make_test_inner();

        let request = Request {
            seq: 10.into(),
            command: RequestCommand::ReverseContinue(ReverseContinueArguments {
                thread_id: 1.into(),
                single_thread: Some(true),
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(request));

        let state = es(&inner);
        assert!(state.pending_execution_requests.contains_key(&Seq(10)));
        let pending = state.pending_execution_requests.get(&Seq(10)).unwrap();
        assert_eq!(pending.thread_id, ThreadId(1));
        assert_eq!(pending.single_thread, Some(true));
    }

    #[test]
    fn test_reverse_continue_without_single_thread_support_continues_all() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));
        assert!(es(&inner).is_all_stopped());

        let request = Request {
            seq: 10.into(),
            command: RequestCommand::ReverseContinue(ReverseContinueArguments {
                thread_id: 1.into(),
                single_thread: Some(true),
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(request));

        let response = Response {
            seq: 200.into(),
            request_seq: 10.into(),
            success: true,
            message: None,
            body: ResponseBody::ReverseContinue,
        };
        track_to(&inner, &Message::Response(response));

        assert!(es(&inner).is_all_running());
    }

    #[test]
    fn test_reverse_continue_with_single_thread_support_but_single_thread_false() {
        let inner = make_test_inner();
        advertise_single_thread_execution(&inner);

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));

        let request = Request {
            seq: 10.into(),
            command: RequestCommand::ReverseContinue(ReverseContinueArguments {
                thread_id: 1.into(),
                single_thread: Some(false),
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(request));

        let response = Response {
            seq: 200.into(),
            request_seq: 10.into(),
            success: true,
            message: None,
            body: ResponseBody::ReverseContinue,
        };
        track_to(&inner, &Message::Response(response));

        assert!(es(&inner).is_all_running());
    }

    #[test]
    fn test_reverse_continue_with_single_thread_support_and_single_thread_true() {
        let inner = make_test_inner();
        advertise_single_thread_execution(&inner);

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));

        let request = Request {
            seq: 10.into(),
            command: RequestCommand::ReverseContinue(ReverseContinueArguments {
                thread_id: 1.into(),
                single_thread: Some(true),
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(request));

        let response = Response {
            seq: 200.into(),
            request_seq: 10.into(),
            success: true,
            message: None,
            body: ResponseBody::ReverseContinue,
        };
        track_to(&inner, &Message::Response(response));

        let state = es(&inner);
        assert!(!state.is_thread_stopped(1.into()));
        assert!(state.is_thread_stopped(2.into()));
        assert!(state.any_thread_stopped());
    }

    #[test]
    fn test_reverse_continue_failed_response_does_not_change_state() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));
        assert!(es(&inner).is_all_stopped());

        let request = Request {
            seq: 10.into(),
            command: RequestCommand::ReverseContinue(ReverseContinueArguments {
                thread_id: 1.into(),
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(request));

        let response = Response {
            seq: 200.into(),
            request_seq: 10.into(),
            success: false,
            message: Some("Reverse debugging not supported".to_string()),
            body: ResponseBody::ReverseContinue,
        };
        track_to(&inner, &Message::Response(response));

        assert!(es(&inner).is_all_stopped());
    }

    #[test]
    fn test_failed_reverse_continue_with_error_body_drops_pending_request() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(
            &inner,
            &Message::Request(Request {
                seq: 10.into(),
                command: RequestCommand::ReverseContinue(ReverseContinueArguments {
                    thread_id: 1.into(),
                    ..Default::default()
                }),
            }),
        );
        let response: Response = serde_json::from_value(serde_json::json!({
            "request_seq": 10,
            "success": false,
            "command": "reverseContinue",
            "message": "Reverse debugging not supported",
            "body": { "error": { "id": 1, "format": "Reverse debugging not supported" } },
        }))
        .expect("should parse an error response");
        assert!(
            matches!(response.body, ResponseBody::Unknown(_)),
            "an error body doesn't fit the unit `reverseContinue` variant"
        );
        track_to(&inner, &Message::Response(response));

        assert!(es(&inner).pending_execution_requests.is_empty());
        assert!(es(&inner).is_all_stopped());
    }

    #[test]
    fn test_restart_response_resets_to_running_and_clears_pending() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));
        assert!(es(&inner).is_all_stopped());

        let continue_request = Request {
            seq: 10.into(),
            command: RequestCommand::Continue(ContinueArguments {
                thread_id: 1.into(),
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(continue_request));
        assert!(!es(&inner).pending_execution_requests.is_empty());

        let restart_request = Request {
            seq: 20.into(),
            command: RequestCommand::Restart(Some(RestartArguments {
                ..Default::default()
            })),
        };
        track_from(&inner, &Message::Request(restart_request));

        let restart_response = Response {
            seq: 200.into(),
            request_seq: 20.into(),
            success: true,
            message: None,
            body: ResponseBody::Restart,
        };
        track_to(&inner, &Message::Response(restart_response));

        assert!(es(&inner).is_all_running());
        assert!(es(&inner).pending_execution_requests.is_empty());
    }

    #[test]
    fn test_failed_restart_response_does_not_change_state() {
        let inner = make_test_inner();

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));
        assert!(es(&inner).is_all_stopped());

        let restart_response = Response {
            seq: 200.into(),
            request_seq: 20.into(),
            success: false,
            message: Some("Restart not supported".to_string()),
            body: ResponseBody::Restart,
        };
        track_to(&inner, &Message::Response(restart_response));

        assert!(es(&inner).is_all_stopped());
    }

    #[test]
    fn test_restart_with_stopped_event_before_response_preserves_stopped_state() {
        let inner = make_test_inner();

        let launch_request = Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(launch_request));
        assert!(es(&inner).is_all_running());

        let restart_request = Request {
            seq: 10.into(),
            command: RequestCommand::Restart(Some(RestartArguments {
                ..Default::default()
            })),
        };
        track_from(&inner, &Message::Request(restart_request));

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Entry,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));
        assert!(es(&inner).is_all_stopped());

        let restart_response = Response {
            seq: 200.into(),
            request_seq: 10.into(),
            success: true,
            message: None,
            body: ResponseBody::Restart,
        };
        track_to(&inner, &Message::Response(restart_response));

        assert!(es(&inner).is_all_stopped());
        assert!(!es(&inner).is_all_running());
    }

    #[test]
    fn test_restart_with_partial_stopped_event_before_response() {
        let inner = make_test_inner();

        let launch_request = Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        };
        track_from(&inner, &Message::Request(launch_request));

        let restart_request = Request {
            seq: 10.into(),
            command: RequestCommand::Restart(Some(RestartArguments {
                ..Default::default()
            })),
        };
        track_from(&inner, &Message::Request(restart_request));

        let stopped_event = Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(1.into()),
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        };
        track_to(&inner, &Message::Event(stopped_event));

        let restart_response = Response {
            seq: 200.into(),
            request_seq: 10.into(),
            success: true,
            message: None,
            body: ResponseBody::Restart,
        };
        track_to(&inner, &Message::Response(restart_response));

        assert_eq!(
            es(&inner).current,
            ExecutionStatus::Live {
                running_threads: HashSet::new(),
                stopped_threads: HashSet::from([1.into()]),
                remainder_status: RemainderStatus::Running,
                stop_info: breakpoint_stop_info_for(Some(1.into())),
            }
        );
        assert!(!es(&inner).is_all_running());
    }

    #[test]
    fn test_is_valid_stopped_event() {
        let stopped = StoppedEventBody {
            reason: StoppedReason::Exception,
            description: Some("signal 0".to_string()),
            ..Default::default()
        };
        assert!(!ExecutionState::is_valid_stopped_event(&stopped));

        let stopped = StoppedEventBody {
            reason: StoppedReason::Exception,
            description: Some("signal SIGSEGV".to_string()),
            ..Default::default()
        };
        assert!(ExecutionState::is_valid_stopped_event(&stopped));

        let stopped = StoppedEventBody {
            reason: StoppedReason::Exception,
            description: Some("signal SIGSTOP".to_string()),
            ..Default::default()
        };
        assert!(!ExecutionState::is_valid_stopped_event(&stopped));

        let stopped = StoppedEventBody {
            reason: StoppedReason::Breakpoint,
            description: Some("breakpoint 2.1".to_string()),
            ..Default::default()
        };
        assert!(ExecutionState::is_valid_stopped_event(&stopped));

        let stopped = StoppedEventBody {
            reason: StoppedReason::Step,
            description: Some("step over".to_string()),
            ..Default::default()
        };
        assert!(ExecutionState::is_valid_stopped_event(&stopped));
    }

    #[test]
    fn test_stop_info_set_on_valid_stopped_event() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);

        let event = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(5)),
                description: Some("hit breakpoint".to_string()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &event);

        let info = stop_info(&inner).expect("should have stop_info");
        assert_eq!(info.thread_id, Some(ThreadId(5)));
        assert_eq!(info.reason, StoppedReason::Breakpoint);
        assert_eq!(info.description, Some("hit breakpoint".to_string()));
    }

    #[test]
    fn test_stop_info_not_set_on_spurious_event() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);

        let valid_event = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Exception,
                thread_id: Some(ThreadId(1)),
                description: Some("signal SIGSEGV".to_string()),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &valid_event);
        assert!(stop_info(&inner).is_some());

        let spurious_event = Message::Event(Event {
            seq: 101.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Exception,
                thread_id: Some(ThreadId(2)),
                description: Some("signal 0".to_string()),
                ..Default::default()
            }),
        });
        track_to(&inner, &spurious_event);

        let info = stop_info(&inner).expect("should still have original");
        assert_eq!(info.description, Some("signal SIGSEGV".to_string()));
    }

    #[test]
    fn test_stop_info_cleared_on_set_all_running() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);

        let event = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &event);
        assert!(stop_info(&inner).is_some());

        inner.lock().unwrap().execution_state.set_all_running();
        assert!(stop_info(&inner).is_none());
    }

    #[test]
    fn test_stop_info_cleared_on_continue() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);

        let stopped = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &stopped);
        assert!(stop_info(&inner).is_some());

        let continue_req = Message::Request(Request {
            seq: Seq(10),
            command: RequestCommand::Continue(ContinueArguments {
                thread_id: ThreadId(1),
                ..Default::default()
            }),
        });
        track_from(&inner, &continue_req);

        let continue_resp = Message::Response(Response {
            seq: 200.into(),
            request_seq: Seq(10),
            success: true,
            message: None,
            body: ResponseBody::Continue(ContinueResponseBody {
                all_threads_continued: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &continue_resp);

        assert!(
            stop_info(&inner).is_none(),
            "stop_info should be cleared after continue"
        );
        assert!(es(&inner).is_all_running());
    }

    #[test]
    fn test_stop_info_cleared_on_exited() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);

        let stopped = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &stopped);
        assert!(stop_info(&inner).is_some());

        let exited = Message::Event(Event {
            seq: 101.into(),
            event: EventKind::Exited(ExitedEventBody {
                exit_code: 0,
                ..Default::default()
            }),
        });
        track_to(&inner, &exited);

        assert!(
            stop_info(&inner).is_none(),
            "stop_info should be cleared on exit"
        );
        assert_eq!(es(&inner).current, ExecutionStatus::Exited);
    }

    #[test]
    fn test_stop_info_preserved_on_single_thread_resume() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);

        let stopped = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &stopped);
        assert!(stop_info(&inner).is_some());

        let continued = Message::Event(Event {
            seq: 101.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: ThreadId(2),
                all_threads_continued: Some(false),
                ..Default::default()
            }),
        });
        track_to(&inner, &continued);

        assert!(
            stop_info(&inner).is_some(),
            "stop_info should be preserved when only a single thread resumes"
        );
    }

    #[test]
    fn test_stop_info_cleared_when_last_stopped_thread_resumes() {
        let inner = make_test_inner();
        track_from(
            &inner,
            &Message::Request(Request {
                seq: 1.into(),
                command: RequestCommand::Launch(LaunchRequestArguments::default()),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, false));
        track_to(
            &inner,
            &Message::Event(Event {
                seq: 101.into(),
                event: EventKind::Continued(ContinuedEventBody {
                    thread_id: ThreadId(1),
                    all_threads_continued: Some(false),
                    ..Default::default()
                }),
            }),
        );

        let summary = es(&inner).summary().state;
        assert_eq!(summary.status, dapper_session::ExecutionStatus::Running);
        assert_eq!(summary.stop_reason, None);
    }

    #[test]
    fn test_stop_info_cleared_when_its_thread_resumes_while_others_stay_stopped() {
        let inner = make_test_inner();
        track_from(
            &inner,
            &Message::Request(Request {
                seq: 1.into(),
                command: RequestCommand::Launch(LaunchRequestArguments::default()),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, false));
        track_to(&inner, &stopped(StoppedReason::Step, 2, false));
        track_to(
            &inner,
            &Message::Event(Event {
                seq: 102.into(),
                event: EventKind::Continued(ContinuedEventBody {
                    thread_id: ThreadId(2),
                    all_threads_continued: Some(false),
                    ..Default::default()
                }),
            }),
        );

        let state = es(&inner);
        assert!(state.is_thread_stopped(1.into()));
        assert_eq!(
            state.summary().state.stop_reason,
            None,
            "the recorded reason described thread 2, which resumed"
        );
    }

    #[test]
    fn test_thread_exit_forgets_the_thread() {
        let thread_exited = |thread_id| {
            Message::Event(Event {
                seq: 101.into(),
                event: EventKind::Thread(ThreadEventBody {
                    reason: ThreadReason::Exited,
                    thread_id: ThreadId(thread_id),
                    ..Default::default()
                }),
            })
        };
        let inner = make_test_inner();
        track_from(
            &inner,
            &Message::Request(Request {
                seq: 1.into(),
                command: RequestCommand::Launch(LaunchRequestArguments::default()),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 5, false));
        let version_before = version(&inner);

        track_to(&inner, &thread_exited(7));
        assert!(es(&inner).is_thread_stopped(5.into()));
        assert!(stop_info(&inner).is_some());
        assert_eq!(
            version(&inner),
            version_before,
            "an untracked thread exiting is not a state change"
        );

        track_to(&inner, &thread_exited(5));
        let summary = es(&inner).summary().state;
        assert_eq!(summary.status, dapper_session::ExecutionStatus::Running);
        assert_eq!(summary.stop_reason, None);
    }

    #[test]
    fn test_partial_stop_without_thread_id_records_no_stop_info() {
        let inner = make_test_inner();
        track_from(
            &inner,
            &Message::Request(Request {
                seq: 1.into(),
                command: RequestCommand::Launch(LaunchRequestArguments::default()),
            }),
        );
        track_to(
            &inner,
            &Message::Event(Event {
                seq: 100.into(),
                event: EventKind::Stopped(StoppedEventBody {
                    reason: StoppedReason::Breakpoint,
                    all_threads_stopped: Some(false),
                    ..Default::default()
                }),
            }),
        );

        let summary = es(&inner).summary().state;
        assert_eq!(summary.status, dapper_session::ExecutionStatus::Running);
        assert_eq!(summary.stop_reason, None);
    }

    fn version(inner: &Mutex<DebugSessionTrackerInner>) -> u64 {
        es(inner).version()
    }

    #[test]
    fn test_version_starts_at_one() {
        let inner = make_test_inner();
        assert_eq!(version(&inner), 1);
    }

    #[test]
    fn test_version_increments_on_stopped() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);
        let v_after_launch = version(&inner);

        let stopped = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &stopped);
        assert!(
            version(&inner) > v_after_launch,
            "version should increment after stopped event"
        );
    }

    #[test]
    fn test_version_increments_on_continued() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);

        let stopped = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &stopped);
        let v_after_stopped = version(&inner);

        let continued = Message::Event(Event {
            seq: 101.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: ThreadId(1),
                all_threads_continued: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &continued);
        assert!(
            version(&inner) > v_after_stopped,
            "version should increment after continued event"
        );
    }

    #[test]
    fn test_version_increments_on_exited() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);
        let v_after_launch = version(&inner);

        let exited = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Exited(ExitedEventBody {
                exit_code: 0,
                ..Default::default()
            }),
        });
        track_to(&inner, &exited);
        assert!(
            version(&inner) > v_after_launch,
            "version should increment after exited event"
        );
    }

    #[test]
    fn test_version_increments_monotonically() {
        let inner = make_test_inner();
        let mut prev = version(&inner);

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);

        let stopped = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &stopped);
        let v = version(&inner);
        assert!(v > prev, "version should increase after stopped");
        prev = v;

        let stopped2 = Message::Event(Event {
            seq: 101.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(2)),
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        });
        track_to(&inner, &stopped2);
        let v = version(&inner);
        assert!(v > prev, "version should increase after second stopped");
        prev = v;

        let continued = Message::Event(Event {
            seq: 102.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: ThreadId(1),
                all_threads_continued: Some(false),
                ..Default::default()
            }),
        });
        track_to(&inner, &continued);
        let v = version(&inner);
        assert!(v > prev, "version should increase after partial continue");
        prev = v;

        let continued_all = Message::Event(Event {
            seq: 103.into(),
            event: EventKind::Continued(ContinuedEventBody {
                thread_id: ThreadId(2),
                all_threads_continued: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &continued_all);
        let v = version(&inner);
        assert!(v > prev, "version should increase after all continued");
        prev = v;

        let exited = Message::Event(Event {
            seq: 104.into(),
            event: EventKind::Exited(ExitedEventBody {
                exit_code: 0,
                ..Default::default()
            }),
        });
        track_to(&inner, &exited);
        let v = version(&inner);
        assert!(v > prev, "version should increase after exited");
    }

    #[test]
    fn test_version_unchanged_on_unrelated_events() {
        let inner = make_test_inner();

        let launch = Message::Request(Request {
            seq: 1.into(),
            command: RequestCommand::Launch(LaunchRequestArguments {
                ..Default::default()
            }),
        });
        track_from(&inner, &launch);

        let stopped = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(true),
                ..Default::default()
            }),
        });
        track_to(&inner, &stopped);
        let v = version(&inner);

        let unrelated = Message::Event(Event {
            seq: 101.into(),
            event: EventKind::Output(dapper_dap_protocol::events::OutputEventBody {
                output: "hello".to_string(),
                ..Default::default()
            }),
        });
        track_to(&inner, &unrelated);

        assert_eq!(
            version(&inner),
            v,
            "version should not change on output events"
        );
    }

    #[test]
    fn test_partial_stop_from_unknown_transitions_to_live() {
        let inner = make_test_inner();
        let v0 = version(&inner);

        track_to(&inner, &stopped(StoppedReason::Breakpoint, 7, false));

        assert_eq!(
            es(&inner).current,
            ExecutionStatus::Live {
                running_threads: HashSet::new(),
                stopped_threads: HashSet::from([ThreadId(7)]),
                remainder_status: RemainderStatus::Running,
                stop_info: breakpoint_stop_info_for(Some(ThreadId(7))),
            }
        );
        assert!(version(&inner) > v0);
    }

    #[test]
    fn test_exited_restart_partial_stop_then_restart_response_stays_live() {
        let inner = make_test_inner();
        track_to(
            &inner,
            &Message::Event(Event {
                seq: 100.into(),
                event: EventKind::Exited(ExitedEventBody {
                    exit_code: 0,
                    ..Default::default()
                }),
            }),
        );
        assert_eq!(es(&inner).current, ExecutionStatus::Exited);

        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(20),
                command: RequestCommand::Restart(Some(RestartArguments::default())),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Entry, 3, false));
        track_to(
            &inner,
            &Message::Response(Response {
                seq: 200.into(),
                request_seq: Seq(20),
                success: true,
                message: None,
                body: ResponseBody::Restart,
            }),
        );

        let state = es(&inner);
        assert_eq!(
            state.current,
            ExecutionStatus::Live {
                running_threads: HashSet::new(),
                stopped_threads: HashSet::from([ThreadId(3)]),
                remainder_status: RemainderStatus::Running,
                stop_info: Some(StopInfo {
                    thread_id: Some(ThreadId(3)),
                    reason: StoppedReason::Entry,
                    description: None,
                    additional_information: None,
                }),
            }
        );
        assert!(state.is_thread_stopped(ThreadId(3)));
        assert!(!state.is_thread_stopped(ThreadId(4)));
    }

    #[test]
    fn test_partial_stop_without_thread_id_does_not_increment_version() {
        let inner = make_test_inner();
        let no_tid_stop = Message::Event(Event {
            seq: 100.into(),
            event: EventKind::Stopped(StoppedEventBody {
                reason: StoppedReason::Breakpoint,
                thread_id: None,
                all_threads_stopped: Some(false),
                ..Default::default()
            }),
        });

        let v_unknown = version(&inner);
        track_to(&inner, &no_tid_stop);
        assert_eq!(es(&inner).current, ExecutionStatus::Unknown);
        assert_eq!(version(&inner), v_unknown);

        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(1),
                command: RequestCommand::Launch(LaunchRequestArguments::default()),
            }),
        );
        let v_live = version(&inner);
        track_to(&inner, &no_tid_stop);
        assert!(es(&inner).is_all_running());
        assert_eq!(version(&inner), v_live);
    }

    #[test]
    fn test_failed_restart_with_error_body_clears_pending_restart() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));

        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(20),
                command: RequestCommand::Restart(None),
            }),
        );
        let failed_restart: Response = serde_json::from_value(serde_json::json!({
            "request_seq": 20,
            "success": false,
            "command": "restart",
            "body": { "error": { "id": 1, "format": "restart failed" } },
        }))
        .expect("should parse failed restart response");
        assert!(matches!(failed_restart.body, ResponseBody::Unknown(_)));
        track_to(&inner, &Message::Response(failed_restart));

        assert!(es(&inner).restarts.pending.is_empty());
        assert!(es(&inner).is_all_stopped());

        track_to(&inner, &stopped(StoppedReason::Step, 1, true));
        assert!(es(&inner).restarts.pending.is_empty());

        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(21),
                command: RequestCommand::Restart(None),
            }),
        );
        track_to(
            &inner,
            &Message::Response(Response {
                seq: 201.into(),
                request_seq: Seq(21),
                success: true,
                message: None,
                body: ResponseBody::Restart,
            }),
        );
        assert!(es(&inner).is_all_running());
    }

    #[test]
    fn losing_an_unanswered_restart_does_not_restore_the_previous_stop() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        for seq in 0..=MAX_PENDING_RESTARTS as i64 {
            track_from(&inner, &restart_request(seq));
        }
        assert_eq!(es(&inner).restarts.pending.len(), MAX_PENDING_RESTARTS);
        for seq in 1..=MAX_PENDING_RESTARTS as i64 {
            track_to(&inner, &response(seq, false, ResponseBody::Restart));
        }
        assert!(!es(&inner).is_all_stopped());
        track_to(&inner, &stopped(StoppedReason::Entry, 1, true));
        assert!(es(&inner).is_all_stopped());
    }

    #[test]
    fn restart_rejections_never_hide_an_earlier_success() {
        for replies in [[10, 11], [11, 10]] {
            for succeeded in [None, Some(10), Some(11)] {
                let inner = make_test_inner();
                track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
                track_from(&inner, &restart_request(10));
                track_from(&inner, &restart_request(11));
                for seq in replies {
                    track_to(
                        &inner,
                        &response(seq, succeeded == Some(seq), ResponseBody::Restart),
                    );
                }
                let state = es(&inner);
                assert_eq!(
                    state.is_all_running(),
                    succeeded.is_some(),
                    "{replies:?} {succeeded:?}"
                );
                assert_eq!(state.is_all_stopped(), succeeded.is_none());
                assert!(!state.dispatch_stamp(ReadTarget::AnyThread).resume_in_flight);
            }
        }
    }

    #[test]
    fn a_fully_superseded_resume_no_longer_blocks_inspection() {
        let inner = make_test_inner();
        track_from(&inner, &continue_request(1, 1));
        for all in [false, true] {
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, all));
            let state = es(&inner);
            let stamp = state.dispatch_stamp(ReadTarget::Thread(ThreadId(1)));
            assert_eq!(stamp.attribute(&state.reply_stamp()).is_some(), all);
        }
        track_to(&inner, &continue_response(1, true));
        assert!(es(&inner).is_all_stopped());
    }

    #[test]
    fn test_stale_restart_response_does_not_clobber_newer_restart() {
        let inner = make_test_inner();
        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(1),
                command: RequestCommand::Launch(LaunchRequestArguments::default()),
            }),
        );
        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(20),
                command: RequestCommand::Restart(None),
            }),
        );
        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(21),
                command: RequestCommand::Restart(None),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Entry, 1, true));

        track_to(
            &inner,
            &Message::Response(Response {
                seq: 200.into(),
                request_seq: Seq(20),
                success: true,
                message: None,
                body: ResponseBody::Restart,
            }),
        );
        assert!(es(&inner).restarts.pending.contains(&21));
        assert!(es(&inner).is_all_stopped());

        track_to(
            &inner,
            &Message::Response(Response {
                seq: 201.into(),
                request_seq: Seq(21),
                success: true,
                message: None,
                body: ResponseBody::Restart,
            }),
        );
        assert!(es(&inner).restarts.pending.is_empty());
        assert_eq!(es(&inner).current, ExecutionStatus::Unknown);
        track_to(&inner, &stopped(StoppedReason::Entry, 5, false));
        assert!(!es(&inner).is_thread_stopped(ThreadId(1)));
        assert!(es(&inner).is_thread_stopped(ThreadId(5)));
    }

    #[test]
    fn test_launch_and_attach_clear_pending_execution_requests() {
        use dapper_dap_protocol::requests::AttachRequestArguments;

        let inner = make_test_inner();
        track_from(&inner, &continue_request(10, 1));
        assert!(!es(&inner).pending_execution_requests.is_empty());

        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(11),
                command: RequestCommand::Launch(LaunchRequestArguments::default()),
            }),
        );
        assert!(es(&inner).pending_execution_requests.is_empty());

        track_from(&inner, &continue_request(12, 1));
        assert!(!es(&inner).pending_execution_requests.is_empty());

        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(13),
                command: RequestCommand::Attach(AttachRequestArguments::default()),
            }),
        );
        assert!(es(&inner).pending_execution_requests.is_empty());
    }

    #[test]
    fn test_exception_stop_without_description_is_valid() {
        let inner = make_test_inner();
        let exc_no_desc = StoppedEventBody {
            reason: StoppedReason::Exception,
            thread_id: Some(ThreadId(4)),
            description: None,
            all_threads_stopped: Some(true),
            ..Default::default()
        };
        assert!(ExecutionState::is_valid_stopped_event(&exc_no_desc));

        track_to(
            &inner,
            &Message::Event(Event {
                seq: 100.into(),
                event: EventKind::Stopped(exc_no_desc),
            }),
        );
        let info =
            stop_info(&inner).expect("exception stop without description should record info");
        assert_eq!(info.thread_id, Some(ThreadId(4)));
        assert_eq!(info.reason, StoppedReason::Exception);
        assert_eq!(info.description, None);

        for spurious in ["SIGNAL 0", "Signal SigStop", "thread hit signal sigstop"] {
            assert!(
                !ExecutionState::is_valid_stopped_event(&StoppedEventBody {
                    reason: StoppedReason::Exception,
                    description: Some(spurious.to_owned()),
                    ..Default::default()
                }),
                "expected `{spurious}` to be filtered"
            );
        }
    }

    #[test]
    fn test_concurrent_partial_stop_preserved_on_all_threads_continue_response() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(&inner, &continue_request(10, 1));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, false));
        track_to(&inner, &continue_response(10, true));

        let state = es(&inner);
        assert!(!state.is_thread_stopped(1.into()));
        assert!(state.is_thread_stopped(2.into()));
        assert!(!state.is_thread_stopped(3.into()));
        assert_eq!(
            stop_info(&inner),
            breakpoint_stop_info_for(Some(ThreadId(2)))
        );
    }

    #[test]
    fn test_concurrent_partial_stop_preserved_on_step_all_threads_response() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(10),
                command: RequestCommand::Next(NextArguments {
                    thread_id: ThreadId(1),
                    ..Default::default()
                }),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, false));
        track_to(
            &inner,
            &Message::Response(Response {
                seq: 200.into(),
                request_seq: Seq(10),
                success: true,
                message: None,
                body: ResponseBody::Next,
            }),
        );

        let state = es(&inner);
        assert!(!state.is_thread_stopped(1.into()));
        assert!(state.is_thread_stopped(2.into()));
        assert!(!state.is_thread_stopped(3.into()));
        assert_eq!(
            stop_info(&inner),
            breakpoint_stop_info_for(Some(ThreadId(2)))
        );
    }

    #[test]
    fn test_concurrent_partial_stop_cleared_when_thread_resumes_or_exits_before_response() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(&inner, &continue_request(10, 1));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, false));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 3, false));
        track_to(
            &inner,
            &Message::Event(Event {
                seq: 102.into(),
                event: EventKind::Continued(ContinuedEventBody {
                    thread_id: ThreadId(2),
                    all_threads_continued: Some(false),
                    ..Default::default()
                }),
            }),
        );
        track_to(
            &inner,
            &Message::Event(Event {
                seq: 103.into(),
                event: EventKind::Thread(ThreadEventBody {
                    reason: ThreadReason::Exited,
                    thread_id: ThreadId(3),
                    ..Default::default()
                }),
            }),
        );
        track_to(&inner, &continue_response(10, true));

        assert!(es(&inner).is_all_running());
        assert_eq!(stop_info(&inner), None);
    }

    #[test]
    fn test_concurrent_spurious_partial_stop_clears_resumed_threads_stop_info() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(&inner, &continue_request(10, 1));
        track_to(
            &inner,
            &Message::Event(Event {
                seq: 101.into(),
                event: EventKind::Stopped(StoppedEventBody {
                    reason: StoppedReason::Exception,
                    thread_id: Some(ThreadId(2)),
                    description: Some("signal 0".to_owned()),
                    all_threads_stopped: Some(false),
                    ..Default::default()
                }),
            }),
        );
        track_to(&inner, &continue_response(10, true));

        let state = es(&inner);
        assert!(!state.is_thread_stopped(1.into()));
        assert!(state.is_thread_stopped(2.into()));
        assert_eq!(
            stop_info(&inner),
            None,
            "stop_info for resumed thread 1 must not survive when only thread 2 remains stopped"
        );
    }

    #[test]
    fn test_all_threads_resume_response_prunes_concurrent_stops_in_other_pending_requests() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        // Request A (continue t1) is pending; partial stop on t2 records {2} on A.
        track_from(&inner, &continue_request(10, 1));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, false));
        // Request B (continue t2) completes first with allThreadsContinued=true.
        track_from(&inner, &continue_request(11, 2));
        track_to(&inner, &continue_response(11, true));
        assert!(es(&inner).is_all_running());

        // A's late response must not resurrect t2 as stopped.
        track_to(&inner, &continue_response(10, true));
        assert!(es(&inner).is_all_running());
        assert_eq!(stop_info(&inner), None);

        // Same sequence, except t3 stops while B is in flight: B's response
        // retains t3 while pruning t2, so A's late response preserves only t3.
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(&inner, &continue_request(20, 1));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, false));
        track_from(&inner, &continue_request(21, 2));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 3, false));
        track_to(&inner, &continue_response(21, true));
        track_to(&inner, &continue_response(20, true));

        let state = es(&inner);
        assert!(!state.is_thread_stopped(1.into()));
        assert!(!state.is_thread_stopped(2.into()));
        assert!(state.is_thread_stopped(3.into()));
        assert_eq!(
            stop_info(&inner),
            breakpoint_stop_info_for(Some(ThreadId(3)))
        );
    }

    #[test]
    fn a_stop_that_ends_a_resume_in_flight_is_a_new_stop_even_when_it_looks_the_same() {
        let inner = make_test_inner();
        track_from(
            &inner,
            &Message::Request(Request {
                seq: 1.into(),
                command: RequestCommand::Launch(LaunchRequestArguments::default()),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, false));
        let first = es(&inner).version;
        track_from(&inner, &continue_request(10, 1));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, false));
        let second = es(&inner).version;
        assert_ne!(first, second, "thread 1 ran and stopped again");

        track_to(&inner, &continue_response(10, false));
        assert_eq!(
            es(&inner).version,
            second,
            "the late reply to the resume the stop ended changes nothing"
        );
        assert!(es(&inner).is_thread_stopped(1.into()));
    }

    #[test]
    fn a_goto_or_restart_frame_moves_the_stop_out_from_under_reads_in_flight() {
        for command in [
            RequestCommand::Goto(GotoArguments {
                thread_id: ThreadId(1),
                target_id: 7,
                ..Default::default()
            }),
            RequestCommand::RestartFrame(RestartFrameArguments {
                frame_id: FrameId(3),
                ..Default::default()
            }),
        ] {
            let inner = make_test_inner();
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            let before = es(&inner).dispatch_stamp(ReadTarget::Thread(ThreadId(1)));
            track_from(
                &inner,
                &Message::Request(Request {
                    seq: 30.into(),
                    command,
                }),
            );
            let during = es(&inner).dispatch_stamp(ReadTarget::Thread(ThreadId(1)));
            let reply = es(&inner).reply_stamp();
            assert_eq!(
                before.attribute(&reply),
                None,
                "a read in flight across the move belongs to no stop"
            );
            assert_eq!(
                during.attribute(&reply),
                None,
                "nor does one sent while the move is in flight"
            );

            track_to(
                &inner,
                &Message::Response(Response {
                    seq: 31.into(),
                    request_seq: 30.into(),
                    success: true,
                    message: None,
                    body: ResponseBody::Goto,
                }),
            );
            let between = es(&inner).dispatch_stamp(ReadTarget::Thread(ThreadId(1)));
            assert_eq!(
                between.attribute(&es(&inner).reply_stamp()),
                None,
                "a read between the move's reply and its stopped event belongs to no stop"
            );

            track_to(&inner, &stopped(StoppedReason::Goto, 1, true));
            let after = es(&inner).dispatch_stamp(ReadTarget::Thread(ThreadId(1)));
            assert!(
                after.attribute(&es(&inner).reply_stamp()).is_some(),
                "reads after the move's stop belong to it"
            );
        }

        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(
            &inner,
            &Message::Request(Request {
                seq: 40.into(),
                command: RequestCommand::Goto(GotoArguments {
                    thread_id: ThreadId(1),
                    target_id: 7,
                    ..Default::default()
                }),
            }),
        );
        track_to(
            &inner,
            &Message::Response(Response {
                seq: 41.into(),
                request_seq: 40.into(),
                success: false,
                message: Some("rejected".to_owned()),
                body: ResponseBody::Goto,
            }),
        );
        let after_fail = es(&inner).dispatch_stamp(ReadTarget::Thread(ThreadId(1)));
        assert!(
            after_fail.attribute(&es(&inner).reply_stamp()).is_some(),
            "a failed move leaves the stop usable"
        );
    }

    fn response(request_seq: i64, success: bool, body: ResponseBody) -> Message {
        Message::Response(Response {
            seq: 200.into(),
            request_seq: Seq(request_seq),
            success,
            message: None,
            body,
        })
    }

    fn goto_request(seq: i64, thread_id: i64) -> Message {
        Message::Request(Request {
            seq: Seq(seq),
            command: RequestCommand::Goto(GotoArguments {
                thread_id: ThreadId(thread_id),
                target_id: 7,
                ..Default::default()
            }),
        })
    }

    fn successful_goto(inner: &Mutex<DebugSessionTrackerInner>, seq: i64, thread_id: i64) {
        track_from(inner, &goto_request(seq, thread_id));
        track_to(inner, &response(seq, true, ResponseBody::Goto));
    }

    fn attributed_stop(inner: &Mutex<DebugSessionTrackerInner>) -> Option<u64> {
        let state = es(inner);
        state
            .dispatch_stamp(ReadTarget::AnyThread)
            .attribute(&state.reply_stamp())
    }

    #[test]
    fn rejected_continue_keeps_goto_awaiting_stop() {
        let rejected = response(11, false, ResponseBody::Continue(Default::default()));
        let moved = stopped(StoppedReason::Goto, 1, false);
        for (first, second) in [(&rejected, &moved), (&moved, &rejected)] {
            let inner = make_test_inner();
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            successful_goto(&inner, 10, 1);
            track_from(&inner, &continue_request(11, 1));
            track_to(&inner, first);
            assert_eq!(attributed_stop(&inner), None);
            track_to(&inner, second);
            assert_eq!(attributed_stop(&inner), Some(version(&inner)));
        }
    }

    fn restart_frame(seq: i64) -> Message {
        Message::Request(Request {
            seq: Seq(seq),
            command: RequestCommand::RestartFrame(RestartFrameArguments {
                frame_id: FrameId(3),
                ..Default::default()
            }),
        })
    }

    fn next(seq: i64, thread_id: i64, single_thread: bool) -> Message {
        Message::Request(Request {
            seq: Seq(seq),
            command: RequestCommand::Next(NextArguments {
                thread_id: ThreadId(thread_id),
                single_thread: Some(single_thread),
                ..Default::default()
            }),
        })
    }

    #[test]
    fn rejected_step_keeps_restart_frame_awaiting_stop() {
        let rejected = response(11, false, ResponseBody::Next);
        let step = stopped(StoppedReason::Step, 1, false);
        for (first, second) in [(&rejected, &step), (&step, &rejected)] {
            let inner = make_test_inner();
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            track_from(&inner, &restart_frame(10));
            track_to(&inner, &response(10, true, ResponseBody::RestartFrame));
            track_from(&inner, &next(11, 1, false));
            track_to(&inner, first);
            assert_eq!(attributed_stop(&inner), None);
            track_to(&inner, second);
            assert_eq!(attributed_stop(&inner), Some(version(&inner)));
        }
    }

    #[test]
    fn partial_stop_only_preserves_threads_that_stopped_after_continue() {
        let reply = continue_response(11, true);
        let stop = stopped(StoppedReason::Breakpoint, 1, false);
        for single_thread in [false, true] {
            for (first, second) in [(&reply, &stop), (&stop, &reply)] {
                let inner = make_test_inner();
                track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
                successful_goto(&inner, 10, 2);
                track_from(
                    &inner,
                    &Message::Request(Request {
                        seq: Seq(11),
                        command: RequestCommand::Continue(ContinueArguments {
                            thread_id: ThreadId(1),
                            single_thread: Some(single_thread),
                            ..Default::default()
                        }),
                    }),
                );
                track_to(&inner, first);
                let during = es(&inner).dispatch_stamp(ReadTarget::Thread(ThreadId(2)));
                assert_eq!(during.attribute(&es(&inner).reply_stamp()), None);
                track_to(&inner, second);
                let state = es(&inner);
                assert_eq!(during.attribute(&state.reply_stamp()), None);
                assert!(state.is_thread_stopped(ThreadId(1)));
                assert!(!state.is_thread_stopped(ThreadId(2)));
                assert_eq!(
                    state
                        .dispatch_stamp(ReadTarget::Thread(ThreadId(2)))
                        .attribute(&state.reply_stamp()),
                    None
                );
                assert_eq!(attributed_stop(&inner), Some(state.version));
            }
        }
    }

    fn orders([a, b, c]: [&Message; 3]) -> [[&Message; 3]; 6] {
        [
            [a, b, c],
            [a, c, b],
            [b, a, c],
            [b, c, a],
            [c, a, b],
            [c, b, a],
        ]
    }

    #[test]
    fn step_can_complete_restart_frame_only_if_all_competing_steps_failed() {
        let step = stopped(StoppedReason::Step, 1, false);
        for (a, b) in [(false, false), (false, true), (true, false), (true, true)] {
            let first = response(11, a, ResponseBody::Next);
            let second = response(12, b, ResponseBody::Next);
            for [one, two, three] in orders([&first, &second, &step]) {
                let inner = make_test_inner();
                advertise_single_thread_execution(&inner);
                track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
                track_from(&inner, &restart_frame(10));
                track_to(&inner, &response(10, true, ResponseBody::RestartFrame));
                track_from(&inner, &next(11, 1, true));
                track_from(&inner, &next(12, 1, true));
                track_to(&inner, one);
                track_to(&inner, two);
                assert_eq!(attributed_stop(&inner), None);
                track_to(&inner, three);
                assert_eq!(
                    attributed_stop(&inner),
                    (!a && !b).then(|| version(&inner)),
                    "{one:?}, {two:?}, {three:?}"
                );
                track_to(
                    &inner,
                    &stopped(StoppedReason::Other("restart".to_owned()), 1, false),
                );
                assert_eq!(attributed_stop(&inner), Some(version(&inner)));
            }
        }
    }

    #[test]
    fn deferred_step_cannot_complete_another_move() {
        let restart_reply = response(10, true, ResponseBody::RestartFrame);
        let rejected = response(11, false, ResponseBody::Next);
        let step = stopped(StoppedReason::Step, 1, false);
        for order in orders([&restart_reply, &rejected, &step]) {
            let inner = make_test_inner();
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            track_from(&inner, &restart_frame(10));
            track_from(&inner, &next(11, 1, true));
            successful_goto(&inner, 12, 1);
            for message in order {
                track_to(&inner, message);
                assert_eq!(attributed_stop(&inner), None);
            }
            track_to(&inner, &stopped(StoppedReason::Goto, 1, false));
            assert_eq!(attributed_stop(&inner), Some(version(&inner)));
        }
    }

    #[test]
    fn late_resume_preserves_all_new_stops_but_not_the_old_remainder() {
        let requested = stopped(StoppedReason::Step, 1, false);
        let concurrent = stopped(StoppedReason::Breakpoint, 2, false);
        let reply = response(11, true, ResponseBody::Next);
        for order in orders([&requested, &concurrent, &reply]) {
            let inner = make_test_inner();
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            successful_goto(&inner, 10, 3);
            track_from(&inner, &next(11, 1, false));
            for message in order {
                track_to(&inner, message);
            }
            let state = es(&inner);
            assert!(state.is_thread_stopped(ThreadId(1)));
            assert!(state.is_thread_stopped(ThreadId(2)));
            assert!(!state.is_thread_stopped(ThreadId(3)));
            assert_eq!(attributed_stop(&inner), Some(state.version));
        }
    }

    #[test]
    fn unrelated_partial_stops_do_not_complete_restart_frame() {
        for (reason, thread) in [
            (StoppedReason::Step, 2),
            (StoppedReason::Breakpoint, 1),
            (StoppedReason::Goto, 1),
        ] {
            let stop = stopped(reason, thread, false);
            let rejected = response(11, false, ResponseBody::Next);
            for (first, second) in [(&rejected, &stop), (&stop, &rejected)] {
                let inner = make_test_inner();
                track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
                track_from(&inner, &restart_frame(10));
                track_to(&inner, &response(10, true, ResponseBody::RestartFrame));
                track_from(&inner, &next(11, thread, false));
                track_to(&inner, first);
                track_to(&inner, second);
                assert_eq!(attributed_stop(&inner), None, "{stop:?}");
                track_to(&inner, &stopped(StoppedReason::Step, 1, false));
                assert_eq!(attributed_stop(&inner), Some(version(&inner)));
            }
        }
    }

    #[test]
    fn continue_retires_only_moves_already_awaiting_stop_on_resumed_threads() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        successful_goto(&inner, 10, 1);
        successful_goto(&inner, 11, 2);
        track_from(&inner, &continue_request(12, 1));
        track_to(&inner, &continue_response(12, false));
        assert_eq!(attributed_stop(&inner), None);
        track_to(&inner, &stopped(StoppedReason::Goto, 2, false));
        assert_eq!(attributed_stop(&inner), Some(version(&inner)));
    }

    #[test]
    fn restart_frame_uses_the_only_stopped_thread_without_stop_info() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, false));
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 2, false));
        track_from(&inner, &continue_request(9, 2));
        track_to(&inner, &continue_response(9, false));
        assert_eq!(stop_info(&inner), None);
        track_from(&inner, &restart_frame(10));
        track_to(&inner, &response(10, true, ResponseBody::RestartFrame));
        track_to(&inner, &stopped(StoppedReason::Step, 1, false));
        assert_eq!(attributed_stop(&inner), Some(version(&inner)));
    }

    #[test]
    fn one_next_can_explain_only_one_step() {
        for success in [true, false] {
            let inner = make_test_inner();
            advertise_single_thread_execution(&inner);
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            track_from(&inner, &restart_frame(10));
            track_to(&inner, &response(10, true, ResponseBody::RestartFrame));
            track_from(&inner, &next(11, 1, true));
            let step = stopped(StoppedReason::Step, 1, false);
            track_to(&inner, &step);
            let first = version(&inner);
            track_to(&inner, &step);
            assert_eq!(attributed_stop(&inner), None);
            track_to(&inner, &response(11, success, ResponseBody::Next));
            assert!(version(&inner) > first);
            assert_eq!(attributed_stop(&inner), Some(version(&inner)));
        }
    }

    #[test]
    fn two_steps_still_need_both_next_outcomes() {
        for success in [true, false] {
            let inner = make_test_inner();
            advertise_single_thread_execution(&inner);
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            track_from(&inner, &restart_frame(10));
            track_to(&inner, &response(10, true, ResponseBody::RestartFrame));
            track_from(&inner, &next(11, 1, true));
            track_from(&inner, &next(12, 1, true));
            let step = stopped(StoppedReason::Step, 1, false);
            track_to(&inner, &step);
            track_to(&inner, &step);
            track_to(&inner, &response(12, true, ResponseBody::Next));
            assert_eq!(attributed_stop(&inner), None);
            track_to(&inner, &response(11, success, ResponseBody::Next));
            assert_eq!(attributed_stop(&inner), (!success).then(|| version(&inner)));
            track_to(&inner, &stopped(StoppedReason::Entry, 1, false));
            assert_eq!(attributed_stop(&inner), Some(version(&inner)));
        }
    }

    #[test]
    fn one_stop_covers_one_successful_move_in_any_reply_order() {
        let cases = [
            (
                StoppedReason::Other("restart".into()),
                ResponseBody::RestartFrame,
            ),
            (StoppedReason::Step, ResponseBody::RestartFrame),
            (StoppedReason::Goto, ResponseBody::Goto),
        ];
        for (reason, body) in cases {
            let request = |seq| match body {
                ResponseBody::Goto => goto_request(seq, 1),
                _ => restart_frame(seq),
            };
            for all_stopped in [true, false] {
                let moved = stopped(reason.clone(), 1, all_stopped);
                for (a, b) in [(false, true), (true, false), (true, true), (false, false)] {
                    let older = response(10, a, body.clone());
                    let newer = response(11, b, body.clone());
                    for order in orders([&older, &newer, &moved]) {
                        let inner = make_test_inner();
                        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
                        track_from(&inner, &request(10));
                        track_from(&inner, &request(11));
                        for message in order {
                            track_to(&inner, message);
                        }
                        if a && b {
                            assert_eq!(attributed_stop(&inner), None, "{order:?}");
                            track_to(&inner, &moved);
                        }
                        assert_eq!(attributed_stop(&inner), Some(version(&inner)), "{order:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_deferred_step_can_move_to_an_earlier_restart_but_not_a_later_one() {
        let rejected_restart = response(11, false, ResponseBody::RestartFrame);
        let rejected_next = response(12, false, ResponseBody::Next);
        let accepted_restart = response(10, true, ResponseBody::RestartFrame);
        for order in orders([&rejected_restart, &rejected_next, &accepted_restart]) {
            let inner = make_test_inner();
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            track_from(&inner, &restart_frame(10));
            track_from(&inner, &restart_frame(11));
            track_from(&inner, &next(12, 1, true));
            let step = stopped(StoppedReason::Step, 1, false);
            track_to(&inner, &step);
            track_from(&inner, &restart_frame(13));
            track_to(&inner, &response(13, true, ResponseBody::RestartFrame));
            for message in order {
                track_to(&inner, message);
            }
            assert!(es(&inner).moves.keys().copied().eq([13]), "{order:?}");
            assert_eq!(attributed_stop(&inner), None);
            track_to(&inner, &step);
            assert_eq!(attributed_stop(&inner), Some(version(&inner)));
        }
    }

    #[test]
    fn early_goto_stops_cannot_cover_later_requests_or_other_threads() {
        for oldest_accepted in [true, false] {
            let inner = make_test_inner();
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            for seq in 10..=12 {
                track_from(&inner, &goto_request(seq, 1));
            }
            let moved = stopped(StoppedReason::Goto, 1, false);
            track_to(&inner, &moved);
            track_to(&inner, &moved);
            successful_goto(&inner, 13, 1);
            successful_goto(&inner, 14, 2);
            track_to(&inner, &response(12, false, ResponseBody::Goto));
            track_to(&inner, &response(11, true, ResponseBody::Goto));
            track_to(&inner, &response(10, oldest_accepted, ResponseBody::Goto));
            assert_eq!(attributed_stop(&inner), None);
            track_to(&inner, &stopped(StoppedReason::Goto, 2, false));
            assert_eq!(attributed_stop(&inner), None);
            track_to(&inner, &moved);
            assert_eq!(attributed_stop(&inner), Some(version(&inner)));
        }
    }

    #[test]
    fn late_continue_success_supersedes_old_moves_but_not_new_ones() {
        let moved = stopped(StoppedReason::Goto, 2, false);
        for (resumed, accepted) in [(true, true), (false, true), (true, false), (false, false)] {
            let reply = response(11, resumed, ResponseBody::Continue(Default::default()));
            let goto_reply = response(12, accepted, ResponseBody::Goto);
            for order in orders([&reply, &goto_reply, &moved]) {
                let inner = make_test_inner();
                track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
                successful_goto(&inner, 10, 2);
                track_from(&inner, &continue_request(11, 1));
                track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, false));
                track_from(&inner, &goto_request(12, 2));
                let [first, second, third] = order;
                track_to(&inner, first);
                assert_eq!(attributed_stop(&inner), None);
                track_to(&inner, second);
                track_to(&inner, third);
                if !resumed && accepted {
                    assert_eq!(attributed_stop(&inner), None, "{order:?}");
                    track_to(&inner, &moved);
                }
                assert_eq!(attributed_stop(&inner), Some(version(&inner)), "{order:?}");
            }
        }
    }

    #[test]
    fn single_thread_resume_keeps_pending_restart_frame_awaiting_stop() {
        let single_thread_caps = Capabilities {
            supports_single_thread_execution_requests: Some(true),
            ..Default::default()
        };
        for stop_reason in [StoppedReason::Breakpoint, StoppedReason::Step] {
            let inner = make_test_inner();
            inner.lock().unwrap().adapter_capabilities = Some(single_thread_caps.clone());
            track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
            track_from(
                &inner,
                &Message::Request(Request {
                    seq: 50.into(),
                    command: RequestCommand::RestartFrame(RestartFrameArguments {
                        frame_id: FrameId(1),
                        ..Default::default()
                    }),
                }),
            );
            track_to(
                &inner,
                &Message::Response(Response {
                    seq: 51.into(),
                    request_seq: 50.into(),
                    success: true,
                    message: None,
                    body: ResponseBody::RestartFrame,
                }),
            );

            // Single-thread next on thread 2 stops (with Breakpoint or Step);
            // thread 1's restartFrame stop still has not arrived.
            track_from(
                &inner,
                &Message::Request(Request {
                    seq: 52.into(),
                    command: RequestCommand::Next(NextArguments {
                        thread_id: ThreadId(2),
                        single_thread: Some(true),
                        ..Default::default()
                    }),
                }),
            );
            track_to(
                &inner,
                &Message::Response(Response {
                    seq: 53.into(),
                    request_seq: 52.into(),
                    success: true,
                    message: None,
                    body: ResponseBody::Next,
                }),
            );
            track_to(&inner, &stopped(stop_reason, 2, false));

            let before_restart_stop = es(&inner).dispatch_stamp(ReadTarget::Thread(ThreadId(1)));
            assert_eq!(
                before_restart_stop.attribute(&es(&inner).reply_stamp()),
                None,
                "single-thread resume on thread 2 must not clear pending restartFrame"
            );

            track_to(
                &inner,
                &stopped(StoppedReason::Other("restart".to_owned()), 1, false),
            );
            let after_restart_stop = es(&inner).dispatch_stamp(ReadTarget::Thread(ThreadId(1)));
            assert!(
                after_restart_stop
                    .attribute(&es(&inner).reply_stamp())
                    .is_some(),
                "reads after restartFrame's stopped event attribute to the new stop"
            );
        }
    }

    #[test]
    fn repeated_single_thread_goto_stops_bump_version() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Goto, 1, false));
        let first_version = es(&inner)
            .dispatch_stamp(ReadTarget::Thread(ThreadId(1)))
            .attribute(&es(&inner).reply_stamp())
            .expect("initial goto stop should attribute");

        track_from(
            &inner,
            &Message::Request(Request {
                seq: 60.into(),
                command: RequestCommand::Goto(GotoArguments {
                    thread_id: ThreadId(1),
                    target_id: 9,
                    ..Default::default()
                }),
            }),
        );
        track_to(
            &inner,
            &Message::Response(Response {
                seq: 61.into(),
                request_seq: 60.into(),
                success: true,
                message: None,
                body: ResponseBody::Goto,
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Goto, 1, false));
        let second_version = es(&inner)
            .dispatch_stamp(ReadTarget::Thread(ThreadId(1)))
            .attribute(&es(&inner).reply_stamp())
            .expect("second goto stop should attribute");

        assert_ne!(
            first_version, second_version,
            "repeated single-thread goto stops must receive distinct stop versions"
        );
    }

    #[test]
    fn restart_clears_pre_restart_moves_and_early_stops() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        successful_goto(&inner, 10, 1);
        track_from(&inner, &goto_request(12, 1));
        track_to(&inner, &stopped(StoppedReason::Goto, 1, false));
        assert!(!es(&inner).moves.is_empty());
        assert!(!es(&inner).early_move_stops.is_empty());

        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(20),
                command: RequestCommand::Restart(Some(RestartArguments::default())),
            }),
        );
        track_to(
            &inner,
            &Message::Response(Response {
                seq: Seq(200),
                request_seq: Seq(20),
                success: true,
                message: None,
                body: ResponseBody::Restart,
            }),
        );

        assert!(es(&inner).moves.is_empty());
        assert!(es(&inner).early_move_stops.is_empty());
        assert!(
            !es(&inner)
                .dispatch_stamp(ReadTarget::AnyThread)
                .resume_in_flight
        );

        track_to(&inner, &stopped(StoppedReason::Entry, 1, false));
        assert_eq!(attributed_stop(&inner), Some(version(&inner)));
    }

    #[test]
    fn failed_restart_preserves_pending_moves() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        successful_goto(&inner, 10, 1);

        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(20),
                command: RequestCommand::Restart(Some(RestartArguments::default())),
            }),
        );
        let failed_restart: Response = serde_json::from_value(serde_json::json!({
            "seq": 200,
            "request_seq": 20,
            "success": false,
            "command": "restart",
            "message": "restart unsupported",
        }))
        .expect("should parse failed restart response");
        track_to(&inner, &Message::Response(failed_restart));

        assert_eq!(attributed_stop(&inner), None);
        track_to(&inner, &stopped(StoppedReason::Goto, 1, false));
        assert_eq!(attributed_stop(&inner), Some(version(&inner)));
    }

    #[test]
    fn restart_preserves_requests_dispatched_after_restart() {
        let inner = make_test_inner();
        track_to(&inner, &stopped(StoppedReason::Breakpoint, 1, true));
        track_from(&inner, &continue_request(9, 1));
        successful_goto(&inner, 10, 1);

        track_from(
            &inner,
            &Message::Request(Request {
                seq: Seq(20),
                command: RequestCommand::Restart(Some(RestartArguments::default())),
            }),
        );
        track_to(&inner, &stopped(StoppedReason::Entry, 1, false));
        successful_goto(&inner, 21, 1);
        track_from(&inner, &next(22, 1, false));

        track_to(
            &inner,
            &Message::Response(Response {
                seq: Seq(200),
                request_seq: Seq(20),
                success: true,
                message: None,
                body: ResponseBody::Restart,
            }),
        );

        assert!(es(&inner).moves.keys().copied().eq([21]));
        assert!(
            es(&inner)
                .pending_execution_requests
                .keys()
                .copied()
                .eq([Seq(22)])
        );
        assert_eq!(attributed_stop(&inner), None);
        track_to(&inner, &response(22, false, ResponseBody::Next));
        assert_eq!(attributed_stop(&inner), None);
        track_to(&inner, &stopped(StoppedReason::Goto, 1, false));
        assert_eq!(attributed_stop(&inner), Some(version(&inner)));
    }
}
