// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::VecDeque;
use std::fmt;
use std::fs::OpenOptions;
use std::io::BufWriter;
use std::io::ErrorKind;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use dapper_session::SessionId;

pub(super) const MAX_PENDING_HISTORY_BYTES: usize = 4 * 1024 * 1024;
const HISTORY_FILE_ATTEMPTS: usize = 8;
const HISTORY_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) type HistoryOpener = Box<
    dyn Fn(&Path, &SessionId) -> std::io::Result<(PathBuf, Box<dyn Write + Send>)> + Send + 'static,
>;

pub(super) fn open_history_file(
    dir: &Path,
    session_id: &SessionId,
) -> std::io::Result<(PathBuf, Box<dyn Write + Send>)> {
    dapper_session::validate_session_id_for_filename(session_id)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidInput, e))?;
    dapper_session::ensure_private_dir(dir).map_err(std::io::Error::other)?;
    static NEXT: AtomicU64 = AtomicU64::new(0);

    for attempt in 0..HISTORY_FILE_ATTEMPTS {
        let filename = if attempt == 0 {
            format!("{session_id}.log")
        } else {
            format!(
                "{session_id}-{}-{}.log",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )
        };
        let path = dir.join(filename);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(file) => return Ok((path, Box::new(file))),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }

    Err(std::io::Error::new(
        ErrorKind::AlreadyExists,
        format!(
            "Could not create a unique output history file in {}",
            dir.display()
        ),
    ))
}

enum HistoryFile {
    Unopened,
    Open(BufWriter<Box<dyn Write + Send>>),
    Failed,
}

struct QueueState {
    lines: VecDeque<(u64, String)>,
    queued_bytes: usize,
    dropped_lines: usize,
    written_seq: u64,
    flushed_seq: u64,
    flush_target: u64,
    thread_spawned: bool,
    active_path: Option<PathBuf>,
    failed: bool,
    close_requested: bool,
    closed: bool,
    shutdown: bool,
}

impl QueueState {
    fn new(failed: bool) -> Self {
        Self {
            lines: VecDeque::new(),
            queued_bytes: 0,
            dropped_lines: 0,
            written_seq: 0,
            flushed_seq: 0,
            flush_target: 0,
            thread_spawned: false,
            active_path: None,
            failed,
            close_requested: false,
            closed: false,
            shutdown: false,
        }
    }

    fn mark_failed(&mut self) {
        self.failed = true;
        self.active_path = None;
        self.lines.clear();
        self.queued_bytes = 0;
        self.dropped_lines = 0;
        self.flushed_seq = self.written_seq;
    }
}

/// Shared state with dedicated condvars so producer wakeups (`work_cv`) can
/// never be consumed by concurrent flush waiters (`done_cv`).
struct SharedState {
    queue: Mutex<QueueState>,
    work_cv: Condvar,
    done_cv: Condvar,
}

impl SharedState {
    fn new(failed: bool) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(QueueState::new(failed)),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        })
    }
}

/// Dedicated background writer for output history files.
///
/// Enqueuing a line never touches the filesystem, so callers can record output
/// while holding the tracker mutex and trigger thread startup or flushes after
/// releasing it.
pub(super) struct HistoryWriter {
    dir: PathBuf,
    session_id: SessionId,
    max_pending_bytes: usize,
    shared: Arc<SharedState>,
    opener: Mutex<Option<HistoryOpener>>,
}

impl fmt::Debug for HistoryWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("HistoryWriter")
            .field("dir", &self.dir)
            .field("session_id", &self.session_id)
            .field("active_path", &state.active_path)
            .field("failed", &state.failed)
            .finish()
    }
}

impl Drop for HistoryWriter {
    fn drop(&mut self) {
        let mut state = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.shutdown = true;
        self.shared.work_cv.notify_one();
        self.shared.done_cv.notify_all();
    }
}

