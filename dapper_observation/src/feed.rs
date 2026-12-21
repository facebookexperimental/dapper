// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use dapper_session::SessionId;
use tokio::sync::Notify;
use tokio::sync::RwLock;
use tokio::sync::mpsc;

use super::Observation;
use super::current::Current;
use super::history::Cursor;
use super::history::Entry;
use super::history::History;
use super::history::ReadError;

/// No writer, control client, file, or debug-session lifetime token.
#[derive(Clone)]
pub struct Reader(Arc<Shared>);

/// The only write end of a new feed. Publish only policy-filtered observations.
pub struct Publisher {
    sender: mpsc::Sender<Input>,
    shared: Arc<Shared>,
    started: Instant,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub position: Cursor,
    pub floor: Cursor,
    pub current: Current,
    /// Cumulative queue drops and stale inputs, independent of reader eviction.
    pub lost: u64,
    pub closed: bool,
}

struct Shared {
    view: RwLock<View>,
    lost: AtomicU64,
    lost_starts: AtomicU64,
    lost_finishes: AtomicU64,
    overflow: Notify,
    changed: Notify,
}

struct View {
    history: History,
    current: Current,
    lost: Loss,
    rejected: u64,
    closed: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Loss {
    starts: u64,
    finishes: u64,
    other: u64,
}

impl Loss {
    fn total(self) -> u64 {
        self.starts + self.finishes + self.other
    }

    // Producers can pause between sampling the counters and enqueueing.
    // Never charge a drop twice or roll back a newer producer's counters.
    fn advance(self, sample: Self, current: &mut Current) -> Self {
        let next = Self {
            starts: self.starts.max(sample.starts),
            finishes: self.finishes.max(sample.finishes),
            other: self.other.max(sample.other),
        };
        current.lose_calls(next.starts - self.starts, next.finishes - self.finishes);
        if next.other != self.other {
            current.lose_reads();
        }
        next
    }
}

impl Shared {
    fn loss(&self) -> Loss {
        // A dropped finish must not be counted before its dropped start.
        Loss {
            finishes: self.lost_finishes.load(Ordering::Acquire),
            starts: self.lost_starts.load(Ordering::Acquire),
            other: self.lost.load(Ordering::Acquire),
        }
    }
}

struct Input {
    elapsed: Duration,
    lost: Loss,
    observation: Observation,
}

impl Publisher {
    /// Start a fresh run. The last producer closing drains at most one bounded
    /// queue; readers cannot keep the worker alive.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime because the feed spawns a worker.
    pub fn start(session: SessionId) -> Self {
        Self::with_capacity(session, 128)
    }

    fn with_capacity(session: SessionId, capacity: usize) -> Self {
        let (sender, receiver) = mpsc::channel(capacity);
        let shared = Arc::new(Shared {
            view: RwLock::new(View {
                history: History::new(session),
                current: Current::default(),
                lost: Loss::default(),
                rejected: 0,
                closed: false,
            }),
            lost: AtomicU64::new(0),
            lost_starts: AtomicU64::new(0),
            lost_finishes: AtomicU64::new(0),
            overflow: Notify::new(),
            changed: Notify::new(),
        });
        tokio::spawn(shared.clone().consume(receiver));
        Self {
            sender,
            shared,
            started: Instant::now(),
        }
    }

    /// Subscribe without sharing the right to publish or close the feed.
    pub fn reader(&self) -> Reader {
        Reader(self.shared.clone())
    }

    /// No reader or history lock on a proxy forwarding path.
    pub fn publish(&self, observation: Observation) {
        let input = Input {
            elapsed: self.started.elapsed(),
            lost: self.shared.loss(),
            observation,
        };
        if let Err(error) = self.sender.try_send(input) {
            let counter = match error.into_inner().observation {
                Observation::Started { .. } => &self.shared.lost_starts,
                Observation::Finished { .. } => &self.shared.lost_finishes,
                _ => &self.shared.lost,
            };
            counter.fetch_add(1, Ordering::AcqRel);
            // The producer can hold the execution lock. Only wake the worker.
            self.shared.overflow.notify_one();
        }
    }
}

impl Shared {
    async fn consume(self: Arc<Self>, mut receiver: mpsc::Receiver<Input>) {
        let mut elapsed = Duration::ZERO;
        loop {
            let input = tokio::select! {
                biased;
                input = receiver.recv() => match input { Some(input) => input, None => break },
                _ = self.overflow.notified() => {
                    self.changed.notify_waiters();
                    continue;
                }
            };
            let mut view = self.view.write().await;
            elapsed = elapsed.max(input.elapsed);
            if input.lost != view.lost {
                view.lost = view.lost.advance(input.lost, &mut view.current);
                // A delayed debugger event cannot restore pre-gap handles. Call
                // events are ordered by their own guard, not by debugger epochs.
                if input.lost.other < view.lost.other
                    && !matches!(
                        input.observation,
                        Observation::Started { .. } | Observation::Finished { .. }
                    )
                {
                    view.rejected += 1;
                    drop(view);
                    self.changed.notify_waiters();
                    continue;
                }
            }
            let lost = view.lost.total() + view.rejected;
            let entry = view.history.push(elapsed, lost, input.observation);
            view.current.apply(&entry);
            drop(view);
            self.changed.notify_waiters();
        }
        let mut view = self.view.write().await;
        view.closed = true;
        view.current.forget_active();
        drop(view);
        self.changed.notify_waiters();
    }
}

impl Reader {
    /// The current summary has its own active-call and read limits, independent of pagination.
    pub async fn latest(&self) -> Snapshot {
        let view = self.0.view.read().await;
        let mut current = view.current.clone();
        let lost = view.lost.advance(self.0.loss(), &mut current);
        Snapshot {
            position: view.history.head().clone(),
            floor: view.history.floor(),
            current,
            lost: lost.total() + view.rejected,
            closed: view.closed,
        }
    }

