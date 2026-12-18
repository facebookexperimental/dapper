// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use dapper_dap_protocol::data_types::Scope;
use dapper_dap_protocol::data_types::StackFrame;
use dapper_dap_protocol::data_types::Variable;
use dapper_dap_protocol::requests::ScopesArguments;
use dapper_dap_protocol::requests::VariablesArguments;
use dapper_dap_protocol::responses::ScopesResponseBody;
use dapper_dap_protocol::responses::StackTraceResponseBody;
use dapper_dap_protocol::responses::VariablesResponseBody;

use super::*;

fn scopes(frame: i64) -> RequestCommand {
    RequestCommand::Scopes(ScopesArguments {
        frame_id: FrameId(frame),
        ..Default::default()
    })
}

fn variables(reference: i64) -> RequestCommand {
    RequestCommand::Variables(VariablesArguments {
        variables_reference: VariablesReference(reference),
        ..Default::default()
    })
}

fn frames(ids: impl IntoIterator<Item = i64>) -> ResponseBody {
    ResponseBody::StackTrace(StackTraceResponseBody {
        stack_frames: ids
            .into_iter()
            .map(|id| StackFrame {
                id: FrameId(id),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    })
}

fn scope(reference: i64) -> ResponseBody {
    ResponseBody::Scopes(ScopesResponseBody {
        scopes: vec![Scope {
            variables_reference: VariablesReference(reference),
            ..Default::default()
        }],
        ..Default::default()
    })
}

fn child(reference: i64) -> ResponseBody {
    ResponseBody::Variables(VariablesResponseBody {
        variables: vec![Variable {
            variables_reference: VariablesReference(reference),
            ..Default::default()
        }],
        ..Default::default()
    })
}

fn parent(evidence: Evidence) -> Option<Seq> {
    let Evidence::Read(read) = evidence else {
        panic!("expected a linked read")
    };
    read.parent
}

#[test]
fn descendants_follow_backend_sequences_on_a_partial_stop() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    assert_eq!(parent(tracker.reply(1, frames([7]))), None);
    tracker.dispatch(2, scopes(7));
    assert_eq!(parent(tracker.reply(2, scope(7))), Some(Seq(1)));
    tracker.dispatch(3, variables(7));
    assert_eq!(parent(tracker.reply(3, child(9))), Some(Seq(2)));
    tracker.dispatch(4, variables(9));
    assert_eq!(parent(tracker.reply(4, child(0))), Some(Seq(3)));
    tracker.dispatch(5, variables(0));
    assert_eq!(tracker.reply(5, child(10)), Evidence::Uncertain);
    tracker.dispatch(6, variables(10));
    assert_eq!(tracker.reply(6, child(0)), Evidence::Uncertain);
}

#[test]
fn automatic_expansion_cannot_follow_reissued_handles_after_a_stop() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    tracker.reply(1, frames([7]));
    tracker.dispatch(2, scopes(7));
    tracker.reply(2, scope(8));
    tracker.event(EventKind::Continued(Default::default()));
    tracker.event(EventKind::Stopped(StoppedEventBody {
        thread_id: Some(ThreadId(2)),
        reason: StoppedReason::Breakpoint,
        ..Default::default()
    }));
    tracker.dispatch(3, stack(2));
    tracker.reply(3, frames([7]));
    tracker.dispatch(4, scopes(7));
    assert_eq!(parent(tracker.reply(4, scope(8))), Some(Seq(3)));

    let mut expand = |seq, command, issuer, body| {
        let request = dap::Request {
            seq: Seq(seq),
            command,
        };
        tracker.observed.dispatch(
            &tracker.state,
            &request,
            Origin::Secondary,
            Some(Seq(issuer)),
        );
        tracker.reply(seq, body)
    };
    assert_eq!(expand(5, scopes(7), 1, scope(9)), Evidence::Uncertain);
    assert_eq!(expand(6, variables(8), 2, child(0)), Evidence::Uncertain);
    assert_eq!(parent(expand(7, variables(8), 4, child(0))), Some(Seq(4)));
    assert_eq!(parent(expand(8, scopes(7), 3, scope(10))), Some(Seq(3)));
}

