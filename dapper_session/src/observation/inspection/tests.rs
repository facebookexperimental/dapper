// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use dapper_dap_protocol::data_types as dap;
use dapper_dap_protocol::requests::ScopesArguments;
use dapper_dap_protocol::requests::StackTraceArguments;
use dapper_dap_protocol::requests::VariablesArguments;
use dapper_dap_protocol::responses::ScopesResponseBody;
use dapper_dap_protocol::responses::StackTraceResponseBody;
use dapper_dap_protocol::responses::ThreadsResponseBody;
use dapper_dap_protocol::responses::VariablesResponseBody;

use super::*;

#[test]
fn only_typed_reads_and_matching_bodies_are_observed() {
    assert_eq!(
        ReadRequest::from_command(&RequestCommand::Evaluate(Default::default())),
        None
    );
    assert_eq!(
        ReadRequest::from_command(&RequestCommand::from_raw("stackTrace", None)),
        None
    );
    let request = ReadRequest::from_command(&RequestCommand::Threads).unwrap();
    assert_eq!(request, ReadRequest::Threads);
    assert_eq!(
        Inspection::capture(
            &request,
            &ResponseBody::StackTrace(Default::default()),
            true
        ),
        None
    );
    let empty = ResponseBody::Threads(Default::default());
    let Some(Inspection::Threads(page)) = Inspection::capture(&request, &empty, true) else {
        panic!("expected an empty observation");
    };
    assert_eq!(page.returned(), 0);
    assert!(!page.truncated());
}

#[test]
fn thread_count_is_bounded_even_without_text() {
    let body = ResponseBody::Threads(ThreadsResponseBody {
        threads: (0..1000)
            .map(|id| dap::Thread {
                id: ThreadId(i64::MAX - id),
                name: "secret".into(),
            })
            .collect(),
        ..Default::default()
    });
    let inspection = Inspection::capture(&ReadRequest::Threads, &body, false).unwrap();
    let Inspection::Threads(page) = &inspection else {
        panic!("expected threads")
    };
    assert_eq!(page.returned(), 1000);
    assert!(page.truncated());
    assert_eq!(page.items().len(), MAX_ENTRIES);
    assert_eq!(
        page.items()[0],
        Thread {
            id: ThreadId(i64::MAX),
            name: Text::Withheld
        }
    );
    assert_eq!(
        inspection.retained_bytes(),
        size_of::<Inspection>() + size_of_val(page.items())
    );
}

#[test]
fn text_and_page_limits_charge_only_retained_utf8() {
    let body = ResponseBody::Threads(ThreadsResponseBody {
        threads: vec![
            dap::Thread {
                id: ThreadId(1),
                name: "€".repeat(2048)
            };
            100
        ],
        ..Default::default()
    });
    let inspection = Inspection::capture(&ReadRequest::Threads, &body, true).unwrap();
    let Inspection::Threads(page) = &inspection else {
        panic!("expected threads")
    };
    assert!(page.truncated());
    assert_eq!(
        page.items()[0].name,
        Text::Truncated("€".repeat(MAX_TEXT_BYTES / 3).into())
    );
    let bytes: usize = page
        .items()
        .iter()
        .map(|thread| {
            let Text::Truncated(name) = &thread.name else {
                panic!("expected a prefix")
            };
            name.len()
        })
        .sum();
    assert_eq!(
        inspection.retained_bytes(),
        size_of::<Inspection>() + size_of_val(page.items()) + bytes
    );
    assert!(inspection.retained_bytes() <= 16 * 1024);
}

