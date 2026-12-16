// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingExecutionRequest {
    thread_id: ThreadId,
    single_thread: Option<bool>,
    /// A stop or exit covering this thread arrived first. DAP doesn't order a resume response
    /// before the events it causes, so such a late response must not report the thread running.
    superseded: bool,
    /// Other threads that reported a partial stop after this request was sent, so a late
    /// all-threads resume response does not wipe them back to running.
    concurrent_stopped_threads: HashSet<ThreadId>,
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
struct PendingMove {
    thread: Option<ThreadId>,
    stopped: bool,
}

fn remove_first_move(queue: &mut VecDeque<Option<ThreadId>>, key: Option<ThreadId>) -> bool {
    let Some(index) = queue.iter().position(|entry| *entry == key) else {
        return false;
    };
    queue.remove(index);
    true
}

fn is_move_stop_reason(reason: &StoppedReason) -> bool {
    matches!(
        reason,
        StoppedReason::Step | StoppedReason::Goto | StoppedReason::Entry
    ) || matches!(reason, StoppedReason::Other(name) if name == "restart")
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExecutionState {
    current: ExecutionStatus,
    pub(crate) pending_execution_requests: HashMap<Seq, PendingExecutionRequest>,
    pending_restart_seq: Option<Seq>,
    stopped_during_restart: bool,
    version: u64,
    /// Advances whenever any client dispatches a request that moves the
    /// debuggee, before it is written to the adapter.
    resume_generation: u64,
    /// `goto` (scoped to its thread) and `restartFrame` requests the adapter
    /// hasn't answered, ordered by sequence number.
    pending_moves: BTreeMap<i64, PendingMove>,
    /// Succeeded `goto`/`restartFrame` moves whose `stopped` event has not
    /// arrived yet, in FIFO order (`None` for `restartFrame`).
    moves_awaiting_stop: VecDeque<Option<ThreadId>>,
}

impl Default for ExecutionState {
    fn default() -> Self {
        Self {
            current: ExecutionStatus::Unknown,
            pending_execution_requests: HashMap::new(),
            pending_restart_seq: None,
            stopped_during_restart: false,
            version: 1,
            resume_generation: 0,
            pending_moves: BTreeMap::new(),
            moves_awaiting_stop: VecDeque::new(),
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
            resume_in_flight: !self.pending_execution_requests.is_empty()
                || self.pending_restart_seq.is_some()
                || self.pending_moves.values().any(|pending| !pending.stopped)
                || !self.moves_awaiting_stop.is_empty(),
        }
    }

    pub(super) fn reply_stamp(&self) -> ReplyStamp {
        ReplyStamp {
            version: self.version,
            resume_generation: self.resume_generation,
        }
    }

    pub(super) fn summary(&self) -> dapper_session::VersionedExecutionStateSummary {
        let status = match &self.current {
            ExecutionStatus::Unknown => dapper_session::ExecutionStatus::Unknown,
            ExecutionStatus::Exited => dapper_session::ExecutionStatus::Exited,
            ExecutionStatus::Live { .. } => {
                if self.is_all_running() {
                    dapper_session::ExecutionStatus::Running
                } else {
                    dapper_session::ExecutionStatus::Stopped
                }
            }
        };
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
        match &request.command {
            RequestCommand::Launch(_) | RequestCommand::Attach(_) => {
                self.pending_execution_requests.clear();
                self.pending_moves.clear();
                self.moves_awaiting_stop.clear();
                self.pending_restart_seq = None;
                self.stopped_during_restart = false;
                self.set_all_running();
            }
            RequestCommand::Restart(_) => {
                self.pending_restart_seq = Some(request.seq);
                self.stopped_during_restart = false;
            }
            RequestCommand::Goto(args) => {
                self.pending_moves.insert(
                    request.seq.as_i64(),
                    PendingMove {
                        thread: Some(args.thread_id),
                        stopped: false,
                    },
                );
            }
            RequestCommand::RestartFrame(_) => {
                self.pending_moves.insert(
                    request.seq.as_i64(),
                    PendingMove {
                        thread: None,
                        stopped: false,
                    },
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
                if single_thread.unwrap_or(false) {
                    self.moves_awaiting_stop
                        .retain(|entry| *entry != Some(*thread_id));
                } else {
                    self.moves_awaiting_stop.clear();
                }
                self.pending_execution_requests.insert(
                    request.seq,
                    PendingExecutionRequest {
                        thread_id: *thread_id,
                        single_thread: *single_thread,
                        superseded: false,
                        concurrent_stopped_threads: HashSet::new(),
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
        if let Some(pending) = self.pending_moves.remove(&response.request_seq.as_i64())
            && response.success
            && !pending.stopped
        {
            self.moves_awaiting_stop.push_back(pending.thread);
        }
        // Check pending restart by request_seq before matching ResponseBody: failed,
        // error-body, or oversized restart responses parse as ResponseBody::Unknown,
        // and unmatched restart responses must not clobber a newer pending restart.
        if self.pending_restart_seq == Some(response.request_seq) {
            if response.success {
                if !self.stopped_during_restart {
                    self.set_all_running();
                }
                self.pending_execution_requests.clear();
            }
            tracing::debug!(
                command = %response.command_name(),
                success = response.success,
                stopped_during_restart = self.stopped_during_restart,
                state = ?self.current,
                "Execution state after restart response"
            );
            self.pending_restart_seq = None;
            self.stopped_during_restart = false;
            tracing::trace!(state = ?self, "Execution state changed");
            return;
        }

        // Not inside the match arms: a failed response's error body parses as
        // `ResponseBody::Unknown`, and its pending entry must still be dropped.
        let pending = self
            .pending_execution_requests
            .remove(&response.request_seq);
        match &response.body {
            ResponseBody::Continue(body) => {
                if response.success
                    && let Some(pending) = pending
                    && !pending.superseded
                {
                    let all_threads_continued = body.all_threads_continued.unwrap_or(true);
                    if all_threads_continued {
                        self.set_all_running_except(&pending.concurrent_stopped_threads);
                    } else {
                        self.mark_thread_running(pending.thread_id);
                    }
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
                    && !pending.superseded
                {
                    let supports_single_thread = capabilities.is_some_and(|caps| {
                        caps.supports_single_thread_execution_requests == Some(true)
                    });
                    let all_threads_continued =
                        !supports_single_thread || !pending.single_thread.unwrap_or(false);

                    if all_threads_continued {
                        self.set_all_running_except(&pending.concurrent_stopped_threads);
                    } else {
                        self.mark_thread_running(pending.thread_id);
                    }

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

    pub(super) fn track_event(&mut self, event: &Event) {
        match &event.event {
            EventKind::Stopped(stopped) => {
                if self.pending_restart_seq.is_some() {
                    self.stopped_during_restart = true;
                }

                let all_stopped = stopped.all_threads_stopped.unwrap_or(false);
                let move_reason = is_move_stop_reason(&stopped.reason);
                let mut supersedes_pending = false;
                for pending in self.pending_execution_requests.values_mut() {
                    if all_stopped || stopped.thread_id == Some(pending.thread_id) {
                        supersedes_pending |= !pending.superseded;
                        pending.superseded = true;
                    } else if let Some(tid) = stopped.thread_id {
                        pending.concurrent_stopped_threads.insert(tid);
                    }
                }
                let thread_was_resumed = stopped
                    .thread_id
                    .is_some_and(|tid| !self.is_thread_stopped(tid) || supersedes_pending);
                let can_match_restart_frame = matches!(&stopped.reason, StoppedReason::Other(name) if name == "restart")
                    || (move_reason && !thread_was_resumed);
                let consumed_awaiting = if all_stopped {
                    let before = self.moves_awaiting_stop.len();
                    let mut seen = HashSet::new();
                    let mut removed_none = false;
                    self.moves_awaiting_stop.retain(|entry| match entry {
                        Some(tid) if seen.insert(*tid) => false,
                        None if !removed_none => {
                            removed_none = true;
                            false
                        }
                        _ => true,
                    });
                    self.moves_awaiting_stop.len() < before
                } else if let Some(tid) = stopped.thread_id
                    && remove_first_move(&mut self.moves_awaiting_stop, Some(tid))
                {
                    true
                } else if stopped.thread_id.is_none() {
                    move_reason && self.moves_awaiting_stop.pop_front().is_some()
                } else {
                    can_match_restart_frame
                        && remove_first_move(&mut self.moves_awaiting_stop, None)
                };
                let mut consumed_move = consumed_awaiting;
                if !consumed_awaiting
                    && let Some(pending) = self.pending_moves.values_mut().find(|pending| {
                        !pending.stopped
                            && ((pending.thread.is_some() && pending.thread == stopped.thread_id)
                                || (stopped.thread_id.is_none() && (all_stopped || move_reason))
                                || (pending.thread.is_none()
                                    && (all_stopped || can_match_restart_frame)))
                    })
                {
                    pending.stopped = true;
                    consumed_move = true;
                }
                let supersedes_resume = supersedes_pending || consumed_move;
                if all_stopped {
                    self.set_all_stopped(stopped);
                } else {
                    self.mark_thread_stopped(stopped, supersedes_resume);
                }
            }
            EventKind::Continued(continued) => {
                let all_continued = continued.all_threads_continued.unwrap_or(true);
                if all_continued {
                    self.moves_awaiting_stop.clear();
                    self.set_all_running();
                } else {
                    self.moves_awaiting_stop
                        .retain(|entry| *entry != Some(continued.thread_id));
                    self.mark_thread_running(continued.thread_id);
                }
            }
            EventKind::Thread(thread) if thread.reason == ThreadReason::Exited => {
                self.moves_awaiting_stop
                    .retain(|entry| *entry != Some(thread.thread_id));
                for pending in self.pending_moves.values_mut() {
                    if pending.thread == Some(thread.thread_id) {
                        pending.stopped = true;
                    }
                }
                self.forget_thread(thread.thread_id);
            }
            EventKind::Exited(_) | EventKind::Terminated(_) => {
                self.supersede_pending_requests(|_| true);
                self.pending_moves.clear();
                self.moves_awaiting_stop.clear();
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

        assert_eq!(es(&inner).pending_restart_seq, None);
        assert!(!es(&inner).stopped_during_restart);
        assert!(es(&inner).is_all_stopped());

        track_to(&inner, &stopped(StoppedReason::Step, 1, true));
        assert!(!es(&inner).stopped_during_restart);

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
        assert_eq!(es(&inner).pending_restart_seq, Some(Seq(21)));
        assert!(es(&inner).stopped_during_restart);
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
        assert_eq!(es(&inner).pending_restart_seq, None);
        assert!(es(&inner).is_all_stopped());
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
}