#[test]
fn a_parent_must_be_known_at_dispatch_and_still_unique_at_reply() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    tracker.dispatch(2, scopes(7));
    tracker.reply(1, frames([7, 8]));
    assert_eq!(tracker.reply(2, scope(10)), Evidence::Uncertain);
    tracker.dispatch(3, scopes(7));
    tracker.dispatch(4, stack(1));
    tracker.reply(4, frames([7]));
    assert_eq!(tracker.reply(3, scope(11)), Evidence::Uncertain);
    tracker.dispatch(5, scopes(7));
    assert_eq!(tracker.reply(5, scope(12)), Evidence::Uncertain);
    tracker.dispatch(6, scopes(8));
    assert_eq!(parent(tracker.reply(6, scope(13))), Some(Seq(1)));
    tracker.dispatch(7, variables(13));
    tracker.dispatch(8, scopes(8));
    tracker.reply(8, scope(13));
    assert_eq!(tracker.reply(7, child(14)), Evidence::Uncertain);
    tracker.dispatch(9, variables(14));
    assert_eq!(tracker.reply(9, child(0)), Evidence::Uncertain);
}

#[test]
fn an_unlinked_reply_can_revoke_a_handle_but_never_grant_one() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    tracker.reply(1, frames([7, 8]));
    tracker.dispatch(2, scopes(7));
    assert_eq!(tracker.reply(99, frames([7, 9])), Evidence::Uncertain);
    assert_eq!(tracker.reply(2, scope(1)), Evidence::Uncertain);
    tracker.dispatch(3, scopes(9));
    assert_eq!(tracker.reply(3, scope(2)), Evidence::Uncertain);
    tracker.dispatch(4, scopes(8));
    assert_eq!(parent(tracker.reply(4, scope(3))), Some(Seq(1)));
}

#[test]
fn an_unreadable_child_refresh_keeps_its_issuer_but_a_late_reply_does_not() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    tracker.reply(1, frames([7]));
    tracker.dispatch(2, scopes(7));
    tracker.dispatch(3, scopes(7));
    assert_eq!(
        tracker.reply(2, threads()),
        Evidence::Unavailable {
            request: ReadRequest::Scopes {
                frame_id: FrameId(7)
            },
            parent: Some(Seq(1))
        }
    );
    tracker.event(EventKind::Invalidated(Default::default()));
    assert_eq!(tracker.reply(3, threads()), Evidence::Uncertain);
}

#[test]
fn invalidation_retires_parents_without_freeing_their_ids() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    tracker.reply(1, frames([1]));
    tracker.dispatch(2, scopes(1));
    tracker.event(EventKind::Invalidated(Default::default()));
    tracker.dispatch(3, scopes(1));
    assert_eq!(tracker.reply(3, scope(8)), Evidence::Uncertain);
    tracker.dispatch(4, stack(1));
    tracker.reply(4, frames([1, 2]));
    assert_eq!(tracker.reply(2, scope(9)), Evidence::Uncertain);
    tracker.dispatch(5, scopes(1));
    assert_eq!(tracker.reply(5, scope(10)), Evidence::Uncertain);
    tracker.dispatch(6, scopes(2));
    assert_eq!(parent(tracker.reply(6, scope(11))), Some(Seq(4)));
    tracker.dispatch(7, variables(9));
    assert_eq!(tracker.reply(7, child(0)), Evidence::Uncertain);
    tracker.dispatch(8, RequestCommand::SetVariable(Default::default()));
    tracker.reply(8, ResponseBody::SetVariable(Default::default()));
    tracker.dispatch(9, variables(11));
    assert_eq!(tracker.reply(9, child(0)), Evidence::Uncertain);
}

