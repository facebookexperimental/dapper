// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use dapper_dap_protocol::data_types::Thread;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::enums::StoppedReason;
use dapper_dap_protocol::events::StoppedEventBody;
use dapper_dap_protocol::oversized::DroppedMessage;
use dapper_dap_protocol::requests::DisconnectArguments;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_dap_protocol::requests::StackTraceArguments;
use dapper_dap_protocol::responses::ResponseBody;
use dapper_dap_protocol::responses::ThreadsResponseBody;
use dapper_session::observation::CallId;
use dapper_session::observation::inspection::Text;

use super::*;

mod lineage;

struct Tracker {
    state: ExecutionState,
    observed: Observed,
}

impl Tracker {
    fn stopped(policy: Policy) -> Self {
        let mut tracker = Self {
            state: ExecutionState::default(),
            observed: Observed::new(policy),
        };
        tracker.event(EventKind::Stopped(StoppedEventBody {
            thread_id: Some(ThreadId(1)),
            reason: StoppedReason::Breakpoint,
            ..Default::default()
        }));
        tracker
    }

    fn event(&mut self, event: EventKind) -> Option<Observation> {
        let event = dap::Event { seq: Seq(0), event };
        self.state.track_event(&event);
        self.observed.event(&self.state, &event)
    }

    fn lose_packet(&mut self) {
        self.observed
            .dropped(&self.state, &DroppedKind::Unidentified);
    }

    fn drop_reply(&mut self, seq: i64, command: &str) {
        let dropped = DroppedMessage {
            length: u64::MAX,
            kind: DroppedKind::Response {
                request_seq: Seq(seq),
                command: command.into(),
            },
        };
        self.observed.dropped(&self.state, &dropped.kind);
        let failure = dropped.failed_response().unwrap();
        self.state.track_response(&failure, None);
        self.observed.reply(&self.state, &failure);
    }

    fn read_threads(&mut self, seq: i64) -> Evidence {
        self.dispatch(seq, RequestCommand::Threads);
        self.reply(seq, threads())
    }

    fn dispatch(&mut self, seq: i64, command: RequestCommand) -> Observation {
        let request = dap::Request {
            seq: Seq(seq),
            command,
        };
        self.state.track_request(&request);
        self.observed
            .dispatch(&self.state, &request, Origin::Main, None)
    }

    fn answer(&mut self, seq: i64, body: ResponseBody, success: bool) -> Observation {
        let response = dap::Response {
            seq: Seq(0),
            request_seq: Seq(seq),
            success,
            message: None,
            body,
        };
        self.state.track_response(&response, None);
        self.observed.reply(&self.state, &response)
    }

    fn reply(&mut self, seq: i64, body: ResponseBody) -> Evidence {
        let Observation::Reply { evidence, .. } = self.answer(seq, body, true) else {
            panic!("expected a reply");
        };
        evidence
    }
}

fn stack(tid: i64) -> RequestCommand {
    RequestCommand::StackTrace(StackTraceArguments {
        thread_id: ThreadId(tid),
        ..Default::default()
    })
}

fn threads() -> ResponseBody {
    ResponseBody::Threads(ThreadsResponseBody {
        threads: vec![Thread {
            id: ThreadId(1),
            name: "secret".into(),
        }],
        ..Default::default()
    })
}

#[test]
fn execution_metadata_has_the_same_projection_on_stops_dispatches_and_replies() {
    use crate::observation::StopReason;

    for (reason, expected) in [
        (
            StoppedReason::DataBreakpoint,
            Some(StopReason::DataBreakpoint),
        ),
        (StoppedReason::Other("secret".repeat(32 * 1024)), None),
    ] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        let stopped = tracker
            .event(EventKind::Stopped(StoppedEventBody {
                reason,
                all_threads_stopped: Some(true),
                ..Default::default()
            }))
            .unwrap();
        let dispatch = tracker.dispatch(1, RequestCommand::Threads);
        let reply = tracker.answer(1, threads(), true);
        for observation in [stopped, dispatch, reply] {
            let (Observation::Execution(execution)
            | Observation::Dispatch { execution, .. }
            | Observation::Reply { execution, .. }) = &observation
            else {
                panic!("missing execution snapshot");
            };
            assert_eq!(execution.reason, expected);
            assert!(observation.retained_bytes() <= Observation::MAX_RETAINED_BYTES);
        }
    }
}

#[test]
fn partial_stop_only_attributes_the_stopped_stack_and_thread_list() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    tracker.dispatch(2, stack(2));
    tracker.dispatch(3, RequestCommand::Threads);
    let frames = || ResponseBody::StackTrace(Default::default());
    assert_eq!(tracker.reply(2, frames()), Evidence::Uncertain);
    assert!(matches!(tracker.reply(3, threads()), Evidence::Read(_)));
    assert!(matches!(tracker.reply(1, frames()), Evidence::Read(_)));
    assert_eq!(tracker.reply(1, frames()), Evidence::Uncertain);
    tracker.dispatch(4, stack(1));
    assert_eq!(
        tracker.reply(4, threads()),
        Evidence::Unavailable {
            request: ReadRequest::from_command(&stack(1)).unwrap(),
            parent: None
        }
    );
}

