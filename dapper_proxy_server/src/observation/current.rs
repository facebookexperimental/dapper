// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::sync::Arc;

use dapper_dap_protocol::data_types::Seq;
use dapper_session::observation::inspection::Filter;
use dapper_session::observation::inspection::Inspection;
use dapper_session::observation::inspection::ReadRequest;

use super::Evidence;
use super::Execution;
use super::Observation;
use super::Read;
use super::history::Entry;

/// A prefix summary, independent of the retention window. A reader can join
/// during a long call even when the original start has left the ring.
#[derive(Debug, Clone, Default)]
pub struct Current {
    pub active: Vec<Arc<Entry>>,
    pub execution: Option<Execution>,
    pub reads: Vec<Arc<Entry>>,
    reads_incomplete: bool,
    omitted_calls: u64,
}

impl Current {
    /// Coverage of this snapshot, not loss in its history.
    pub fn incomplete(&self) -> bool {
        self.reads_incomplete || self.omitted_calls != 0
    }

    pub fn lose_reads(&mut self) {
        self.execution = None;
        self.reads.clear();
        self.reads_incomplete = true;
    }

    pub fn lose_calls(&mut self, starts: u64, finishes: u64) {
        // A missing finish could belong to any active call. A missing start
        // alone cannot invalidate an identity we already have.
        if finishes != 0 {
            self.forget_active();
        }
        self.omitted_calls = (self.omitted_calls + starts).saturating_sub(finishes);
    }

    pub fn forget_active(&mut self) {
        self.omitted_calls += self.active.len() as u64;
        self.active.clear();
    }

    pub fn apply(&mut self, entry: &Arc<Entry>) {
        match &entry.observation {
            Observation::Started { .. } => {
                if self.active.len() < 32 {
                    self.active.push(entry.clone());
                } else {
                    self.omitted_calls += 1;
                }
            }
            Observation::Finished { id, .. } => {
                let retained = self.active.len();
                self.active.retain(|start| !matches!(&start.observation, Observation::Started { id: active, .. } if id == active));
                // Every start finishes at most once, including starts lost across a gap.
                if self.active.len() == retained {
                    self.omitted_calls = self.omitted_calls.saturating_sub(1);
                }
            }
            Observation::Execution(execution) => self.update(execution, true),
            Observation::Dispatch {
                execution,
                invalidates,
                ..
            } => self.update(execution, *invalidates),
            Observation::Reply {
                execution,
                evidence,
                ..
            } => {
                self.update(execution, false);
                match evidence {
                    Evidence::Read(read) => {
                        self.replace(entry, &read.request, read.parent, Some(&read.inspection))
                    }
                    Evidence::Unavailable { request, parent } => {
                        self.replace(entry, request, *parent, None)
                    }
                    Evidence::Uncertain => self.reads_incomplete = true,
                    Evidence::None => {}
                }
            }
        }
    }

    fn update(&mut self, execution: &Execution, invalidate: bool) {
        if invalidate || self.execution.as_ref().is_some_and(|old| old != execution) {
            self.reads.clear();
            self.reads_incomplete = false;
        }
        self.execution = Some(execution.clone());
    }

    fn replace(
        &mut self,
        entry: &Arc<Entry>,
        request: &ReadRequest,
        parent: Option<Seq>,
        inspection: Option<&Inspection>,
    ) {
        let linked = match parent {
            Some(parent) => self.reads.iter().any(
                |old| matches!(&old.observation, Observation::Reply { seq, .. } if *seq == parent),
            ),
            None => matches!(
                request,
                ReadRequest::Threads | ReadRequest::StackTrace { .. }
            ),
        };
        if !linked {
            self.reads_incomplete = true;
            return;
        }
        // Walk parents before children. Replacing a page also retires its
        // descendants, even if the adapter immediately reuses every handle.
        let mut retained = Vec::with_capacity(self.reads.len());
        self.reads.retain(|old| {
            let Observation::Reply {
                seq,
                evidence: Evidence::Read(previous),
                ..
            } = &old.observation
            else {
                return false;
            };
            if supersedes(request, inspection, previous)
                || previous.parent.is_some_and(|seq| !retained.contains(&seq))
            {
                return false;
            }
            retained.push(*seq);
            true
        });
        if inspection.is_none()
            || parent.is_some_and(|seq| !retained.contains(&seq))
            || self.reads.len() == 32
        {
            self.reads_incomplete = true;
            return;
        }
        self.reads.push(entry.clone());
    }
}

