// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use dapper_session::SessionId;

use super::Observation;

/// A position is meaningful only within this incarnation of a debug session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub session: Arc<SessionId>,
    pub run: Arc<SessionId>,
    pub ordinal: u64,
}

#[derive(Debug)]
pub struct Entry {
    pub position: Cursor,
    pub elapsed: Duration,
    pub lost: u64,
    pub observation: Observation,
}

impl Entry {
    // Entry metadata, Arc counters and room for deque slots. The run and
    // session identities are shared across all entries, not copied per page.
    const OVERHEAD: usize = size_of::<Self>() - size_of::<Observation>() + 4 * size_of::<usize>();
    pub(super) const MAX_BYTES: usize = Self::OVERHEAD + Observation::MAX_RETAINED_BYTES;

    pub(super) fn bytes(&self) -> usize {
        Self::OVERHEAD + self.observation.retained_bytes()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ReadError {
    #[error("cursor belongs to a different debug session or run")]
    WrongRun,
    #[error("cursor is ahead of the latest observation")]
    Ahead,
    #[error("history was evicted; resume after {0:?}")]
    Evicted(Cursor),
    #[error("first observation requires {0} bytes")]
    TooSmall(usize),
}

/// Only the consumer updates history. Readers never move a shared cursor.
pub struct History {
    entries: VecDeque<Arc<Entry>>,
    head: Cursor,
    bytes: usize,
    budget: usize,
}

impl History {
    const MAX_PAGE_BYTES: usize = 128 * 1024;

    pub fn new(session: SessionId) -> Self {
        Self::with_budget::<{ 8 * 1024 * 1024 }>(session)
    }

    pub(super) fn with_budget<const BYTES: usize>(session: SessionId) -> Self {
        // Every observation must fit both an empty ring and a single reader page.
        const {
            assert!(Entry::MAX_BYTES <= BYTES);
            assert!(Entry::MAX_BYTES <= History::MAX_PAGE_BYTES);
        }
        Self {
            head: Cursor {
                session: Arc::new(session),
                run: Arc::new(SessionId::generate()),
                ordinal: 0,
            },
            entries: VecDeque::new(),
            bytes: 0,
            budget: BYTES,
        }
    }

    pub fn head(&self) -> &Cursor {
        &self.head
    }

    /// The oldest cursor from which a reader can request a continuous suffix.
    pub fn floor(&self) -> Cursor {
        Cursor {
            ordinal: self.head.ordinal - self.entries.len() as u64,
            ..self.head.clone()
        }
    }

    pub fn push(&mut self, elapsed: Duration, lost: u64, observation: Observation) -> Arc<Entry> {
        let bytes = Entry::OVERHEAD + observation.retained_bytes();
        debug_assert!(bytes <= Entry::MAX_BYTES);
        while self.bytes > self.budget - bytes {
            self.bytes -= self
                .entries
                .pop_front()
                .expect("nonzero bytes imply a retained entry")
                .bytes();
        }
        self.head.ordinal += 1;
        let entry = Arc::new(Entry {
            position: self.head.clone(),
            elapsed,
            lost,
            observation,
        });
        self.bytes += bytes;
        self.entries.push_back(entry.clone());
        entry
    }

    /// Return only the prefix that fits. Never skip a large first item.
    pub fn after(
        &self,
        cursor: &Cursor,
        count: usize,
        bytes: usize,
    ) -> Result<Vec<Arc<Entry>>, ReadError> {
        let mut bytes = bytes.min(Self::MAX_PAGE_BYTES);
        if cursor.session != self.head.session || cursor.run != self.head.run {
            return Err(ReadError::WrongRun);
        }
        let behind = self
            .head
            .ordinal
            .checked_sub(cursor.ordinal)
            .ok_or(ReadError::Ahead)?;
        if behind > self.entries.len() as u64 {
            return Err(ReadError::Evicted(self.floor()));
        }
        let offset = self.entries.len() - behind as usize;
        let mut page = Vec::new();
        for entry in self.entries.range(offset..).take(count) {
            let Some(remaining) = bytes.checked_sub(entry.bytes()) else {
                if page.is_empty() {
                    return Err(ReadError::TooSmall(entry.bytes()));
                }
                break;
            };
            bytes = remaining;
            page.push(entry.clone());
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use dapper_session::observation::CallId;
    use dapper_session::observation::CallOutcome;

    use super::*;

    fn push(history: &mut History, n: u64) -> Arc<Entry> {
        history.push(
            Duration::ZERO,
            0,
            Observation::Finished {
                id: CallId(n),
                outcome: CallOutcome::Returned,
            },
        )
    }

    fn full_page() -> Observation {
        use dapper_dap_protocol::data_types::Seq;
        use dapper_dap_protocol::data_types::Thread;
        use dapper_dap_protocol::data_types::ThreadId;
        use dapper_dap_protocol::responses::ResponseBody;
        use dapper_dap_protocol::responses::ThreadsResponseBody;
        use dapper_session::ExecutionStatus;
        use dapper_session::observation::inspection::Inspection;
        use dapper_session::observation::inspection::ReadRequest;

        use crate::observation::Evidence;
        use crate::observation::Execution;
        use crate::observation::Read;
        let request = ReadRequest::Threads;
        let body = ResponseBody::Threads(ThreadsResponseBody {
            threads: (0..32)
                .map(|id| Thread {
                    id: ThreadId(id),
                    name: "a".repeat(1024),
                })
                .collect(),
            ..Default::default()
        });
        let inspection = Inspection::capture(&request, &body, true).unwrap();
        Observation::Reply {
            seq: Seq(1),
            success: true,
            execution: Execution {
                version: 1,
                generation: 0,
                status: ExecutionStatus::Stopped,
                thread: None,
                reason: None,
                all_stopped: true,
                moving: false,
            },
            evidence: Evidence::Read(Box::new(Read {
                request,
                parent: None,
                inspection,
            })),
        }
    }

    #[test]
    fn the_largest_read_remains_retrievable_from_its_predecessor() {
        let mut h = History::with_budget::<{ Entry::MAX_BYTES }>(SessionId::generate());
        let initial = h.head().clone();
        let before = push(&mut h, 1).position.clone();
        let newest = h.push(Duration::ZERO, 0, full_page());
        assert_eq!(newest.bytes(), Entry::MAX_BYTES);
        assert_eq!(h.bytes, h.budget);
        assert_eq!(h.floor(), before);
        assert_eq!(
            h.after(&initial, 1, usize::MAX).unwrap_err(),
            ReadError::Evicted(before.clone())
        );
        let ReadError::TooSmall(required) = h.after(&before, 1, newest.bytes() - 1).unwrap_err()
        else {
            panic!("expected a retryable page size");
        };
        assert_eq!(required, newest.bytes());
        let page = h.after(&before, 1, required).unwrap();
        assert!(Arc::ptr_eq(&page[0], &newest));
    }

    #[test]
    fn reader_pages_make_progress_across_uneven_evictions() {
        let mut h = History::with_budget::<{ 2 * History::MAX_PAGE_BYTES }>(SessionId::generate());
        for i in 1..=32 {
            let before = h.head().clone();
            let newest = if i % 3 == 0 {
                push(&mut h, i)
            } else {
                h.push(Duration::ZERO, 0, full_page())
            };
            assert!(h.bytes <= h.budget);
            assert_eq!(
                h.after(&before, 1, usize::MAX).unwrap()[0].position,
                newest.position
            );
        }
        let mut cursor = h.floor();
        assert!(cursor.ordinal > 0);
        assert!(h.bytes > History::MAX_PAGE_BYTES);
        while cursor != *h.head() {
            let page = h.after(&cursor, usize::MAX, usize::MAX).unwrap();
            assert!(!page.is_empty());
            assert!(
                page.iter().map(|entry| entry.bytes()).sum::<usize>() <= History::MAX_PAGE_BYTES
            );
            for entry in page {
                cursor.ordinal += 1;
                assert_eq!(entry.position, cursor);
            }
        }
    }

    #[test]
    fn tied_times_and_independent_readers_use_exclusive_ordinals() {
        let mut h = History::new(SessionId::generate());
        let before = h.head().clone();
        let first = push(&mut h, 1);
        assert_eq!(first.bytes(), size_of::<Entry>() + 4 * size_of::<usize>());
        let second = push(&mut h, 2);
        assert_eq!(
            h.after(&before, 1, 4096).unwrap()[0].position,
            first.position
        );
        assert_eq!(h.after(&before, 4, first.bytes()).unwrap().len(), 1);
        assert_eq!(
            h.after(&first.position, 4, 4096).unwrap()[0].position,
            second.position
        );
        assert_eq!(
            h.after(&before, 4, 1).unwrap_err(),
            ReadError::TooSmall(first.bytes())
        );
        assert!(h.after(&second.position, 4, 1).unwrap().is_empty());
    }

    #[test]
    fn a_restarted_session_never_accepts_an_old_cursor() {
        let session = SessionId::generate();
        let mut h = History::new(session.clone());
        let other = History::new(session);
        let before = h.head().clone();
        push(&mut h, 1);
        push(&mut h, 2);
        assert_eq!(
            h.after(other.head(), 1, 4096).unwrap_err(),
            ReadError::WrongRun
        );
        let ahead = Cursor {
            ordinal: 3,
            ..before
        };
        assert_eq!(h.after(&ahead, 1, 4096).unwrap_err(), ReadError::Ahead);
    }
}