#[test]
fn policy_applies_even_to_main_client_and_overridden_requests() {
    let mut tracker = Tracker::stopped(Policy::from_grants([Operation::Inspect.into()]));
    tracker.dispatch(1, RequestCommand::Threads);
    let Evidence::Read(read) = tracker.reply(1, threads()) else {
        panic!("expected structure")
    };
    let Inspection::Threads(page) = read.inspection else {
        panic!("expected threads")
    };
    assert_eq!(page.items()[0].name, Text::Withheld);
    let request = dap::Request {
        seq: Seq(2),
        command: RequestCommand::Threads,
    };
    tracker.state.track_request(&request);
    tracker.observed.dispatch(
        &tracker.state,
        &request,
        Origin::Call {
            id: CallId(1),
            overridden: true,
        },
        None,
    );
    assert_eq!(tracker.reply(2, threads()), Evidence::Uncertain);
    let mut denied = Tracker::stopped(Policy::from_grants([]));
    denied.dispatch(1, RequestCommand::Threads);
    assert_eq!(denied.reply(1, threads()), Evidence::Uncertain);
}

#[test]
fn invalidation_and_restart_never_move_pending_reads_to_a_new_stop() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::Threads);
    assert_eq!(tracker.event(EventKind::Output(Default::default())), None);
    let before = tracker.state.reply_stamp();
    tracker.event(EventKind::Invalidated(Default::default()));
    assert_eq!(before, tracker.state.reply_stamp());
    assert_eq!(tracker.reply(1, threads()), Evidence::Uncertain);
    tracker.dispatch(2, RequestCommand::Threads);
    let restart = tracker.dispatch(3, RequestCommand::Restart(Default::default()));
    let Observation::Dispatch { execution, .. } = restart else {
        panic!("expected restart")
    };
    assert!(execution.moving);
    assert_eq!(execution.generation, before.resume_generation + 1);
    let stop = tracker.event(EventKind::Stopped(StoppedEventBody {
        reason: StoppedReason::Other("secret".into()),
        all_threads_stopped: Some(true),
        ..Default::default()
    }));
    let Some(Observation::Execution(execution)) = stop else {
        panic!("expected a stop")
    };
    assert_eq!(execution.reason, None);
    assert!(execution.all_stopped);
    tracker.dispatch(4, RequestCommand::Threads);
    tracker.reply(3, ResponseBody::Restart);
    for seq in [2, 4] {
        assert_eq!(tracker.reply(seq, threads()), Evidence::Uncertain);
    }
    tracker.dispatch(5, RequestCommand::Threads);
    assert!(matches!(tracker.reply(5, threads()), Evidence::Read(_)));
}

#[test]
fn concurrent_mutations_fence_reads_until_the_last_adapter_reply() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::Threads);
    tracker.dispatch(2, RequestCommand::Evaluate(Default::default()));
    let raw = RequestCommand::from_raw("CONTINUE", None);
    let dispatch = tracker.dispatch(3, raw);
    assert!(matches!(
        dispatch,
        Observation::Dispatch {
            invalidates: true,
            command: Command::Unknown,
            ..
        }
    ));
    tracker.event(EventKind::Thread(Default::default()));
    tracker.reply(3, ResponseBody::Continue(Default::default()));
    tracker.dispatch(4, RequestCommand::Threads);
    tracker.reply(2, ResponseBody::Evaluate(Default::default()));
    for seq in [1, 4] {
        assert_eq!(tracker.reply(seq, threads()), Evidence::Uncertain);
    }
    let Observation::Dispatch { execution, .. } = tracker.dispatch(5, stack(1)) else {
        panic!("expected dispatch")
    };
    assert_eq!(execution.status, ExecutionStatus::Unknown);
    assert_eq!(execution.thread, None);
    assert_eq!(
        tracker.reply(5, ResponseBody::StackTrace(Default::default())),
        Evidence::Uncertain
    );
    tracker.event(EventKind::Stopped(StoppedEventBody {
        all_threads_stopped: Some(true),
        ..Default::default()
    }));
    tracker.dispatch(6, RequestCommand::Threads);
    assert!(matches!(tracker.reply(6, threads()), Evidence::Read(_)));
}

#[test]
fn only_rejection_of_the_last_unresolved_move_releases_the_stop() {
    for first in [1, 2] {
        for accepted in [None, Some(1), Some(2)] {
            let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
            tracker.dispatch(1, RequestCommand::from_raw("CONTINUE", None));
            tracker.dispatch(2, RequestCommand::from_raw("next", None));
            let answer = |t: &mut Tracker, seq| {
                let body = if seq == 1 {
                    ResponseBody::Continue(Default::default())
                } else {
                    ResponseBody::Next
                };
                let Observation::Reply { execution, .. } =
                    t.answer(seq, body, accepted == Some(seq))
                else {
                    unreachable!()
                };
                execution
            };
            assert!(answer(&mut tracker, first).moving);
            let execution = answer(&mut tracker, 3 - first);
            assert_eq!(execution.moving, accepted.is_some());
            tracker.dispatch(3, RequestCommand::Threads);
            assert_eq!(
                matches!(tracker.reply(3, threads()), Evidence::Read(_)),
                accepted.is_none()
            );
        }
    }
}