// A refresh replaces everything requested, even on a short or empty reply.
// An older page contributes only what the adapter returned, before local truncation.
struct Coverage {
    start: u64,
    returned_end: u64,
    refresh_end: u64,
    total: Option<u64>,
}

impl Coverage {
    fn of(request: &ReadRequest, inspection: Option<&Inspection>) -> Option<Self> {
        let (start, count) = match request {
            ReadRequest::StackTrace {
                start_frame,
                levels,
                ..
            } => (*start_frame, *levels),
            ReadRequest::Variables { start, count, .. } => (*start, *count),
            _ => return None,
        };
        let (returned, total) = match inspection {
            Some(Inspection::StackTrace {
                frames,
                total_frames,
            }) => (frames.returned(), *total_frames),
            Some(Inspection::Variables(page)) => (page.returned(), None),
            None => (0, None),
            _ => return None,
        };
        let start = u64::try_from(start.unwrap_or_default()).ok()?;
        let count = u64::try_from(count.unwrap_or_default()).ok()?;
        let total = total.map(u64::try_from).transpose().ok()?;
        let returned_end = start.saturating_add(returned as u64);
        if returned != 0 && total.is_some_and(|n| returned_end > n) {
            return None;
        }
        let refresh_end = if count == 0 {
            u64::MAX
        } else {
            (start + count).max(returned_end)
        };
        Some(Self {
            start,
            returned_end,
            refresh_end,
            total,
        })
    }

    fn replaces(&self, old: &Self) -> bool {
        self.total.is_some_and(|n| old.returned_end > n)
            || (old.start < self.refresh_end
                && (self.start < old.returned_end || self.start == old.start))
    }
}