#[test]
fn a_mutation_cannot_reassign_an_ambiguous_frame_to_another_thread() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    stop_all(&mut tracker);
    for seq in 1..=2 {
        tracker.dispatch(seq, stack(1));
        tracker.reply(seq, frames([7]));
    }
    tracker.dispatch(3, RequestCommand::SetVariable(Default::default()));
    tracker.reply(3, ResponseBody::SetVariable(Default::default()));
    tracker.dispatch(4, stack(2));
    tracker.reply(4, frames([7, 8]));
    tracker.dispatch(5, scopes(7));
    assert_eq!(tracker.reply(5, scope(10)), Evidence::Uncertain);
    tracker.dispatch(6, scopes(8));
    assert_eq!(parent(tracker.reply(6, scope(11))), Some(Seq(4)));
}

#[test]
fn rejected_mutations_preserve_unique_parents_but_not_pending_reads() {
    for (command, response) in [
        (
            RequestCommand::SetVariable(Default::default()),
            ResponseBody::SetVariable(Default::default()),
        ),
        (
            RequestCommand::Continue(Default::default()),
            ResponseBody::Continue(Default::default()),
        ),
    ] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, stack(1));
        tracker.reply(1, frames([7]));
        tracker.dispatch(2, scopes(7));
        tracker.reply(2, scope(8));
        tracker.dispatch(3, variables(8));
        tracker.dispatch(4, command);
        tracker.dispatch(5, scopes(7));
        tracker.answer(4, response, false);
        assert_eq!(tracker.reply(3, child(9)), Evidence::Uncertain);
        assert_eq!(tracker.reply(5, scope(10)), Evidence::Uncertain);
        tracker.dispatch(6, scopes(7));
        assert_eq!(parent(tracker.reply(6, scope(11))), Some(Seq(1)));
        tracker.dispatch(7, variables(8));
        assert_eq!(parent(tracker.reply(7, child(0))), Some(Seq(2)));
    }
}

fn filtered_variables(reference: i64) -> [RequestCommand; 4] {
    use dapper_dap_protocol::enums::VariablesFilter;

    [
        None,
        Some(VariablesFilter::Named),
        Some(VariablesFilter::Indexed),
        Some(VariablesFilter::Other("vendor".into())),
    ]
    .map(|filter| {
        RequestCommand::Variables(VariablesArguments {
            variables_reference: VariablesReference(reference),
            filter,
            ..Default::default()
        })
    })
}