fn stop_all(tracker: &mut Tracker) {
    tracker.event(EventKind::Stopped(StoppedEventBody {
        all_threads_stopped: Some(true),
        ..Default::default()
    }));
}

#[test]
fn a_stop_covers_at_most_one_unanswered_move_in_either_reply_order() {
    for first in [1, 2] {
        for (resume, step) in [(false, false), (true, false), (false, true), (true, true)] {
            for stops in 1..=2 {
                let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
                tracker.dispatch(1, RequestCommand::from_raw("CONTINUE", None));
                tracker.dispatch(2, RequestCommand::from_raw("NEXT", None));
                tracker.event(EventKind::Continued(Default::default()));
                for _ in 0..stops {
                    stop_all(&mut tracker);
                }
                tracker.dispatch(3, RequestCommand::Threads);
                for seq in [first, 3 - first] {
                    if seq == 1 {
                        tracker.answer(seq, ResponseBody::Continue(Default::default()), resume);
                    } else {
                        tracker.answer(seq, ResponseBody::Next, step);
                    }
                }
                assert_eq!(tracker.reply(3, threads()), Evidence::Uncertain);
                tracker.dispatch(4, RequestCommand::Threads);
                assert_eq!(
                    matches!(tracker.reply(4, threads()), Evidence::Read(_)),
                    !(resume && step) || stops == 2,
                    "{first} {resume} {step} {stops}"
                );
                stop_all(&mut tracker);
                tracker.dispatch(5, RequestCommand::Threads);
                assert!(matches!(tracker.reply(5, threads()), Evidence::Read(_)));
            }
        }
    }
}

#[test]
fn an_acknowledged_move_and_a_later_request_cannot_share_a_stop() {
    for typed_first in [true, false] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        let typed = RequestCommand::Continue(Default::default());
        let raw = RequestCommand::from_raw("NEXT", None);
        let (a, b) = if typed_first {
            (typed, raw)
        } else {
            (raw, typed)
        };
        tracker.dispatch(1, a);
        tracker.dispatch(2, b);
        let body = |typed| {
            if typed {
                ResponseBody::Continue(Default::default())
            } else {
                ResponseBody::Next
            }
        };
        tracker.reply(1, body(typed_first));
        stop_all(&mut tracker);
        tracker.dispatch(3, RequestCommand::Threads);
        assert_eq!(tracker.reply(3, threads()), Evidence::Uncertain);
        tracker.reply(2, body(!typed_first));
        tracker.dispatch(4, RequestCommand::Threads);
        assert_eq!(tracker.reply(4, threads()), Evidence::Uncertain);
        stop_all(&mut tracker);
        tracker.dispatch(5, RequestCommand::Threads);
        assert!(matches!(tracker.reply(5, threads()), Evidence::Read(_)));
    }
}

#[test]
fn an_old_reply_cannot_change_a_newer_movement_fence() {
    for success in [false, true] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, RequestCommand::from_raw("CONTINUE", None));
        tracker.event(EventKind::Stopped(StoppedEventBody {
            all_threads_stopped: Some(true),
            ..Default::default()
        }));
        tracker.dispatch(2, RequestCommand::from_raw("NEXT", None));
        tracker.answer(1, ResponseBody::Continue(Default::default()), success);
        assert!(tracker.observed.execution(&tracker.state).moving);
        tracker.answer(2, ResponseBody::Next, false);
        tracker.dispatch(3, stack(1));
        assert!(matches!(
            tracker.reply(3, ResponseBody::StackTrace(Default::default())),
            Evidence::Read(_)
        ));
    }
}

#[test]
fn a_malformed_resume_success_is_not_evidence_of_a_rejection() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::Continue(Default::default()));
    tracker.reply(
        1,
        ResponseBody::Unknown(dapper_dap_protocol::responses::UnknownResponseBody {
            command: "continue".into(),
            body: None,
            extra: Default::default(),
        }),
    );
    tracker.dispatch(2, RequestCommand::Threads);
    assert_eq!(tracker.reply(2, threads()), Evidence::Uncertain);
}

#[test]
fn restart_retires_only_older_moves_and_never_an_unrelated_write() {
    for replied in [true, false] {
        for newer in [true, false] {
            let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
            tracker.dispatch(1, RequestCommand::from_raw("NEXT", None));
            if replied {
                tracker.reply(1, ResponseBody::Next);
            }
            tracker.dispatch(2, RequestCommand::Evaluate(Default::default()));
            tracker.dispatch(3, RequestCommand::Restart(None));
            tracker.event(EventKind::Stopped(StoppedEventBody {
                thread_id: Some(ThreadId(1)),
                all_threads_stopped: Some(false),
                ..Default::default()
            }));
            if newer {
                tracker.dispatch(4, RequestCommand::from_raw("CONTINUE", None));
            }
            tracker.reply(3, ResponseBody::Restart);
            tracker.dispatch(5, RequestCommand::Threads);
            assert_eq!(tracker.reply(5, threads()), Evidence::Uncertain);
            tracker.reply(2, ResponseBody::Evaluate(Default::default()));
            if !replied {
                tracker.reply(1, ResponseBody::Next);
            }
            assert_eq!(tracker.observed.execution(&tracker.state).moving, newer);
            if newer {
                tracker.answer(4, ResponseBody::Continue(Default::default()), false);
            }
            tracker.dispatch(6, stack(1));
            assert!(matches!(
                tracker.reply(6, ResponseBody::StackTrace(Default::default())),
                Evidence::Read(_)
            ));
        }
    }
}