    /// A nonempty page is capped at 256 entries and 128 KiB of retained charges.
    /// Retrying `TooSmall` with the requested size permits at least one entry.
    pub async fn after(
        &self,
        cursor: &Cursor,
        count: usize,
        bytes: usize,
    ) -> Result<Vec<Arc<Entry>>, ReadError> {
        self.0
            .view
            .read()
            .await
            .history
            .after(cursor, count.min(256), bytes)
    }

    /// A caller can wrap the wait in its own timeout without losing its position.
    pub async fn changed(&self, previous: &Snapshot) -> Snapshot {
        loop {
            let wake = self.0.changed.notified();
            let now = self.latest().await;
            if now.closed || now.position != previous.position || now.lost != previous.lost {
                return now;
            }
            wake.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use dapper_session::ExecutionStatus;
    use dapper_session::observation::CallId;
    use dapper_session::observation::CallKind;
    use dapper_session::observation::CallOutcome;
    use dapper_session::observation::Labels;

    use super::*;
    use crate::Execution;

    fn stopped(version: u64) -> Execution {
        Execution {
            version,
            generation: 0,
            status: ExecutionStatus::Stopped,
            thread: None,
            reason: None,
            all_stopped: true,
            moving: false,
        }
    }

    fn start(id: u64) -> Observation {
        Observation::Started {
            id: CallId(id),
            kind: CallKind::Threads,
            labels: Labels::Withheld,
        }
    }

    fn finish(id: u64) -> Observation {
        Observation::Finished {
            id: CallId(id),
            outcome: CallOutcome::Returned,
        }
    }

    #[tokio::test]
    async fn a_stale_debugger_input_cannot_restore_an_earlier_stop() {
        let (producer, reader) = single_slot();
        producer.shared.lost.store(1, Ordering::Release);
        let initial = reader.latest().await;
        producer.publish(Observation::Execution(stopped(2)));
        let first = reader.changed(&initial).await;
        producer
            .sender
            .try_send(Input {
                elapsed: Duration::ZERO,
                lost: Loss::default(),
                observation: Observation::Execution(stopped(1)),
            })
            .unwrap();
        let gap = reader.changed(&first).await;
        assert_eq!(gap.position, first.position);
        assert_eq!(gap.lost, 2);
        assert_eq!(gap.current.execution, Some(stopped(2)));
        producer.publish(start(1));
        let next = reader.changed(&gap).await;
        assert_eq!(next.current.active.len(), 1);
        let page = reader.after(&initial.position, 10, 4096).await.unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!((page[0].lost, page[1].lost), (1, 2));
        drop(producer);
        let end = reader.changed(&next).await;
        assert!(end.closed && end.current.incomplete() && end.current.active.is_empty());
        assert_eq!(end.lost, 2);
    }

    fn single_slot() -> (Publisher, Reader) {
        let producer = Publisher::with_capacity(SessionId::generate(), 1);
        let reader = producer.reader();
        (producer, reader)
    }

    #[tokio::test]
    async fn silent_loss_cannot_leave_a_call_active() {
        let (producer, reader) = single_slot();
        let initial = reader.latest().await;
        producer.publish(start(1));
        let active = reader.changed(&initial).await;
        assert_eq!(active.current.active.len(), 1);
        // The current-thread runtime cannot drain the queue between these sends.
        let wake = reader.0.changed.notified();
        tokio::pin!(wake);
        producer.publish(Observation::Execution(stopped(1)));
        producer.publish(finish(1));
        tokio::select! {
            biased;
            _ = &mut wake => panic!("the producer notified readers directly"),
            _ = std::future::ready(()) => {}
        }
        let gap = reader.changed(&active).await;
        assert_eq!(gap.lost, 1);
        assert!(gap.current.active.is_empty());
        drop(producer);
        let mut end = gap;
        while !end.closed {
            end = reader.changed(&end).await;
        }
        assert!(end.current.active.is_empty());
        assert_eq!(end.current.execution, Some(stopped(1)));
        assert!(!end.current.incomplete());
        assert_eq!(
            reader
                .after(&initial.position, 10, 4096)
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn a_delayed_finish_cannot_erase_a_recovered_stop() {
        let (producer, reader) = single_slot();
        let initial = reader.latest().await;
        producer.publish(start(1));
        let active = reader.changed(&initial).await;
        let delayed = Input {
            elapsed: Duration::ZERO,
            lost: producer.shared.loss(),
            observation: finish(1),
        };
        producer.publish(Observation::Execution(stopped(1)));
        producer.publish(start(2));
        producer.publish(finish(2));
        producer.publish(Observation::Execution(stopped(2)));
        let mut gap = reader.changed(&active).await;
        while gap.position == active.position {
            gap = reader.changed(&gap).await;
        }
        assert!(gap.current.execution.is_none());
        assert!(gap.current.incomplete());
        producer.publish(Observation::Execution(stopped(3)));
        let recovered = reader.changed(&gap).await;
        assert!(recovered.current.incomplete());
        producer.sender.try_send(delayed).unwrap();
        let done = reader.changed(&recovered).await;
        assert_eq!(done.current.execution, Some(stopped(3)));
        assert!(done.current.active.is_empty());
        assert!(!done.current.incomplete());
        assert_eq!(done.lost, 3);
        let entries = reader.after(&recovered.position, 1, 4096).await.unwrap();
        assert_eq!(entries[0].lost, 3);
    }

    #[tokio::test]
    async fn a_closed_feed_can_replay_a_call_with_oversized_input_labels() {
        let (producer, reader) = single_slot();
        let initial = reader.latest().await;
        let text = "x".repeat(129 * 1024);
        producer.publish(Observation::Started {
            id: CallId(1),
            kind: CallKind::Threads,
            labels: Labels::Visible {
                caller: Some(text.as_str().into()),
                reason: Some(text.as_str().into()),
            },
        });
        let active = reader.changed(&initial).await;
        producer.publish(finish(1));
        drop(producer);
        let mut end = reader.changed(&active).await;
        while !end.closed {
            end = reader.changed(&end).await;
        }
        assert_eq!(end.lost, 0);
        assert!(end.current.active.is_empty());
        let ReadError::TooSmall(required) =
            reader.after(&initial.position, 1, 0).await.unwrap_err()
        else {
            panic!("expected a retryable page size");
        };
        let page = reader.after(&initial.position, 1, required).await.unwrap();
        assert!(Arc::ptr_eq(&page[0], &active.current.active[0]));
        let last = reader
            .after(&page[0].position, 1, usize::MAX)
            .await
            .unwrap();
        assert_eq!(last[0].position, end.position);
        assert_eq!(last[0].observation, finish(1));
    }

    #[tokio::test]
    async fn dropped_calls_and_late_finishes_balance_across_a_gap() {
        let (producer, reader) = single_slot();
        let mut snapshot = reader.latest().await;
        producer.publish(start(1));
        producer.publish(start(2));
        producer.publish(finish(1));
        while snapshot.position.ordinal == 0 {
            snapshot = reader.changed(&snapshot).await;
        }
        assert_eq!(snapshot.lost, 2);
        assert!(snapshot.current.incomplete());
        producer.publish(Observation::Execution(stopped(1)));
        snapshot = reader.changed(&snapshot).await;
        assert!(snapshot.current.incomplete());
        for id in 3..=35 {
            producer.publish(start(id));
            snapshot = reader.changed(&snapshot).await;
        }
        producer.publish(finish(2));
        snapshot = reader.changed(&snapshot).await;
        assert_eq!(snapshot.current.active.len(), 32);
        assert!(snapshot.current.incomplete());
        producer.publish(finish(35));
        snapshot = reader.changed(&snapshot).await;
        assert_eq!(snapshot.current.active.len(), 32);
        assert!(!snapshot.current.incomplete());
        assert_eq!(snapshot.lost, 2);
    }

    #[tokio::test]
    async fn publishers_for_the_same_debug_session_have_independent_runs() {
        let session = SessionId::generate();
        let first = Publisher::start(session.clone());
        let second = Publisher::start(session);
        let reader = first.reader();
        let before = reader.latest().await;
        let other = second.reader();
        let initial = other.latest().await;
        second.publish(start(1));
        let active = other.changed(&initial).await;
        assert_eq!(active.current.active.len(), 1);
        assert!(matches!(
            reader.after(&active.position, 1, 4096).await,
            Err(ReadError::WrongRun)
        ));
        drop(second);
        assert!(other.changed(&active).await.closed);
        let unchanged = reader.latest().await;
        assert_eq!(unchanged.position, before.position);
        assert!(!unchanged.closed);
    }

    #[tokio::test]
    async fn readers_do_not_own_producers_or_advance_one_another() {
        let producer = Publisher::start(SessionId::generate());
        let reader = producer.reader();
        let initial = reader.latest().await;
        producer.publish(start(1));
        let page = reader.changed(&initial).await;
        assert_eq!(page.position.ordinal, 1);
        drop(producer);
        assert!(reader.changed(&page).await.closed);
        for view in [reader.clone(), reader] {
            assert_eq!(
                view.after(&initial.position, 1, 4096).await.unwrap()[0].position,
                page.position
            );
        }
    }
}