impl HistoryWriter {
    pub(super) fn new(
        dir: PathBuf,
        session_id: SessionId,
        max_pending_bytes: usize,
        opener: HistoryOpener,
    ) -> Arc<Self> {
        let failed = match dapper_session::validate_session_id_for_filename(&session_id) {
            Ok(()) => false,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Disabling output history file for unsafe session id"
                );
                true
            }
        };
        Arc::new(Self {
            dir,
            session_id,
            max_pending_bytes,
            shared: SharedState::new(failed),
            opener: Mutex::new(Some(opener)),
        })
    }

    pub(super) fn disabled(dir: PathBuf, session_id: SessionId) -> Arc<Self> {
        Arc::new(Self {
            dir,
            session_id,
            max_pending_bytes: MAX_PENDING_HISTORY_BYTES,
            shared: SharedState::new(true),
            opener: Mutex::new(None),
        })
    }

    /// Queue a formatted history line in memory without performing I/O.
    /// Returns `true` if the background thread may need to be started.
    pub(super) fn enqueue_line(&self, line: String) -> bool {
        let mut state = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.failed {
            return false;
        }
        let needs_start = !state.thread_spawned;
        if !state.lines.is_empty()
            && (state.dropped_lines > 0 || state.queued_bytes + line.len() > self.max_pending_bytes)
        {
            if state.dropped_lines == 0 {
                tracing::warn!(
                    queued_bytes = state.queued_bytes,
                    max_pending_bytes = self.max_pending_bytes,
                    "Output history queue reached backpressure cap; dropping lines until writer drains"
                );
            }
            state.dropped_lines += 1;
            self.shared.work_cv.notify_one();
            return needs_start;
        }
        state.written_seq += 1;
        let seq = state.written_seq;
        state.queued_bytes += line.len();
        state.lines.push_back((seq, line));
        self.shared.work_cv.notify_one();
        needs_start
    }

    pub(super) fn current_seq(&self) -> u64 {
        self.shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .written_seq
    }

    /// Spawn the background writer thread lazily on first use, outside the
    /// tracker mutex.
    pub(super) fn ensure_thread_started(&self) {
        {
            let mut state = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.failed || state.thread_spawned || state.shutdown {
                return;
            }
            state.thread_spawned = true;
        }

        let opener = self
            .opener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(opener) = opener else {
            return;
        };

        let shared = Arc::clone(&self.shared);
        let dir = self.dir.clone();
        let session_id = self.session_id.clone();

        if let Err(e) = std::thread::Builder::new()
            .name("dapper-output-history".to_string())
            .spawn(move || background_writer_loop(shared, dir, session_id, opener))
        {
            tracing::warn!(error = %e, "Failed to spawn output history writer thread");
            let mut state = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.mark_failed();
            self.shared.done_cv.notify_all();
        }
    }

    /// Flush all lines queued up through `target_seq` within `HISTORY_FLUSH_TIMEOUT`
    /// and return the history file path only if the file is open and flushed without error.
    pub(super) fn flush_through(&self, target_seq: u64) -> Option<PathBuf> {
        self.flush_through_with_timeout(target_seq, HISTORY_FLUSH_TIMEOUT)
    }

    pub(super) fn flush_through_with_timeout(
        &self,
        target_seq: u64,
        timeout: Duration,
    ) -> Option<PathBuf> {
        if target_seq == 0 {
            return None;
        }
        self.ensure_thread_started();
        let mut state = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.failed {
            return None;
        }
        if target_seq > state.flush_target {
            state.flush_target = target_seq;
            self.shared.work_cv.notify_one();
        }
        let deadline = Instant::now() + timeout;
        while !state.failed && state.flushed_seq < target_seq && !state.shutdown {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                tracing::warn!(
                    target_seq,
                    flushed_seq = state.flushed_seq,
                    "Timed out waiting to flush output history file; disabling history file"
                );
                state.mark_failed();
                self.shared.done_cv.notify_all();
                return None;
            };
            let (guard, wait_result) = self
                .shared
                .done_cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if wait_result.timed_out() && state.flushed_seq < target_seq && !state.failed {
                tracing::warn!(
                    target_seq,
                    flushed_seq = state.flushed_seq,
                    "Timed out waiting to flush output history file; disabling history file"
                );
                state.mark_failed();
                self.shared.done_cv.notify_all();
                return None;
            }
        }
        if state.failed {
            None
        } else {
            state.active_path.clone()
        }
    }

    pub(super) fn pending_flush(self: &Arc<Self>) -> PendingHistoryFlush {
        PendingHistoryFlush {
            writer: Arc::clone(self),
            target_seq: self.current_seq(),
        }
    }

    #[cfg(test)]
    pub(super) fn active_path(&self) -> Option<PathBuf> {
        let state = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.failed {
            None
        } else {
            state.active_path.clone()
        }
    }

    #[cfg(test)]
    pub(super) fn default_path(&self) -> PathBuf {
        self.dir.join(format!("{}.log", self.session_id))
    }

    #[cfg(test)]
    pub(super) fn close_and_path(&self) -> Option<PathBuf> {
        let mut state = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let path = state.active_path.clone();
        if !state.thread_spawned {
            state.active_path = None;
            return path;
        }
        state.close_requested = true;
        state.closed = false;
        self.shared.work_cv.notify_one();
        while !state.closed && !state.shutdown {
            state = self
                .shared
                .done_cv
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        path
    }
}