#[test]
fn same_stop_changes_never_turn_seen_or_unscanned_handles_into_fresh_ones() {
    fn check(change: impl Fn(&mut Tracker)) {
        use dapper_dap_protocol::events::UnknownEvent;

        for (id, lost_output) in [(7, false), (8, false), (9, false), (9, true)] {
            let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
            tracker.dispatch(1, stack(1));
            tracker.reply(1, frames([1, 2, 2]));
            tracker.dispatch(2, scopes(1));
            tracker.reply(2, scope(7));
            tracker.reply(99, scope(8));
            if lost_output {
                tracker.event(EventKind::Unknown(UnknownEvent {
                    event: "output".into(),
                    body: None,
                    extra: Default::default(),
                }));
            }
            change(&mut tracker);
            tracker.dispatch(4, stack(1));
            tracker.reply(4, frames([1, 2, 3]));
            for id in [1, 2] {
                tracker.dispatch(id + 4, scopes(id));
                assert_eq!(tracker.reply(id + 4, scope(0)), Evidence::Uncertain);
            }
            tracker.dispatch(7, scopes(3));
            assert_eq!(parent(tracker.reply(7, scope(id))), Some(Seq(4)));
            for (seq, request) in (8..).zip(filtered_variables(id)) {
                tracker.dispatch(seq, request);
                let evidence = tracker.reply(seq, child(0));
                if id == 9 && !lost_output {
                    assert_eq!(parent(evidence), Some(Seq(7)));
                } else {
                    assert_eq!(evidence, Evidence::Uncertain);
                }
            }
        }
    }

    check(|t| {
        t.dispatch(3, RequestCommand::SetVariable(Default::default()));
        t.reply(3, ResponseBody::SetVariable(Default::default()));
    });
    check(|t| {
        t.dispatch(3, RequestCommand::Continue(Default::default()));
        t.answer(3, ResponseBody::Continue(Default::default()), false);
    });
    check(|t| {
        use dapper_dap_protocol::requests::ContinueArguments;
        use dapper_dap_protocol::responses::ContinueResponseBody;

        t.dispatch(
            3,
            RequestCommand::Continue(ContinueArguments {
                thread_id: ThreadId(2),
                single_thread: Some(true),
                ..Default::default()
            }),
        );
        t.reply(
            3,
            ResponseBody::Continue(ContinueResponseBody {
                all_threads_continued: Some(false),
                ..Default::default()
            }),
        );
    });
    for event in [
        EventKind::Invalidated(Default::default()),
        EventKind::Memory(Default::default()),
        EventKind::Thread(Default::default()),
        EventKind::Process(Default::default()),
        EventKind::Stopped(StoppedEventBody {
            thread_id: Some(ThreadId(2)),
            ..Default::default()
        }),
        EventKind::Stopped(StoppedEventBody {
            all_threads_stopped: Some(true),
            ..Default::default()
        }),
        EventKind::Stopped(StoppedEventBody {
            thread_id: Some(ThreadId(1)),
            reason: StoppedReason::Breakpoint,
            ..Default::default()
        }),
    ] {
        check(|t| {
            t.event(event.clone());
        });
    }
    check(|t| {
        t.observed.dropped(
            &t.state,
            &DroppedKind::Event {
                event: "invalidated".into(),
            },
        );
    });
}

#[test]
fn truncated_pages_cannot_prove_uniqueness_or_hide_reuse() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    tracker.reply(1, frames([199]));
    tracker.dispatch(2, stack(1));
    assert_eq!(parent(tracker.reply(2, frames(0..200))), None);
    tracker.dispatch(3, stack(1));
    tracker.reply(3, frames([1, 198, 199]));
    for id in [1, 198, 199] {
        tracker.dispatch(3 + id, scopes(id));
        assert_eq!(tracker.reply(3 + id, scope(10)), Evidence::Uncertain);
    }
}

#[test]
fn unseen_untrusted_issuers_compete_with_later_pages() {
    use dapper_dap_protocol::events::OutputEventBody;
    use dapper_dap_protocol::responses::EvaluateResponseBody;
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, RequestCommand::Evaluate(Default::default()));
    tracker.reply(
        1,
        ResponseBody::Evaluate(EvaluateResponseBody {
            variables_reference: VariablesReference(11),
            ..Default::default()
        }),
    );
    let output = |id| {
        EventKind::Output(OutputEventBody {
            variables_reference: Some(VariablesReference(id)),
            ..Default::default()
        })
    };
    assert_eq!(tracker.event(output(12)), None);
    tracker.reply(99, scope(13));
    tracker.dispatch(2, stack(1));
    tracker.reply(2, frames([1]));
    for id in 11..=14 {
        tracker.dispatch(id, scopes(1));
        tracker.reply(id, scope(id));
        tracker.dispatch(id + 10, variables(id));
        if id == 14 {
            tracker.event(output(id));
        }
        assert_eq!(tracker.reply(id + 10, child(0)), Evidence::Uncertain);
    }
}