#[test]
fn rejected_moves_do_not_change_read_attribution_in_mixed_schedules() {
    use crate::debug_session_tracker::restart_schedules::Step;
    use crate::debug_session_tracker::restart_schedules::schedules;

    schedules(|steps| {
        for restarts in 1..7 {
            for successes in 0..8 {
                let run = |include_rejections: bool| {
                    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
                    let accepted = |seq: i64| successes & (1 << (seq - 1)) != 0;
                    let restart = |seq: i64| restarts & (1 << (seq - 1)) != 0;
                    for &step in steps {
                        match step {
                            Step::Dispatch(seq) if include_rejections || accepted(seq) => {
                                let command = if restart(seq) {
                                    RequestCommand::Restart(None)
                                } else {
                                    RequestCommand::from_raw("NEXT", None)
                                };
                                tracker.dispatch(seq, command);
                            }
                            Step::Reply(seq) if include_rejections || accepted(seq) => {
                                let reply = if restart(seq) {
                                    ResponseBody::Restart
                                } else {
                                    ResponseBody::Next
                                };
                                tracker.answer(seq, reply, accepted(seq));
                            }
                            Step::Stop(_) => stop_all(&mut tracker),
                            _ => {}
                        }
                    }
                    tracker.read_threads(4)
                };
                assert_eq!(
                    run(true),
                    run(false),
                    "{steps:?} restarts={restarts:b} successes={successes:b}"
                );
            }
        }
    });
}

#[test]
fn a_rejected_restart_does_not_keep_a_stop_from_a_later_eligible_step() {
    for early in [true, false] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, RequestCommand::Restart(None));
        if early {
            stop_all(&mut tracker);
        }
        tracker.dispatch(2, RequestCommand::from_raw("NEXT", None));
        if !early {
            stop_all(&mut tracker);
        }
        tracker.answer(1, ResponseBody::Restart, false);
        tracker.reply(2, ResponseBody::Next);
        assert_eq!(matches!(tracker.read_threads(3), Evidence::Read(_)), !early);
    }
}

#[test]
fn a_restart_stop_cannot_also_complete_a_newer_raw_step() {
    for restart_first in [true, false] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, RequestCommand::Restart(None));
        tracker.dispatch(2, RequestCommand::from_raw("NEXT", None));
        stop_all(&mut tracker);
        if restart_first {
            tracker.reply(1, ResponseBody::Restart);
            tracker.reply(2, ResponseBody::Next);
        } else {
            tracker.reply(2, ResponseBody::Next);
            tracker.reply(1, ResponseBody::Restart);
        }
        tracker.dispatch(3, RequestCommand::Threads);
        assert_eq!(tracker.reply(3, threads()), Evidence::Uncertain);
        stop_all(&mut tracker);
        tracker.dispatch(4, RequestCommand::Threads);
        assert!(matches!(tracker.reply(4, threads()), Evidence::Read(_)));
    }
}

#[test]
fn rejecting_a_restart_cannot_reuse_a_stop_already_claimed_by_a_resume() {
    for restart_first in [true, false] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, RequestCommand::from_raw("CONTINUE", None));
        tracker.reply(1, ResponseBody::Continue(Default::default()));
        tracker.dispatch(2, RequestCommand::from_raw("NEXT", None));
        tracker.dispatch(3, RequestCommand::Restart(None));
        stop_all(&mut tracker);
        if restart_first {
            tracker.answer(3, ResponseBody::Restart, false);
            tracker.reply(2, ResponseBody::Next);
        } else {
            tracker.reply(2, ResponseBody::Next);
            tracker.answer(3, ResponseBody::Restart, false);
        }
        tracker.dispatch(4, RequestCommand::Threads);
        assert_eq!(tracker.reply(4, threads()), Evidence::Uncertain);
        stop_all(&mut tracker);
        tracker.dispatch(5, RequestCommand::Threads);
        assert!(matches!(tracker.reply(5, threads()), Evidence::Read(_)));
    }
}

#[test]
fn a_restart_that_already_stopped_does_not_claim_the_next_step() {
    for restart_first in [true, false] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, RequestCommand::Restart(None));
        tracker.event(EventKind::Stopped(StoppedEventBody {
            thread_id: Some(ThreadId(1)),
            all_threads_stopped: Some(false),
            ..Default::default()
        }));
        if restart_first {
            tracker.reply(1, ResponseBody::Restart);
        }
        tracker.dispatch(2, RequestCommand::from_raw("NEXT", None));
        stop_all(&mut tracker);
        tracker.reply(2, ResponseBody::Next);
        if !restart_first {
            tracker.reply(1, ResponseBody::Restart);
        }
        tracker.dispatch(3, RequestCommand::Threads);
        assert!(matches!(tracker.reply(3, threads()), Evidence::Read(_)));
    }
}