struct WriterExitGuard(Arc<SharedState>);

impl Drop for WriterExitGuard {
    fn drop(&mut self) {
        let mut state = self.0.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.shutdown {
            state.mark_failed();
            state.closed = true;
            self.0.done_cv.notify_all();
        }
    }
}

fn background_writer_loop(
    shared: Arc<SharedState>,
    dir: PathBuf,
    session_id: SessionId,
    opener: HistoryOpener,
) {
    let _exit_guard = WriterExitGuard(Arc::clone(&shared));
    let mut history_file = HistoryFile::Unopened;
    let mut last_written_seq: u64 = 0;

    loop {
        let (batch, should_flush, shutting_down) = {
            let mut state = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);

            loop {
                if state.close_requested {
                    history_file = if matches!(history_file, HistoryFile::Failed) {
                        HistoryFile::Failed
                    } else {
                        HistoryFile::Unopened
                    };
                    state.lines.clear();
                    state.queued_bytes = 0;
                    state.dropped_lines = 0;
                    state.active_path = None;
                    state.close_requested = false;
                    state.closed = true;
                    shared.done_cv.notify_all();
                    if state.shutdown {
                        return;
                    }
                    continue;
                }

                if state.failed {
                    history_file = HistoryFile::Failed;
                    state.mark_failed();
                    shared.done_cv.notify_all();
                    if state.shutdown {
                        return;
                    }
                    state = shared
                        .work_cv
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                }

                let has_lines = !state.lines.is_empty() || state.dropped_lines > 0;
                let wants_flush = state.flush_target > state.flushed_seq || state.shutdown;
                if has_lines || wants_flush {
                    let mut batch: Vec<(u64, String)> = state.lines.drain(..).collect();
                    state.queued_bytes = 0;
                    if state.dropped_lines > 0 {
                        let dropped = std::mem::take(&mut state.dropped_lines);
                        let notice = format!(
                            "[dapper: dropped {dropped} output history lines due to backpressure]\n"
                        );
                        state.written_seq += 1;
                        batch.push((state.written_seq, notice));
                    }
                    break (batch, wants_flush, state.shutdown);
                }

                state = shared
                    .work_cv
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };

        let mut opened_path: Option<PathBuf> = None;
        let mut io_error: Option<std::io::Error> = None;
        let batch_last_seq = batch.last().map(|(seq, _)| *seq);

        if !batch.is_empty() {
            if matches!(history_file, HistoryFile::Unopened) {
                match opener(&dir, &session_id) {
                    Ok((path, writer)) => {
                        opened_path = Some(path);
                        history_file = HistoryFile::Open(BufWriter::new(writer));
                    }
                    Err(e) => {
                        io_error = Some(e);
                        history_file = HistoryFile::Failed;
                    }
                }
            }

            if io_error.is_none()
                && let HistoryFile::Open(writer) = &mut history_file
            {
                for (_, line) in &batch {
                    if let Err(e) = writer.write_all(line.as_bytes()) {
                        io_error = Some(e);
                        history_file = HistoryFile::Failed;
                        break;
                    }
                }
            }
        }

        if io_error.is_none()
            && should_flush
            && let HistoryFile::Open(writer) = &mut history_file
            && let Err(e) = writer.flush()
        {
            io_error = Some(e);
            history_file = HistoryFile::Failed;
        }

        if let Some(e) = &io_error {
            tracing::warn!(
                error = %e,
                dir = %dir.display(),
                "Failed to write or flush output history file"
            );
        }

        let mut state = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(seq) = batch_last_seq {
            last_written_seq = last_written_seq.max(seq);
        }
        if io_error.is_some() {
            state.mark_failed();
        } else if !state.failed {
            if let Some(path) = opened_path {
                state.active_path = Some(path);
            }
            if should_flush {
                state.flushed_seq = last_written_seq;
            }
        }
        shared.done_cv.notify_all();

        if shutting_down && state.lines.is_empty() && state.dropped_lines == 0 {
            return;
        }
    }
}