#[test]
fn only_a_resume_or_process_replacement_starts_a_new_handle_lifetime() {
    for boundary in [
        EventKind::Continued(Default::default()),
        EventKind::Exited(Default::default()),
        EventKind::Terminated(None),
    ] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        for seq in 0..=MAX_PENDING {
            tracker.dispatch(seq as i64, stack(1));
        }
        tracker.dispatch(300, RequestCommand::SetVariable(Default::default()));
        tracker.reply(300, ResponseBody::SetVariable(Default::default()));
        tracker.event(EventKind::Invalidated(Default::default()));
        tracker.dispatch(301, stack(1));
        assert_eq!(parent(tracker.reply(301, frames([7]))), None);
        tracker.dispatch(302, scopes(7));
        assert_eq!(tracker.reply(302, scope(8)), Evidence::Uncertain);
        tracker.event(boundary);
        stop_all(&mut tracker);
        tracker.dispatch(303, stack(1));
        tracker.reply(303, frames([7]));
        tracker.dispatch(304, scopes(7));
        assert_eq!(parent(tracker.reply(304, scope(8))), Some(Seq(303)));
        tracker.dispatch(305, variables(8));
        assert_eq!(parent(tracker.reply(305, child(0))), Some(Seq(304)));
    }
}

#[test]
fn unidentified_loss_revokes_both_namespaces_until_execution_resumes() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    tracker.reply(1, frames([7]));
    tracker.dispatch(2, scopes(7));
    tracker.reply(2, scope(8));
    tracker.dispatch(3, variables(8));
    tracker
        .observed
        .dropped(&tracker.state, &DroppedKind::Unidentified);
    let lineage = &tracker.observed.lineage;
    assert!(lineage.frames.get(&FrameId(7)).is_none());
    assert!(lineage.variables.get(&VariablesReference(8)).is_none());
    assert_eq!(tracker.reply(3, child(9)), Evidence::Uncertain);
    tracker.event(EventKind::Stopped(StoppedEventBody {
        thread_id: Some(ThreadId(1)),
        ..Default::default()
    }));
    for (seq, request, body) in [(4, scopes(7), scope(10)), (5, variables(8), child(0))] {
        tracker.dispatch(seq, request);
        assert_eq!(tracker.reply(seq, body), Evidence::Uncertain);
    }
    tracker.event(EventKind::Stopped(StoppedEventBody {
        all_threads_stopped: Some(true),
        ..Default::default()
    }));
    tracker.dispatch(6, stack(1));
    tracker.reply(6, frames([7]));
    tracker.dispatch(7, scopes(7));
    assert_eq!(tracker.reply(7, scope(99)), Evidence::Uncertain);
    tracker.dispatch(8, RequestCommand::Continue(Default::default()));
    tracker.reply(8, ResponseBody::Continue(Default::default()));
    stop_all(&mut tracker);
    tracker.dispatch(9, stack(1));
    tracker.reply(9, frames([7]));
    tracker.dispatch(10, scopes(7));
    assert_eq!(parent(tracker.reply(10, scope(8))), Some(Seq(9)));
    tracker.dispatch(11, variables(8));
    assert_eq!(parent(tracker.reply(11, child(0))), Some(Seq(10)));
}

#[test]
fn a_synthetic_failure_or_spilled_write_cannot_keep_a_parent_trusted() {
    for spill in [false, true] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, stack(1));
        tracker.reply(1, frames([7]));
        let write = || RequestCommand::WriteMemory(Default::default());
        let body = || ResponseBody::WriteMemory(Default::default());
        if spill {
            let last = (MAX_PENDING as i64 + 1) * 64;
            for seq in (64..=last).step_by(64) {
                tracker.dispatch(seq, write());
            }
            tracker.reply(last, body());
            for seq in (64..last).step_by(64) {
                tracker.answer(seq, body(), false);
            }
        } else {
            tracker.dispatch(2, write());
            tracker.drop_reply(2, "writeMemory");
        }
        assert!(matches!(tracker.read_threads(20000), Evidence::Read(_)));
        tracker.dispatch(20001, scopes(7));
        assert_eq!(tracker.reply(20001, scope(8)), Evidence::Uncertain);
    }
}