#[test]
fn an_unidentified_packet_is_not_a_reply_even_at_a_later_stop() {
    for write_first in [true, false] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, RequestCommand::SetVariable(Default::default()));
        tracker.dispatch(2, RequestCommand::from_raw("NEXT", None));
        tracker.lose_packet();
        tracker.event(EventKind::Continued(Default::default()));
        stop_all(&mut tracker);
        tracker.dispatch(3, RequestCommand::Evaluate(Default::default()));
        tracker.reply(3, ResponseBody::Evaluate(Default::default()));
        if write_first {
            tracker.reply(1, ResponseBody::SetVariable(Default::default()));
        } else {
            tracker.answer(2, ResponseBody::Next, false);
        }
        stop_all(&mut tracker);
        assert_eq!(tracker.read_threads(4), Evidence::Uncertain);
        if write_first {
            tracker.answer(2, ResponseBody::Next, false);
        } else {
            tracker.reply(1, ResponseBody::SetVariable(Default::default()));
        }
        assert!(matches!(tracker.read_threads(5), Evidence::Read(_)));
    }
}

#[test]
fn a_confirmed_restart_retires_writes_to_the_previous_debuggee_only() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::SetVariable(Default::default()));
    tracker.lose_packet();
    tracker.event(EventKind::Stopped(StoppedEventBody {
        thread_id: Some(ThreadId(1)),
        ..Default::default()
    }));
    assert_eq!(tracker.read_threads(2), Evidence::Uncertain);
    tracker.dispatch(3, RequestCommand::Restart(None));
    stop_all(&mut tracker);
    tracker.answer(3, ResponseBody::Restart, false);
    tracker.reply(3, ResponseBody::Restart);
    assert_eq!(tracker.read_threads(4), Evidence::Uncertain);
    tracker.dispatch(5, RequestCommand::Restart(None));
    stop_all(&mut tracker);
    tracker.dispatch(6, RequestCommand::Threads);
    tracker.reply(5, ResponseBody::Restart);
    assert_eq!(tracker.reply(6, threads()), Evidence::Uncertain);
    assert!(matches!(tracker.read_threads(7), Evidence::Read(_)));
}

#[test]
fn a_restart_never_retires_a_newer_write_to_the_same_target_type() {
    for (command, body) in [
        (
            RequestCommand::SetVariable(Default::default()),
            ResponseBody::SetVariable(Default::default()),
        ),
        (
            RequestCommand::SetExpression(Default::default()),
            ResponseBody::SetExpression(Default::default()),
        ),
        (
            RequestCommand::WriteMemory(Default::default()),
            ResponseBody::WriteMemory(Default::default()),
        ),
    ] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, command.clone());
        tracker.lose_packet();
        tracker.dispatch(2, RequestCommand::Restart(None));
        stop_all(&mut tracker);
        tracker.dispatch(3, command);
        tracker.reply(2, ResponseBody::Restart);
        assert_eq!(tracker.read_threads(4), Evidence::Uncertain);
        tracker.reply(3, body);
        assert!(matches!(tracker.read_threads(5), Evidence::Read(_)));
    }
}

#[test]
fn a_restart_cannot_retire_writes_after_the_gap_or_moves_after_dispatch() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::SetVariable(Default::default()));
    tracker.lose_packet();
    tracker.dispatch(2, RequestCommand::Evaluate(Default::default()));
    tracker.dispatch(3, RequestCommand::Restart(None));
    stop_all(&mut tracker);
    tracker.dispatch(4, RequestCommand::from_raw("NEXT", None));
    tracker.dispatch(5, RequestCommand::SetVariable(Default::default()));
    tracker.reply(3, ResponseBody::Restart);
    tracker.reply(1, ResponseBody::SetVariable(Default::default()));
    tracker.answer(4, ResponseBody::Next, false);
    tracker.reply(5, ResponseBody::SetVariable(Default::default()));
    assert_eq!(tracker.read_threads(6), Evidence::Uncertain);
    tracker.answer(2, ResponseBody::Evaluate(Default::default()), false);
    assert!(matches!(tracker.read_threads(7), Evidence::Read(_)));
}

#[test]
fn explicit_session_end_retires_even_unanswered_writes_and_raw_moves() {
    for end in [
        EventKind::Exited(Default::default()),
        EventKind::Terminated(None),
    ] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, RequestCommand::Evaluate(Default::default()));
        tracker.dispatch(2, RequestCommand::from_raw("NEXT", None));
        tracker.event(end);
        tracker.dispatch(3, RequestCommand::SetVariable(Default::default()));
        stop_all(&mut tracker);
        tracker.reply(2, ResponseBody::Next);
        assert_eq!(tracker.read_threads(4), Evidence::Uncertain);
        tracker.reply(3, ResponseBody::SetVariable(Default::default()));
        assert!(matches!(tracker.read_threads(5), Evidence::Read(_)));
    }
}