fn supersedes(request: &ReadRequest, inspection: Option<&Inspection>, old: &Read) -> bool {
    match (request, &old.request) {
        (ReadRequest::Threads, ReadRequest::Threads) => return true,
        (ReadRequest::Scopes { frame_id: a }, ReadRequest::Scopes { frame_id: b }) => {
            return a == b;
        }
        (
            ReadRequest::StackTrace {
                thread_id: a,
                format: left,
                ..
            },
            ReadRequest::StackTrace {
                thread_id: b,
                format: right,
                ..
            },
        ) if a == b => {
            // Including hidden frames changes the meaning of every offset.
            if left.as_ref().and_then(|f| f.include_all).unwrap_or(false)
                != right.as_ref().and_then(|f| f.include_all).unwrap_or(false)
            {
                return true;
            }
        }
        (
            ReadRequest::Variables {
                variables_reference: a,
                filter: left,
                ..
            },
            ReadRequest::Variables {
                variables_reference: b,
                filter: right,
                ..
            },
        ) if a == b => match (left, right) {
            (Some(Filter::Named), Some(Filter::Indexed))
            | (Some(Filter::Indexed), Some(Filter::Named)) => return false,
            (Some(Filter::Unsupported), _) | (_, Some(Filter::Unsupported)) => return true,
            _ if left != right => return true,
            _ => {}
        },
        _ => return false,
    }
    match (
        Coverage::of(request, inspection),
        Coverage::of(&old.request, Some(&old.inspection)),
    ) {
        (Some(new), Some(old)) => new.replaces(&old),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dapper_dap_protocol::data_types::FrameId;
    use dapper_dap_protocol::data_types::StackFrame;
    use dapper_dap_protocol::data_types::ThreadId;
    use dapper_dap_protocol::data_types::VariablesReference;
    use dapper_dap_protocol::responses::ResponseBody;
    use dapper_dap_protocol::responses::StackTraceResponseBody;
    use dapper_session::ExecutionStatus;
    use dapper_session::SessionId;
    use dapper_session::observation::CallId;
    use dapper_session::observation::CallKind;
    use dapper_session::observation::CallOutcome;
    use dapper_session::observation::Labels;
    use dapper_session::observation::inspection::Filter;
    use dapper_session::observation::inspection::Inspection;

    use super::*;
    use crate::observation::history::History;

    #[test]
    fn active_calls_outlive_eviction_but_not_their_own_completion() {
        let mut history = History::with_budget::<{ Entry::MAX_BYTES }>(SessionId::generate());
        let mut current = Current::default();
        let reason = "r".repeat(800);
        for i in 0..33 {
            current.apply(&history.push(
                Duration::ZERO,
                0,
                Observation::Started {
                    id: CallId(i),
                    kind: CallKind::Navigate,
                    labels: Labels::Visible {
                        caller: None,
                        reason: Some(reason.as_str().into()),
                    },
                },
            ));
        }
        assert!(current.active[0].position.ordinal <= history.floor().ordinal);
        assert!(history.floor().ordinal < history.head().ordinal);
        assert_eq!(current.active.len(), 32);
        assert!(current.incomplete());
        current.apply(&history.push(
            Duration::ZERO,
            0,
            Observation::Finished {
                id: CallId(9),
                outcome: CallOutcome::Abandoned,
            },
        ));
        assert_eq!(current.active.len(), 31);
        assert!(current.incomplete());
        current.apply(&history.push(Duration::ZERO, 0, Observation::Execution(stopped())));
        assert!(current.incomplete());
        current.apply(&history.push(Duration::ZERO, 0, finish(32)));
        assert!(!current.incomplete());
    }

    fn finish(id: u64) -> Observation {
        Observation::Finished {
            id: CallId(id),
            outcome: CallOutcome::Returned,
        }
    }

    #[test]
    fn read_and_call_coverage_recover_independently() {
        for reads_first in [true, false] {
            let mut history = History::new(SessionId::generate());
            let mut current = Current::default();
            let mut apply = |observation| {
                current.apply(&history.push(Duration::ZERO, 0, observation));
                current.incomplete()
            };
            for i in 0..34 {
                apply(Observation::Started {
                    id: CallId(i),
                    kind: CallKind::Navigate,
                    labels: Labels::Withheld,
                });
            }
            for i in 0..32 {
                assert!(apply(finish(i)));
            }
            assert!(apply(finish(33)));
            assert!(apply(Observation::Reply {
                seq: Seq(1),
                success: true,
                execution: stopped(),
                evidence: Evidence::Uncertain,
            }));
            let reset = Observation::Execution(stopped());
            let done = finish(32);
            let (first, last) = if reads_first {
                (reset, done)
            } else {
                (done, reset)
            };
            assert!(apply(first));
            assert!(!apply(last));
        }
    }

    #[test]
    fn gaps_only_discard_the_evidence_they_could_have_invalidated() {
        let mut history = History::new(SessionId::generate());
        let mut current = Current::default();
        current.apply(&history.push(
            Duration::ZERO,
            0,
            Observation::Started {
                id: CallId(1),
                kind: CallKind::Threads,
                labels: Labels::Withheld,
            },
        ));
        current.apply(&replies(&mut history)(
            1,
            stack(0, None),
            None,
            frames(1, None),
        ));
        current.lose_calls(1, 0);
        assert_eq!(current.active.len(), 1);
        assert!(current.incomplete());
        current.apply(&history.push(Duration::ZERO, 0, finish(2)));
        assert!(!current.incomplete());
        current.lose_calls(0, 1);
        assert!(current.active.is_empty());
        assert!(!current.incomplete());
        assert_eq!(current.reads.len(), 1);
        assert_eq!(current.execution, Some(stopped()));

        current.apply(&history.push(
            Duration::ZERO,
            0,
            Observation::Started {
                id: CallId(3),
                kind: CallKind::Threads,
                labels: Labels::Withheld,
            },
        ));
        current.lose_reads();
        assert_eq!(current.active.len(), 1);
        assert!(current.reads.is_empty());
        assert!(current.execution.is_none());
        current.apply(&history.push(Duration::ZERO, 0, finish(3)));
        assert!(current.incomplete());
        current.apply(&history.push(Duration::ZERO, 0, Observation::Execution(stopped())));
        assert!(!current.incomplete());
    }

    #[test]
    fn a_full_page_budget_recovers_only_at_a_new_epoch() {
        let mut history = History::new(SessionId::generate());
        let mut current = Current::default();
        {
            let mut reply = replies(&mut history);
            for n in 0..33 {
                current.apply(&reply(n, stack(n, Some(1)), None, frames(1, None)));
            }
            assert_eq!(current.reads.len(), 32);
            assert!(current.incomplete());
            current.apply(&reply(34, stack(0, None), None, frames(1, None)));
            assert_eq!(current.reads.len(), 1);
            assert!(current.incomplete());
        }
        current.apply(&history.push(
            Duration::ZERO,
            0,
            Observation::Reply {
                seq: Seq(35),
                success: true,
                execution: Execution {
                    version: 2,
                    ..stopped()
                },
                evidence: Evidence::None,
            },
        ));
        assert!(current.reads.is_empty());
        assert!(!current.incomplete());
    }

    fn stopped() -> Execution {
        Execution {
            version: 1,
            generation: 0,
            status: ExecutionStatus::Stopped,
            thread: Some(ThreadId(1)),
            reason: None,
            all_stopped: true,
            moving: false,
        }
    }

    fn replies(
        history: &mut History,
    ) -> impl FnMut(i64, ReadRequest, Option<Seq>, ResponseBody) -> Arc<Entry> {
        move |n, request, parent, body| {
            let inspection = Inspection::capture(&request, &body, true).unwrap();
            history.push(
                Duration::ZERO,
                0,
                Observation::Reply {
                    seq: Seq(n),
                    success: true,
                    execution: stopped(),
                    evidence: Evidence::Read(Box::new(Read {
                        request,
                        parent,
                        inspection,
                    })),
                },
            )
        }
    }

    fn stack(start: i64, levels: Option<i64>) -> ReadRequest {
        ReadRequest::StackTrace {
            thread_id: ThreadId(1),
            start_frame: Some(start),
            levels,
            format: None,
        }
    }

    fn frames(n: usize, total_frames: Option<i64>) -> ResponseBody {
        ResponseBody::StackTrace(StackTraceResponseBody {
            stack_frames: vec![StackFrame::default(); n],
            total_frames,
            ..Default::default()
        })
    }

    #[test]
    fn only_stack_pages_with_the_same_frame_layout_are_comparable() {
        use dapper_dap_protocol::data_types::StackFrameFormat;

        for include_all in [None, Some(false), Some(true)] {
            let mut history = History::new(SessionId::generate());
            let mut reply = replies(&mut history);
            let mut current = Current::default();
            current.apply(&reply(1, stack(0, Some(1)), None, frames(1, None)));
            current.apply(&reply(
                2,
                ReadRequest::Scopes {
                    frame_id: FrameId(0),
                },
                Some(Seq(1)),
                ResponseBody::Scopes(Default::default()),
            ));
            let next = ReadRequest::StackTrace {
                thread_id: ThreadId(1),
                start_frame: Some(1),
                levels: Some(1),
                format: Some(StackFrameFormat {
                    include_all,
                    line: Some(true),
                    ..Default::default()
                }),
            };
            current.apply(&reply(3, next, None, frames(1, None)));
            assert_eq!(
                current.reads.len(),
                if include_all == Some(true) { 1 } else { 3 }
            );
        }
    }

    #[test]
    fn sibling_pages_keep_their_subtrees_until_an_overlapping_refresh() {
        let mut history = History::new(SessionId::generate());
        let mut reply = replies(&mut history);
        let mut current = Current::default();
        let variables = |reference, filter| ReadRequest::Variables {
            variables_reference: VariablesReference(reference),
            filter,
            start: None,
            count: None,
            format: None,
        };
        let values = ResponseBody::Variables(Default::default());
        let ordinals = |current: &Current| {
            current
                .reads
                .iter()
                .map(|e| e.position.ordinal)
                .collect::<Vec<_>>()
        };
        current.apply(&reply(1, stack(0, Some(20)), None, frames(20, Some(40))));
        current.apply(&reply(
            2,
            ReadRequest::Scopes {
                frame_id: FrameId(0),
            },
            Some(Seq(1)),
            ResponseBody::Scopes(Default::default()),
        ));
        current.apply(&reply(
            3,
            variables(8, Some(Filter::Named)),
            Some(Seq(2)),
            values.clone(),
        ));
        current.apply(&reply(4, variables(9, None), Some(Seq(3)), values.clone()));
        current.apply(&reply(
            5,
            variables(8, Some(Filter::Indexed)),
            Some(Seq(2)),
            values.clone(),
        ));
        current.apply(&reply(6, stack(20, Some(20)), None, frames(20, Some(40))));
        assert_eq!(ordinals(&current), [1, 2, 3, 4, 5, 6]);
        current.apply(&reply(
            7,
            variables(8, Some(Filter::Named)),
            Some(Seq(2)),
            values,
        ));
        assert_eq!(ordinals(&current), [1, 2, 5, 6, 7]);
        current.apply(&reply(8, stack(19, Some(2)), None, frames(0, None)));
        assert_eq!(ordinals(&current), [8]);
        assert!(!current.incomplete());
    }

    #[test]
    fn an_unlinked_reply_is_not_a_refresh_and_a_missing_page_only_retires_its_own_branch() {
        use dapper_dap_protocol::data_types::Variable;
        use dapper_dap_protocol::responses::VariablesResponseBody;
        let mut history = History::new(SessionId::generate());
        let mut current = Current::default();
        let page = |start, count| ReadRequest::Variables {
            variables_reference: VariablesReference(8),
            filter: Some(Filter::Indexed),
            start: Some(start),
            count,
            format: None,
        };
        {
            let mut reply = replies(&mut history);
            current.apply(&reply(1, stack(0, None), None, frames(1, None)));
            current.apply(&reply(
                2,
                ReadRequest::Scopes {
                    frame_id: FrameId(0),
                },
                Some(Seq(1)),
                ResponseBody::Scopes(Default::default()),
            ));
            for n in 0..3 {
                let body = ResponseBody::Variables(VariablesResponseBody {
                    variables: vec![Variable::default(); 10],
                    ..Default::default()
                });
                current.apply(&reply(3 + n, page(n * 10, Some(10)), Some(Seq(2)), body));
            }
        }
        let mut apply = |seq, evidence| {
            current.apply(&history.push(
                Duration::ZERO,
                0,
                Observation::Reply {
                    seq: Seq(seq),
                    execution: stopped(),
                    success: true,
                    evidence,
                },
            ));
            current
                .reads
                .iter()
                .map(|e| e.position.ordinal)
                .collect::<Vec<_>>()
        };
        assert_eq!(apply(6, Evidence::Uncertain), [1, 2, 3, 4, 5]);
        let missed = |start, count| Evidence::Unavailable {
            request: page(start, count),
            parent: Some(Seq(2)),
        };
        assert_eq!(apply(7, missed(5, Some(10))), [1, 2, 5]);
        assert_eq!(apply(8, missed(20, Some(0))), [1, 2]);
        assert!(current.incomplete());
    }

    #[test]
    fn refresh_uses_the_requested_and_returned_spans_not_the_captured_prefix() {
        for (start, levels, returned, total, keep) in [
            (0, Some(20), 20, None, true),
            (40, None, 0, None, true),
            (0, Some(21), 0, None, false),
            (0, Some(1), 21, None, false),
            (0, Some(0), 0, None, false),
            (0, None, 1, None, false),
            (0, Some(1), 1, Some(39), false),
            (0, Some(1), 1, Some(40), true),
            (-1, Some(1), 0, None, false),
            (40, Some(-1), 0, None, false),
            (i64::MAX, Some(i64::MAX), 1, None, true),
        ] {
            let mut history = History::new(SessionId::generate());
            let mut reply = replies(&mut history);
            let mut current = Current::default();
            let old = reply(1, stack(20, None), None, frames(20, None));
            current.apply(&old);
            current.apply(&reply(
                2,
                stack(start, levels),
                None,
                frames(returned, total),
            ));
            assert_eq!(
                current.reads.iter().any(|e| Arc::ptr_eq(e, &old)),
                keep,
                "{start} {levels:?} {returned} {total:?}"
            );
        }
        let mut history = History::new(SessionId::generate());
        let mut reply = replies(&mut history);
        let mut current = Current::default();
        current.apply(&reply(1, stack(199, Some(1)), None, frames(1, None)));
        current.apply(&reply(2, stack(0, Some(1)), None, frames(200, None)));
        assert_eq!(current.reads.len(), 1);
        current.apply(&reply(3, stack(199, Some(1)), None, frames(0, None)));
        assert_eq!(current.reads.len(), 1);
    }

    #[test]
    fn a_replacement_discards_descendants_and_rejects_orphans() {
        let mut history = History::new(SessionId::generate());
        let mut current = Current::default();
        let mut reply = replies(&mut history);
        let execution = stopped();
        let stack = ReadRequest::StackTrace {
            thread_id: ThreadId(1),
            start_frame: None,
            levels: None,
            format: None,
        };
        let scopes = ReadRequest::Scopes {
            frame_id: FrameId(7),
        };
        let frames = ResponseBody::StackTrace(Default::default());
        current.apply(&reply(1, stack.clone(), None, frames.clone()));
        current.apply(&reply(
            2,
            scopes.clone(),
            Some(Seq(1)),
            ResponseBody::Scopes(Default::default()),
        ));
        assert_eq!(current.reads.len(), 2);
        current.apply(&reply(3, stack, None, frames));
        assert_eq!(current.reads.len(), 1);
        let fresh = reply(
            4,
            scopes.clone(),
            Some(Seq(3)),
            ResponseBody::Scopes(Default::default()),
        );
        current.apply(&fresh);
        let variables = ReadRequest::Variables {
            variables_reference: dapper_dap_protocol::data_types::VariablesReference(8),
            filter: None,
            start: None,
            count: None,
            format: None,
        };
        let values = reply(
            5,
            variables.clone(),
            Some(Seq(4)),
            ResponseBody::Variables(Default::default()),
        );
        current.apply(&values);
        assert!(!current.incomplete());
        for orphan in [
            reply(
                6,
                scopes.clone(),
                Some(Seq(1)),
                ResponseBody::Scopes(Default::default()),
            ),
            reply(7, scopes, None, ResponseBody::Scopes(Default::default())),
            reply(
                8,
                variables,
                None,
                ResponseBody::Variables(Default::default()),
            ),
        ] {
            current.apply(&orphan);
            assert!(current.incomplete());
            assert_eq!(current.reads.len(), 3);
            assert!(Arc::ptr_eq(&current.reads[1], &fresh));
            assert!(Arc::ptr_eq(&current.reads[2], &values));
        }
        drop(reply);
        current.apply(&history.push(Duration::ZERO, 0, Observation::Execution(execution)));
        assert!(current.reads.is_empty());
    }
}