#[test]
fn stack_preserves_page_format_and_only_top_level_source_identity() {
    let format = StackFrameFormat {
        parameter_values: Some(true),
        ..Default::default()
    };
    let command = RequestCommand::StackTrace(StackTraceArguments {
        thread_id: ThreadId(-7),
        start_frame: Some(6),
        levels: Some(0),
        format: Some(format.clone()),
        ..Default::default()
    });
    let request = ReadRequest::from_command(&command).unwrap();
    assert_eq!(
        request,
        ReadRequest::StackTrace {
            thread_id: ThreadId(-7),
            start_frame: Some(6),
            levels: Some(0),
            format: Some(format),
        }
    );
    let body = ResponseBody::StackTrace(StackTraceResponseBody {
        stack_frames: vec![dap::StackFrame {
            id: FrameId(i64::MIN),
            name: "f(secret)".into(),
            source: Some(dap::Source {
                path: Some(String::new()),
                source_reference: Some(i64::MAX),
                adapter_data: Some("vendor".into()),
                sources: Some(vec![dap::Source {
                    path: Some("nested".into()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            line: 9,
            column: 0,
            end_line: Some(11),
            end_column: None,
            ..Default::default()
        }],
        total_frames: Some(7),
        ..Default::default()
    });
    for read_values in [true, false] {
        let Some(Inspection::StackTrace {
            frames,
            total_frames,
        }) = Inspection::capture(&request, &body, read_values)
        else {
            panic!("expected a stack");
        };
        assert_eq!(total_frames, Some(7));
        assert!(!frames.truncated());
        assert_eq!(
            frames.items(),
            &[Frame {
                id: FrameId(i64::MIN),
                name: if read_values {
                    Text::Complete("f(secret)".into())
                } else {
                    Text::Withheld
                },
                source: Some(Source {
                    source_reference: Some(i64::MAX),
                    path: if read_values {
                        Text::Complete("".into())
                    } else {
                        Text::Withheld
                    },
                    name: Text::Unknown,
                }),
                line: 9,
                column: 0,
                end_line: Some(11),
                end_column: None,
            }]
        );
    }
}

#[test]
fn inspect_keeps_scope_structure_but_observed_labels_require_read_values() {
    let command = RequestCommand::Scopes(ScopesArguments {
        frame_id: FrameId(-1),
        extra: [("vendor".into(), "request secret".into())].into(),
    });
    let request = ReadRequest::from_command(&command).unwrap();
    assert_eq!(
        request,
        ReadRequest::Scopes {
            frame_id: FrameId(-1)
        }
    );
    let body = ResponseBody::Scopes(ScopesResponseBody {
        scopes: vec![dap::Scope {
            name: "sensitive".into(),
            variables_reference: VariablesReference(i64::MAX),
            expensive: true,
            named_variables: Some(0),
            extra: [("vendor".into(), "scope secret".into())].into(),
            ..Default::default()
        }],
        extra: [("vendor".into(), "response secret".into())].into(),
    });
    for (read_values, name) in [
        (false, Text::Withheld),
        (true, Text::Complete("sensitive".into())),
    ] {
        let Some(Inspection::Scopes(page)) = Inspection::capture(&request, &body, read_values)
        else {
            panic!("expected scopes");
        };
        assert_eq!(
            page.items(),
            &[Scope {
                name,
                variables_reference: VariablesReference(i64::MAX),
                named_variables: Some(0),
                indexed_variables: None,
                expensive: true,
            }]
        );
    }
}

#[test]
fn every_variable_filter_requires_read_values_and_discards_vendor_strings() {
    let body = variables_response();
    for (filter, expected) in [
        (None, None),
        (Some(VariablesFilter::Named), Some(Filter::Named)),
        (Some(VariablesFilter::Indexed), Some(Filter::Indexed)),
        (
            Some(VariablesFilter::Other("vendor".repeat(10000))),
            Some(Filter::Unsupported),
        ),
    ] {
        let command = RequestCommand::Variables(VariablesArguments {
            variables_reference: VariablesReference(i64::MAX),
            filter,
            start: Some(12),
            count: Some(0),
            format: Some(ValueFormat { hex: Some(false) }),
            extra: [("vendor".into(), "request secret".into())].into(),
        });
        let request = ReadRequest::from_command(&command).unwrap();
        assert_eq!(
            request,
            ReadRequest::Variables {
                variables_reference: VariablesReference(i64::MAX),
                filter: expected,
                start: Some(12),
                count: Some(0),
                format: Some(ValueFormat { hex: Some(false) }),
            }
        );
        assert_eq!(Inspection::capture(&request, &body, false), None);
        let empty = ResponseBody::Variables(VariablesResponseBody::default());
        assert_eq!(Inspection::capture(&request, &empty, false), None);
        assert!(matches!(
            Inspection::capture(&request, &body, true),
            Some(Inspection::Variables(_))
        ));
    }
}

fn variables_response() -> ResponseBody {
    ResponseBody::Variables(VariablesResponseBody {
        variables: vec![
            dap::Variable {
                name: "key".into(),
                value: "sensitive".into(),
                var_type: Some("string".into()),
                evaluate_name: Some("do_not_evaluate()".into()),
                memory_reference: Some("private".into()),
                variables_reference: VariablesReference(i64::MAX - 1),
                named_variables: Some(3),
                indexed_variables: Some(5),
                extra: [("vendor".into(), "variable secret".into())].into(),
                ..Default::default()
            },
            dap::Variable::default(),
        ],
        extra: [("vendor".into(), "response secret".into())].into(),
    })
}

#[test]
fn read_values_keeps_displayed_fields_and_child_handles_only() {
    let request =
        ReadRequest::from_command(&RequestCommand::Variables(Default::default())).unwrap();
    let inspection = Inspection::capture(&request, &variables_response(), true).unwrap();
    let Inspection::Variables(visible) = &inspection else {
        panic!("expected variables")
    };
    assert_eq!(
        visible.items()[0],
        Variable {
            name: Text::Complete("key".into()),
            value: Text::Complete("sensitive".into()),
            var_type: Text::Complete("string".into()),
            variables_reference: VariablesReference(i64::MAX - 1),
            named_variables: Some(3),
            indexed_variables: Some(5),
        }
    );
    assert_eq!(visible.items()[1].value, Text::Complete("".into()));
    assert_eq!(visible.items()[1].var_type, Text::Unknown);
    assert_eq!(
        visible.items()[1].variables_reference,
        VariablesReference(0)
    );
    assert_eq!(
        inspection.retained_bytes(),
        size_of::<Inspection>()
            + size_of_val(visible.items())
            + "key".len()
            + "sensitive".len()
            + "string".len()
    );
}