#[test]
fn a_successful_relaunch_retires_only_prior_requests() {
    for (start, reply) in [
        (
            RequestCommand::Launch(Default::default()),
            ResponseBody::Launch,
        ),
        (
            RequestCommand::Attach(Default::default()),
            ResponseBody::Attach,
        ),
    ] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, RequestCommand::Evaluate(Default::default()));
        tracker.dispatch(2, RequestCommand::from_raw("NEXT", None));
        tracker.dispatch(3, start.clone());
        tracker.answer(3, reply.clone(), false);
        stop_all(&mut tracker);
        assert_eq!(tracker.read_threads(4), Evidence::Uncertain);
        tracker.dispatch(5, start);
        tracker.dispatch(6, RequestCommand::SetVariable(Default::default()));
        stop_all(&mut tracker);
        tracker.reply(5, reply);
        assert_eq!(tracker.read_threads(7), Evidence::Uncertain);
        tracker.reply(6, ResponseBody::SetVariable(Default::default()));
        assert!(matches!(tracker.read_threads(8), Evidence::Read(_)));
    }
}

#[test]
fn a_disconnect_requires_confirmation_and_must_not_reopen_the_old_stop() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::SetVariable(Default::default()));
    tracker.dispatch(2, RequestCommand::Terminate(None));
    tracker.reply(2, ResponseBody::Terminate);
    tracker.dispatch(3, RequestCommand::Disconnect(None));
    tracker.answer(3, ResponseBody::Disconnect, false);
    stop_all(&mut tracker);
    assert_eq!(tracker.read_threads(4), Evidence::Uncertain);
    tracker.dispatch(
        5,
        RequestCommand::Disconnect(Some(DisconnectArguments {
            restart: Some(true),
            ..Default::default()
        })),
    );
    tracker.reply(5, ResponseBody::Disconnect);
    stop_all(&mut tracker);
    assert_eq!(tracker.read_threads(6), Evidence::Uncertain);
    tracker.dispatch(7, RequestCommand::Disconnect(None));
    tracker.reply(7, ResponseBody::Disconnect);
    assert_eq!(tracker.read_threads(8), Evidence::Uncertain);
    stop_all(&mut tracker);
    assert!(matches!(tracker.read_threads(9), Evidence::Read(_)));
}

#[test]
fn a_gap_during_sparse_overflow_does_not_absorb_later_spills() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    let spill = MAX_PENDING as i64 * 64;
    for seq in (0..=spill).step_by(64) {
        tracker.dispatch(seq, RequestCommand::SetVariable(Default::default()));
    }
    tracker.lose_packet();
    tracker.dispatch(spill + 1, RequestCommand::Launch(Default::default()));
    tracker.dispatch(spill + 2, RequestCommand::Evaluate(Default::default()));
    tracker.dispatch(spill + 3, RequestCommand::Threads);
    tracker.reply(spill + 1, ResponseBody::Launch);
    stop_all(&mut tracker);
    assert_eq!(tracker.read_threads(spill + 4), Evidence::Uncertain);
    tracker.answer(spill + 2, ResponseBody::Evaluate(Default::default()), false);
    assert!(matches!(tracker.read_threads(spill + 5), Evidence::Read(_)));
}

#[test]
fn an_exit_during_restart_does_not_retire_work_for_the_new_debuggee() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::Evaluate(Default::default()));
    tracker.dispatch(2, RequestCommand::Restart(None));
    tracker.dispatch(3, RequestCommand::SetVariable(Default::default()));
    tracker.dispatch(4, RequestCommand::from_raw("NEXT", None));
    tracker.event(EventKind::Exited(Default::default()));
    stop_all(&mut tracker);
    tracker.reply(2, ResponseBody::Restart);
    assert!(tracker.observed.execution(&tracker.state).moving);
    tracker.answer(4, ResponseBody::Next, false);
    assert_eq!(tracker.read_threads(5), Evidence::Uncertain);
    tracker.reply(3, ResponseBody::SetVariable(Default::default()));
    assert!(matches!(tracker.read_threads(6), Evidence::Read(_)));
}

#[test]
fn movement_pressure_does_not_move_the_write_lifetime_boundary() {
    for newer in [false, true] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        let restart = MAX_PENDING as i64 + 3;
        for seq in 1..=MAX_PENDING as i64 {
            tracker.dispatch(seq, RequestCommand::from_raw("NEXT", None));
        }
        tracker.dispatch(restart - 2, RequestCommand::Restart(None));
        if !newer {
            tracker.dispatch(restart - 1, RequestCommand::SetVariable(Default::default()));
        }
        tracker.dispatch(restart, RequestCommand::Restart(None));
        for seq in 1..=MAX_PENDING as i64 {
            tracker.answer(seq, ResponseBody::Next, false);
        }
        tracker.answer(restart - 2, ResponseBody::Restart, false);
        if newer {
            tracker.dispatch(restart + 1, RequestCommand::SetVariable(Default::default()));
            tracker.event(EventKind::Exited(Default::default()));
        }
        tracker.reply(restart, ResponseBody::Restart);
        stop_all(&mut tracker);
        assert_eq!(
            matches!(tracker.read_threads(restart + 2), Evidence::Read(_)),
            !newer
        );
        if newer {
            tracker.reply(restart + 1, ResponseBody::SetVariable(Default::default()));
            assert!(matches!(
                tracker.read_threads(restart + 3),
                Evidence::Read(_)
            ));
        }
    }
}

