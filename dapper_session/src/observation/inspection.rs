// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Owned observations of typed DAP reads, independent of the adapter's response tree.

use dapper_dap_protocol::data_types::FrameId;
use dapper_dap_protocol::data_types::StackFrameFormat;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::requests::RequestCommand;
use dapper_dap_protocol::responses::ResponseBody;

/// Upper bound on an inspection, including inline fields, the item array and text.
pub const MAX_INSPECTION_BYTES: usize = 16 * 1024;
const MAX_ENTRIES: usize = 128;
const MAX_TEXT_BYTES: usize = 1024;

/// The requested slice and formatting, not adapter-specific arguments.
#[derive(Debug, Clone, PartialEq)]
pub enum ReadRequest {
    Threads,
    StackTrace {
        thread_id: ThreadId,
        start_frame: Option<i64>,
        levels: Option<i64>,
        format: Option<StackFrameFormat>,
    },
}

impl ReadRequest {
    /// Unparsed commands are not evidence of a particular read.
    pub fn from_command(command: &RequestCommand) -> Option<Self> {
        match command {
            RequestCommand::Threads => Some(Self::Threads),
            RequestCommand::StackTrace(args) => Some(Self::StackTrace {
                thread_id: args.thread_id,
                start_frame: args.start_frame,
                levels: args.levels,
                format: args.format.clone(),
            }),
            _ => None,
        }
    }
}

/// A prefix is not an identity, even if it matches a complete label elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Text {
    Unknown,
    Withheld,
    Complete(Box<str>),
    Truncated(Box<str>),
}

/// A thread as listed by the adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub id: ThreadId,
    pub name: Text,
}

/// Only the source identity on the frame, never nested sources or adapter data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub source_reference: Option<i64>,
    pub path: Text,
    pub name: Text,
}

/// Coordinates are in the adapter's original units and base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub id: FrameId,
    pub name: Text,
    pub source: Option<Source>,
    pub line: i64,
    pub column: i64,
    pub end_line: Option<i64>,
    pub end_column: Option<i64>,
}

/// The retained prefix of one response, not necessarily the entire stack or collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    items: Box<[T]>,
    returned: usize,
    retained_bytes: usize,
}

impl<T> Page<T> {
    /// Entries in response order. The adapter may have ignored the requested offset.
    pub fn items(&self) -> &[T] {
        &self.items
    }

    /// Number in this response before local limits, not an adapter-reported total.
    pub fn returned(&self) -> usize {
        self.returned
    }

    /// Whether whole entries were omitted. Individual text fields mark their own truncation.
    pub fn truncated(&self) -> bool {
        self.returned > self.items.len()
    }

    fn capture<D>(input: &[D], read_values: bool, project: impl Fn(&D, &mut Budget) -> T) -> Self {
        let mut budget = Budget {
            remaining: MAX_INSPECTION_BYTES - size_of::<Inspection>(),
            read_values,
        };
        let items = input
            .iter()
            .take(MAX_ENTRIES)
            .map_while(|entry| {
                budget.remaining = budget.remaining.checked_sub(size_of::<T>())?;
                Some(project(entry, &mut budget))
            })
            .collect();
        Self {
            items,
            returned: input.len(),
            retained_bytes: MAX_INSPECTION_BYTES - budget.remaining,
        }
    }
}

struct Budget {
    remaining: usize,
    read_values: bool,
}

impl Budget {
    fn text(&mut self, value: Option<&str>) -> Text {
        let Some(value) = value else {
            return Text::Unknown;
        };
        if !self.read_values {
            return Text::Withheld;
        }
        let end = value.floor_char_boundary(self.remaining.min(MAX_TEXT_BYTES));
        self.remaining -= end;
        if end == value.len() {
            Text::Complete(value.into())
        } else {
            Text::Truncated(value[..end].into())
        }
    }
}

/// One bounded response. Its request carries the paging and formatting context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inspection {
    Threads(Page<Thread>),
    StackTrace {
        frames: Page<Frame>,
        total_frames: Option<i64>,
    },
}

impl Inspection {
    /// Capture only the body expected by the read, without following references.
    pub fn capture(request: &ReadRequest, body: &ResponseBody, read_values: bool) -> Option<Self> {
        match (request, body) {
            (ReadRequest::Threads, ResponseBody::Threads(body)) => Some(Self::Threads(
                Page::capture(&body.threads, read_values, |thread, budget| Thread {
                    id: thread.id,
                    name: budget.text(Some(&thread.name)),
                }),
            )),
            (ReadRequest::StackTrace { .. }, ResponseBody::StackTrace(body)) => {
                Some(Self::StackTrace {
                    frames: Page::capture(&body.stack_frames, read_values, |frame, budget| Frame {
                        id: frame.id,
                        name: budget.text(Some(&frame.name)),
                        source: frame.source.as_ref().map(|source| Source {
                            source_reference: source.source_reference,
                            path: budget.text(source.path.as_deref()),
                            name: budget.text(source.name.as_deref()),
                        }),
                        line: frame.line,
                        column: frame.column,
                        end_line: frame.end_line,
                        end_column: frame.end_column,
                    }),
                    total_frames: body.total_frames,
                })
            }
            _ => None,
        }
    }

    /// Bytes for the enum, boxed entries (including padding), and boxed UTF-8 text.
    pub fn retained_bytes(&self) -> usize {
        match self {
            Self::Threads(threads) => threads.retained_bytes,
            Self::StackTrace { frames, .. } => frames.retained_bytes,
        }
    }
}

#[cfg(test)]
mod tests;