#[test]
fn a_confirmed_restart_cannot_discard_competing_claims_from_an_early_stop() {
    for intervening_claim in [false, true] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, stack(1));
        tracker.reply(1, frames([7, 7]));
        tracker.dispatch(2, RequestCommand::Restart(None));
        stop_all(&mut tracker);
        if intervening_claim {
            tracker.dispatch(3, stack(1));
            assert_eq!(tracker.reply(3, frames([7])), Evidence::Uncertain);
        }
        tracker.reply(2, ResponseBody::Restart);
        tracker.dispatch(4, stack(2));
        tracker.reply(4, frames([7]));
        tracker.dispatch(5, scopes(7));
        let result = tracker.reply(5, scope(8));
        if intervening_claim {
            assert_eq!(result, Evidence::Uncertain);
        } else {
            assert_eq!(parent(result), Some(Seq(4)));
        }
    }
}

#[test]
fn missing_issuer_provenance_blocks_only_the_namespaces_it_could_have_touched() {
    for (name, frames_blocked, variables_blocked) in [
        ("stackTrace", true, false),
        ("scopes", false, true),
        ("variables", false, true),
        ("threads", false, false),
        ("vendorReply", true, true),
    ] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.observed.dropped(
            &tracker.state,
            &DroppedKind::Response {
                request_seq: Seq(1),
                command: name.into(),
            },
        );
        tracker.dispatch(2, stack(1));
        assert_eq!(parent(tracker.reply(2, frames([7]))), None);
        tracker.dispatch(3, scopes(7));
        assert_eq!(
            matches!(tracker.reply(3, scope(8)), Evidence::Read(_)),
            !frames_blocked,
            "{name}"
        );
        tracker.dispatch(4, variables(8));
        assert_eq!(
            matches!(tracker.reply(4, child(0)), Evidence::Read(_)),
            !frames_blocked && !variables_blocked,
            "{name}"
        );
    }
}

#[test]
fn ordinary_policy_gates_variable_evidence_regardless_of_the_filter() {
    for allowed in [false, true] {
        let policy = if allowed {
            Policy::UNRESTRICTED
        } else {
            Policy::from_grants([Operation::Inspect.into()])
        };
        let mut tracker = Tracker::stopped(policy);
        tracker.dispatch(1, stack(1));
        tracker.reply(1, frames([7]));
        tracker.dispatch(2, scopes(7));
        assert_eq!(parent(tracker.reply(2, scope(8))), Some(Seq(1)));
        for (seq, request) in (3..).zip(filtered_variables(8)) {
            tracker.dispatch(seq, request);
            let evidence = tracker.reply(seq, child(seq + 100));
            if allowed {
                assert_eq!(parent(evidence), Some(Seq(2)));
            } else {
                assert_eq!(evidence, Evidence::Uncertain);
            }
        }
    }
}

#[test]
fn unscannable_unlinked_page_blocks_future_grants() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.reply(99, frames(0..1000));
    tracker.dispatch(1, stack(1));
    assert_eq!(parent(tracker.reply(1, frames([900]))), None);
    tracker.dispatch(2, scopes(900));
    assert_eq!(tracker.reply(2, scope(1)), Evidence::Uncertain);
}