#[test]
fn even_an_untracked_start_protects_later_writes_from_an_old_exit() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    let last = MAX_PENDING as i64 + 1;
    for seq in 1..=last {
        tracker.dispatch(seq, RequestCommand::Restart(None));
    }
    for seq in 1..last {
        tracker.answer(seq, ResponseBody::Restart, false);
    }
    tracker.dispatch(last + 1, RequestCommand::SetVariable(Default::default()));
    tracker.event(EventKind::Exited(Default::default()));
    tracker.reply(last, ResponseBody::Restart);
    stop_all(&mut tracker);
    assert_eq!(tracker.read_threads(last + 2), Evidence::Uncertain);
    tracker.reply(last + 1, ResponseBody::SetVariable(Default::default()));
    assert!(matches!(tracker.read_threads(last + 3), Evidence::Read(_)));
}

#[test]
fn a_lost_move_spill_does_not_swallow_a_later_restart_or_new_spill() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    for seq in 1..=MAX_PENDING as i64 + 1 {
        tracker.dispatch(seq, RequestCommand::from_raw("NEXT", None));
    }
    tracker.lose_packet();
    tracker.dispatch(300, RequestCommand::Restart(None));
    tracker.dispatch(301, RequestCommand::from_raw("NEXT", None));
    tracker.reply(300, ResponseBody::Restart);
    stop_all(&mut tracker);
    assert_eq!(tracker.read_threads(302), Evidence::Uncertain);
    tracker.reply(301, ResponseBody::Next);
    assert_eq!(tracker.read_threads(303), Evidence::Uncertain);
    stop_all(&mut tracker);
    assert!(matches!(tracker.read_threads(304), Evidence::Read(_)));
}

#[test]
fn a_lost_raw_move_needs_fresh_state_even_after_the_synthetic_reply() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::from_raw("NEXT", None));
    tracker.drop_reply(1, "NEXT");
    tracker.event(EventKind::Stopped(StoppedEventBody {
        thread_id: Some(ThreadId(1)),
        ..Default::default()
    }));
    assert_eq!(tracker.read_threads(2), Evidence::Uncertain);
    stop_all(&mut tracker);
    assert!(matches!(tracker.read_threads(3), Evidence::Read(_)));
}

#[test]
fn an_identified_drop_accounts_for_its_own_write_only() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::Evaluate(Default::default()));
    tracker.dispatch(2, RequestCommand::SetVariable(Default::default()));
    tracker.drop_reply(2, "setVariable");
    tracker.dispatch(3, RequestCommand::Restart(None));
    tracker.reply(3, ResponseBody::Restart);
    stop_all(&mut tracker);
    assert_eq!(tracker.read_threads(4), Evidence::Uncertain);
    tracker.reply(1, ResponseBody::Evaluate(Default::default()));
    assert!(matches!(tracker.read_threads(5), Evidence::Read(_)));
}

#[test]
fn a_synthetic_failure_is_not_an_adapter_rejection() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::from_raw("CONTINUE", None));
    tracker.observed.dropped(
        &tracker.state,
        &DroppedKind::Response {
            request_seq: Seq(1),
            command: "CONTINUE".into(),
        },
    );
    tracker.answer(1, ResponseBody::Continue(Default::default()), false);
    tracker.dispatch(2, RequestCommand::Threads);
    assert_eq!(tracker.reply(2, threads()), Evidence::Uncertain);
}

#[test]
fn overflow_needs_both_the_replies_and_fresh_execution_evidence() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::Evaluate(Default::default()));
    let last = MAX_PENDING as i64 + 2;
    for n in 2..=last {
        tracker.dispatch(n, RequestCommand::from_raw("NEXT", None));
    }
    stop_all(&mut tracker);
    for seq in 2..last {
        tracker.answer(seq, ResponseBody::Next, false);
    }
    tracker.reply(1, ResponseBody::Evaluate(Default::default()));
    stop_all(&mut tracker);
    tracker.dispatch(1000, RequestCommand::Threads);
    assert_eq!(tracker.reply(1000, threads()), Evidence::Uncertain);
    tracker.reply(last, ResponseBody::Next);
    tracker.dispatch(1001, RequestCommand::Threads);
    assert_eq!(tracker.reply(1001, threads()), Evidence::Uncertain);
    stop_all(&mut tracker);
    tracker.dispatch(1002, RequestCommand::Threads);
    assert!(matches!(tracker.reply(1002, threads()), Evidence::Read(_)));
}

