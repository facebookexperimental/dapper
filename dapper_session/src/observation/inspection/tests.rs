// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use dapper_dap_protocol::data_types as dap;
use dapper_dap_protocol::requests::StackTraceArguments;
use dapper_dap_protocol::responses::StackTraceResponseBody;
use dapper_dap_protocol::responses::ThreadsResponseBody;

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