fn variable_page(ids: impl IntoIterator<Item = i64>) -> ResponseBody {
    ResponseBody::Variables(VariablesResponseBody {
        variables: ids
            .into_iter()
            .map(|id| Variable {
                variables_reference: VariablesReference(id),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    })
}

#[test]
fn large_leaf_pages_do_not_spend_handles_and_late_collisions_still_count() {
    for last in [0, 7] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, stack(1));
        tracker.reply(1, frames([1]));
        tracker.dispatch(2, scopes(1));
        tracker.reply(2, scope(7));
        tracker.dispatch(3, variables(7));
        let ids = std::iter::repeat_n(0, MAX_HANDLES + 1).chain([last]);
        let Evidence::Read(read) = tracker.reply(3, variable_page(ids)) else {
            panic!("the parent was known at dispatch and reply")
        };
        let Inspection::Variables(page) = read.inspection else {
            panic!("expected variables")
        };
        assert!(page.truncated());
        assert_eq!(page.returned(), MAX_HANDLES + 2);
        tracker.dispatch(4, variables(7));
        let evidence = tracker.reply(4, child(0));
        if last == 0 {
            assert_eq!(parent(evidence), Some(Seq(2)));
        } else {
            assert_eq!(evidence, Evidence::Uncertain);
        }
    }
}

#[test]
fn a_full_child_namespace_does_not_hide_the_parent_or_a_later_root() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    tracker.dispatch(1, stack(1));
    tracker.reply(1, frames([1, 2]));
    tracker.dispatch(2, scopes(1));
    tracker.reply(2, scope(7));
    tracker.dispatch(3, variables(7));
    assert_eq!(
        parent(tracker.reply(3, variable_page(100..=100 + MAX_HANDLES as i64))),
        Some(Seq(2))
    );
    tracker.dispatch(4, scopes(2));
    assert_eq!(parent(tracker.reply(4, scope(8))), Some(Seq(1)));
    tracker.dispatch(5, variables(8));
    assert_eq!(tracker.reply(5, child(0)), Evidence::Uncertain);
}

#[test]
fn scan_limits_do_not_change_the_reply_or_let_unseen_handles_through() {
    for n in [MAX_ROWS_SCANNED, MAX_ROWS_SCANNED + 1] {
        let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
        tracker.dispatch(1, stack(1));
        tracker.reply(1, frames([1, 2]));
        tracker.dispatch(2, scopes(1));
        tracker.reply(2, scope(7));
        tracker.dispatch(3, variables(7));
        assert_eq!(
            parent(tracker.reply(3, variable_page(std::iter::repeat_n(0, n)))),
            Some(Seq(2))
        );
        tracker.dispatch(4, scopes(2));
        assert_eq!(parent(tracker.reply(4, scope(8))), Some(Seq(1)));
        tracker.dispatch(5, variables(8));
        assert_eq!(
            matches!(tracker.reply(5, child(0)), Evidence::Read(_)),
            n == MAX_ROWS_SCANNED
        );
        tracker.observed.dropped(
            &tracker.state,
            &DroppedKind::Response {
                request_seq: Seq(6),
                command: "stackTrace".into(),
            },
        );
        tracker.dispatch(7, stack(1));
        assert_eq!(parent(tracker.reply(7, frames([42]))), None);
        tracker.dispatch(8, scopes(42));
        assert_eq!(tracker.reply(8, scope(9)), Evidence::Uncertain);
    }
}

#[test]
fn exceeding_the_handle_budget_never_keeps_a_partial_index() {
    let mut tracker = Tracker::stopped(Policy::UNRESTRICTED);
    for id in 0..MAX_HANDLES as i64 {
        tracker.dispatch(id, stack(1));
        assert_eq!(parent(tracker.reply(id, frames([id]))), None);
    }
    let seq = MAX_HANDLES as i64;
    tracker.dispatch(seq, stack(1));
    assert_eq!(parent(tracker.reply(seq, frames([seq]))), None);
    assert!(tracker.observed.lineage.frames.blocked);
    tracker.dispatch(seq + 1, scopes(0));
    assert_eq!(tracker.reply(seq + 1, scope(1)), Evidence::Uncertain);
    tracker.dispatch(seq + 2, stack(1));
    assert_eq!(parent(tracker.reply(seq + 2, frames([7]))), None);
    tracker.event(EventKind::Invalidated(Default::default()));
    tracker.dispatch(seq + 3, stack(1));
    assert_eq!(parent(tracker.reply(seq + 3, frames([7]))), None);
}