#[test]
fn a_write_burst_is_fenced_until_its_last_matching_reply_in_any_order() {
    let n = 2 * MAX_PENDING as i64 + 1;
    for last in [1, MAX_PENDING as i64 + 1, n] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        for seq in 1..=n {
            tracker.dispatch(seq, RequestCommand::SetVariable(Default::default()));
        }
        let write = || ResponseBody::SetVariable(Default::default());
        for seq in (1..=n).rev().filter(|seq| *seq != last) {
            tracker.answer(seq, write(), seq % 2 == 0);
        }
        tracker.reply(n + 1, write());
        tracker.reply(if last == n { n - 1 } else { n }, write());
        tracker.event(EventKind::Stopped(StoppedEventBody {
            all_threads_stopped: Some(true),
            ..Default::default()
        }));
        tracker.dispatch(n + 2, RequestCommand::Threads);
        assert_eq!(tracker.reply(n + 2, threads()), Evidence::Uncertain);
        tracker.reply(last, write());
        tracker.dispatch(n + 3, RequestCommand::Threads);
        assert!(
            matches!(tracker.reply(n + 3, threads()), Evidence::Read(_)),
            "last = {last}"
        );
    }
}

#[test]
fn exhausting_the_sparse_write_budget_drains_without_a_new_stop() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    let write = || RequestCommand::SetVariable(Default::default());
    let reply = || ResponseBody::SetVariable(Default::default());
    let spill = MAX_PENDING as i64 * 64;
    for seq in (0..=spill).step_by(64) {
        tracker.dispatch(seq, write());
    }
    tracker.dispatch(spill + 1, RequestCommand::Threads);
    tracker.dispatch(spill + 2, write());
    assert_eq!(tracker.observed.target_writes.blocks.len(), MAX_PENDING);
    for seq in (0..spill).step_by(64) {
        tracker.reply(seq, reply());
    }
    tracker.reply(0, reply());
    tracker.reply(spill + 3, reply());
    tracker.answer(spill + 2, reply(), false);
    assert_eq!(tracker.reply(spill + 1, threads()), Evidence::Uncertain);
    tracker.dispatch(spill + 3, RequestCommand::Threads);
    tracker.reply(spill, reply());
    assert!(tracker.observed.target_writes.is_clear());
    tracker.dispatch(spill + 4, RequestCommand::Threads);
    assert_eq!(tracker.reply(spill + 3, threads()), Evidence::Uncertain);
    assert!(matches!(
        tracker.reply(spill + 4, threads()),
        Evidence::Read(_)
    ));
    assert!(tracker.observed.target_writes.is_clear());
}

#[test]
fn a_read_after_the_last_spill_does_not_hold_the_barrier_open() {
    let mut writes = Writes::default();
    let spill = MAX_PENDING as i64 * 64;
    for i in (0..=spill).step_by(64) {
        writes.dispatch(Seq(i), true);
    }
    for i in (0..spill).step_by(64) {
        assert!(writes.remove(Seq(i)));
    }
    writes.dispatch(Seq(spill + 1), false);
    writes.dispatch(Seq(spill + 2), true);
    writes.remove(Seq(spill));
    assert!(!writes.is_clear());
    writes.remove(Seq(spill + 2));
    assert!(writes.is_clear());
}

#[test]
fn a_duplicate_cannot_stand_in_for_a_missing_reply_during_drain() {
    let mut drain = Drain::new(Seq(8));
    drain.dispatch(Seq(8), true);
    drain.dispatch(Seq(9), true);
    assert!(!drain.answered(Seq(8)));
    assert!(!drain.answered(Seq(8)));
}

#[test]
fn movement_overflow_and_write_overflow_do_not_share_a_release_condition() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    for i in 1..=MAX_PENDING as i64 {
        tracker.dispatch(i, RequestCommand::from_raw("CONTINUE", None));
    }
    tracker.dispatch(1000, RequestCommand::Evaluate(Default::default()));
    tracker.dispatch(1001, RequestCommand::Threads);
    tracker.dispatch(1002, RequestCommand::SetVariable(Default::default()));
    tracker.event(EventKind::Stopped(StoppedEventBody {
        all_threads_stopped: Some(true),
        ..Default::default()
    }));
    tracker.reply(1002, ResponseBody::SetVariable(Default::default()));
    tracker.reply(1001, threads());
    tracker.reply(1, ResponseBody::Continue(Default::default()));
    for seq in 2..=MAX_PENDING as i64 {
        tracker.answer(seq, ResponseBody::Continue(Default::default()), false);
    }
    tracker.dispatch(1003, RequestCommand::Threads);
    assert_eq!(tracker.reply(1003, threads()), Evidence::Uncertain);
    tracker.answer(1000, ResponseBody::Evaluate(Default::default()), false);
    tracker.dispatch(1004, RequestCommand::Threads);
    assert!(matches!(tracker.reply(1004, threads()), Evidence::Read(_)));
}

#[test]
fn pending_overflow_never_reassigns_a_dropped_reply() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    for seq in 0..=MAX_PENDING {
        tracker.dispatch(seq as i64, RequestCommand::Threads);
    }
    assert!(tracker.observed.pending.len() <= MAX_PENDING);
    assert_eq!(tracker.reply(0, threads()), Evidence::Uncertain);
    tracker.dispatch(1000, RequestCommand::Threads);
    assert!(matches!(tracker.reply(1000, threads()), Evidence::Read(_)));
}