/// Handle returned by [`super::output_state::OutputState::take_buffered_output`]
/// so callers can flush the history file outside the tracker mutex before
/// advertising its path.
pub(super) struct PendingHistoryFlush {
    writer: Arc<HistoryWriter>,
    target_seq: u64,
}

impl PendingHistoryFlush {
    pub(super) fn flush(self) -> Option<PathBuf> {
        self.writer.flush_through(self.target_seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flush_error_transitions_history_writer_to_failed() {
        struct FailFlushWriter;
        impl Write for FailFlushWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("simulated disk full on flush"))
            }
        }

        let fake_path = PathBuf::from("/tmp/simulated-fail-flush.log");
        let opener_path = fake_path.clone();
        let writer = HistoryWriter::new(
            PathBuf::from("/tmp"),
            "fail-flush".into(),
            MAX_PENDING_HISTORY_BYTES,
            Box::new(move |_dir, _id| Ok((opener_path.clone(), Box::new(FailFlushWriter)))),
        );

        assert!(writer.enqueue_line("hello\n".to_string()));
        assert_eq!(
            writer.flush_through(writer.current_seq()),
            None,
            "failed flush must not advertise a broken file path"
        );
        assert_eq!(writer.active_path(), None);

        // Subsequent writes remain failed and do not resurrect the path.
        assert!(!writer.enqueue_line("after fail\n".to_string()));
        assert_eq!(writer.flush_through(writer.current_seq()), None);
    }

    #[test]
    fn test_backpressure_drops_burst_and_recovers_after_drain() {
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let written = Arc::new(Mutex::new(Vec::new()));
        let written_writer = Arc::clone(&written);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let fake_path = PathBuf::from("/tmp/simulated-backpressure.log");
        let opener_path = fake_path.clone();

        // One line (`queued-a\n` = 9 bytes) fits inside the 12-byte cap so
        // subsequent lines trigger backpressure until the writer drains.
        let writer = HistoryWriter::new(
            PathBuf::from("/tmp"),
            "backpressure".into(),
            12,
            Box::new(move |_dir, _id| {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
                Ok((
                    opener_path.clone(),
                    Box::new(SharedBuf(Arc::clone(&written_writer))),
                ))
            }),
        );

        assert!(writer.enqueue_line("first\n".to_string()));
        writer.ensure_thread_started();
        entered_rx
            .recv()
            .expect("background writer should enter opener");

        writer.enqueue_line("queued-a\n".to_string());
        writer.enqueue_line("dropped-1\n".to_string());
        writer.enqueue_line("dropped-2\n".to_string());
        writer.enqueue_line("dropped-3\n".to_string());

        release_tx.send(()).unwrap();
        assert_eq!(
            writer.flush_through(writer.current_seq()),
            Some(fake_path.clone()),
            "transient backpressure must not disable the history file"
        );

        writer.enqueue_line("after-recovery\n".to_string());
        assert_eq!(writer.flush_through(writer.current_seq()), Some(fake_path));

        let contents = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(contents.contains("first\n"), "contents: {contents}");
        assert!(contents.contains("queued-a\n"), "contents: {contents}");
        assert!(
            contents.contains("[dapper: dropped 3 output history lines due to backpressure]\n"),
            "contents: {contents}"
        );
        assert!(
            contents.contains("after-recovery\n"),
            "contents: {contents}"
        );
        assert!(!contents.contains("dropped-1"), "contents: {contents}");
        assert!(!contents.contains("dropped-2"), "contents: {contents}");
        assert!(!contents.contains("dropped-3"), "contents: {contents}");
    }

    #[test]
    fn test_writer_thread_panic_marks_failed_and_wakes_flush() {
        let session_id: SessionId = "panic-wakes-flush".into();
        let writer = HistoryWriter::new(
            PathBuf::from("/unused"),
            session_id,
            MAX_PENDING_HISTORY_BYTES,
            Box::new(|_, _| panic!("simulated opener panic")),
        );

        writer.enqueue_line("hello\n".to_string());
        writer.ensure_thread_started();
        assert_eq!(
            writer.flush_through(writer.current_seq()),
            None,
            "a writer thread panic must mark the writer failed and wake flush_through"
        );
        assert_eq!(writer.active_path(), None);
    }

    #[test]
    fn test_flush_through_times_out_and_marks_failed_on_stalled_writer() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let fake_path = PathBuf::from("/tmp/simulated-stalled-flush.log");
        let opener_path = fake_path.clone();

        let writer = HistoryWriter::new(
            PathBuf::from("/tmp"),
            "stalled-flush".into(),
            MAX_PENDING_HISTORY_BYTES,
            Box::new(move |_dir, _id| {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
                Ok((opener_path.clone(), Box::new(Vec::<u8>::new())))
            }),
        );

        writer.enqueue_line("hello\n".to_string());
        writer.ensure_thread_started();
        entered_rx
            .recv()
            .expect("background writer should enter opener");

        assert_eq!(
            writer.flush_through_with_timeout(writer.current_seq(), Duration::from_millis(20)),
            None,
            "stalled disk I/O must time out instead of blocking indefinitely"
        );
        assert_eq!(writer.active_path(), None);

        // After timing out, the writer is marked failed so later calls return
        // immediately instead of stalling another 5s on every response.
        let started = Instant::now();
        assert!(!writer.enqueue_line("after-timeout\n".to_string()));
        assert_eq!(writer.flush_through(writer.current_seq()), None);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "subsequent flushes after timeout must return immediately"
        );

        let _ = release_tx.send(());
    }

    #[test]
    fn test_concurrent_flushes_all_wake_without_lost_notification() {
        let fake_path = PathBuf::from("/tmp/simulated-concurrent-flush.log");
        let opener_path = fake_path.clone();
        let writer = HistoryWriter::new(
            PathBuf::from("/tmp"),
            "concurrent-flush".into(),
            MAX_PENDING_HISTORY_BYTES,
            Box::new(move |_dir, _id| Ok((opener_path.clone(), Box::new(Vec::<u8>::new())))),
        );

        let handles: Vec<_> = (0..8)
            .map(|i| {
                let writer = Arc::clone(&writer);
                let expected = fake_path.clone();
                std::thread::spawn(move || {
                    for j in 0..20 {
                        writer.enqueue_line(format!("thread-{i}-line-{j}\n"));
                        let seq = writer.current_seq();
                        assert_eq!(
                            writer.flush_through_with_timeout(seq, Duration::from_secs(2)),
                            Some(expected.clone()),
                            "concurrent flush waiter must never suffer a lost wakeup"
                        );
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }
    }
}
