// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::enums::OutputCategory;
use dapper_session::BufferedOutput;
use dapper_session::OutputEvent;
use dapper_session::SessionId;

use super::history_writer::HistoryWriter;
use super::history_writer::MAX_PENDING_HISTORY_BYTES;
use super::history_writer::PendingHistoryFlush;
use super::history_writer::open_history_file;

const MAX_EVENT_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_BUFFERED_OUTPUT_BYTES: usize = 64 * 1024;
const TRUNCATED_SUFFIX: &str = "... [truncated]";

fn get_dapper_output_dir() -> PathBuf {
    dapper_session::get_user_temp_dir().join("output")
}

fn truncate_event_output(output: &str, max_bytes: usize) -> String {
    if output.len() <= max_bytes {
        return output.to_string();
    }
    if max_bytes <= TRUNCATED_SUFFIX.len() {
        return output[..output.floor_char_boundary(max_bytes)].to_string();
    }
    let prefix_limit = max_bytes - TRUNCATED_SUFFIX.len();
    let prefix = &output[..output.floor_char_boundary(prefix_limit)];
    let mut truncated = String::with_capacity(prefix.len() + TRUNCATED_SUFFIX.len());
    truncated.push_str(prefix);
    truncated.push_str(TRUNCATED_SUFFIX);
    truncated
}

/// Encapsulates output messages from the debugger (stdout, stderr, console).
/// Writes output to a file via a dedicated background thread so agents can read
/// more if needed.
/// Maintains a bounded buffer of output events (capped by both event count and
/// RAM bytes) that is cleared after each context response.
#[derive(Debug)]
pub(super) struct OutputState {
    history: Arc<HistoryWriter>,
    disabled: bool,
    max_buffer_size: usize,
    max_event_bytes: usize,
    max_buffered_bytes: usize,
    head: Vec<OutputEvent>,
    tail: VecDeque<OutputEvent>,
    head_bytes: usize,
    tail_bytes: usize,
    total_count: usize,
}

impl OutputState {
    pub fn new(session_id: &SessionId, max_output_lines: usize) -> Self {
        Self::with_dir(session_id, max_output_lines, get_dapper_output_dir())
    }

    fn with_dir(session_id: &SessionId, max_output_lines: usize, output_dir: PathBuf) -> Self {
        let disabled = max_output_lines == 0;
        let history = if disabled {
            HistoryWriter::disabled(output_dir, session_id.clone())
        } else {
            HistoryWriter::new(
                output_dir,
                session_id.clone(),
                MAX_PENDING_HISTORY_BYTES,
                Box::new(open_history_file),
            )
        };
        Self {
            history,
            disabled,
            max_buffer_size: max_output_lines,
            max_event_bytes: MAX_EVENT_OUTPUT_BYTES,
            max_buffered_bytes: MAX_BUFFERED_OUTPUT_BYTES,
            head: Vec::new(),
            tail: VecDeque::new(),
            head_bytes: 0,
            tail_bytes: 0,
            total_count: 0,
        }
    }

    /// Buffer an output event for the context footer (capped in RAM) and queue
    /// the full line for the background history writer without doing disk I/O.
    /// Returns a [`HistoryWriter`] handle when the caller should ensure the
    /// background writer thread is started after dropping the tracker mutex.
    pub fn buffer_output(
        &mut self,
        output: &str,
        category: Option<&OutputCategory>,
        dap_seq: Seq,
    ) -> Option<Arc<HistoryWriter>> {
        if self.disabled {
            return None;
        }

        let head_capacity = self.max_buffer_size / 2;
        let tail_capacity = self.max_buffer_size - head_capacity;
        let head_byte_budget = if tail_capacity == 0 {
            self.max_buffered_bytes
        } else if head_capacity == 0 {
            0
        } else {
            self.max_buffered_bytes / 2
        };
        let tail_byte_budget = self.max_buffered_bytes - head_byte_budget;

        let event = OutputEvent {
            seq: dap_seq,
            category: category.cloned(),
            output: truncate_event_output(output, self.max_event_bytes),
            ..Default::default()
        };

        if self.tail.is_empty()
            && head_capacity > 0
            && self.head.len() < head_capacity
            && self.head_bytes + event.output.len() <= head_byte_budget
        {
            self.head_bytes += event.output.len();
            self.head.push(event);
        } else if tail_capacity > 0 && tail_byte_budget > 0 {
            let mut event = event;
            if event.output.len() > tail_byte_budget {
                event.output = truncate_event_output(&event.output, tail_byte_budget);
            }
            while self.tail.len() >= tail_capacity
                || (!self.tail.is_empty()
                    && self.tail_bytes + event.output.len() > tail_byte_budget)
            {
                if let Some(evicted) = self.tail.pop_front() {
                    self.tail_bytes = self.tail_bytes.saturating_sub(evicted.output.len());
                } else {
                    break;
                }
            }
            if self.tail_bytes + event.output.len() <= tail_byte_budget {
                self.tail_bytes += event.output.len();
                self.tail.push_back(event);
            }
        }

        self.total_count += 1;

        let category_str = category.map_or("unspecified", |c| c.as_ref());
        let formatted = format!("[seq:{} {}] {}", dap_seq, category_str, output);
        if self.history.enqueue_line(formatted) {
            Some(Arc::clone(&self.history))
        } else {
            None
        }
    }

    pub fn has_buffered_output(&self) -> bool {
        self.total_count > 0
    }

    pub fn take_buffered_output(&mut self) -> (BufferedOutput, PendingHistoryFlush) {
        let total_count = self.total_count;
        self.total_count = 0;
        self.head_bytes = 0;
        self.tail_bytes = 0;
        let buffered = BufferedOutput {
            head: std::mem::take(&mut self.head),
            tail: self.tail.drain(..).collect(),
            total_count,
            ..Default::default()
        };
        (buffered, self.history.pending_flush())
    }
}

#[cfg(test)]
impl OutputState {
    pub fn add_output(
        &mut self,
        output: &str,
        category: Option<&OutputCategory>,
        dap_seq: Seq,
    ) -> std::io::Result<()> {
        if let Some(writer) = self.buffer_output(output, category, dap_seq) {
            writer.ensure_thread_started();
        }
        Ok(())
    }

    pub fn flush(&self) -> Option<PathBuf> {
        self.history.flush_through(self.history.current_seq())
    }

    pub fn history_file_path(&self) -> Option<PathBuf> {
        self.history.active_path()
    }
    pub fn output_file_path(&self) -> PathBuf {
        self.history
            .active_path()
            .unwrap_or_else(|| self.history.default_path())
    }

    pub fn buffer_len(&self) -> usize {
        self.total_count
    }

    /// Returns true if there is any output (file exists and has content)
    pub fn has_any(&mut self) -> bool {
        let Some(path) = self.flush() else {
            return false;
        };
        path.metadata().map(|m| m.len() > 0).unwrap_or(false)
    }

    pub fn read_last_lines(&mut self, max_lines: usize) -> std::io::Result<String> {
        let path = self.flush().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "output history file unavailable",
            )
        })?;

        let content = std::fs::read_to_string(&path)?;
        let lines: Vec<&str> = content.lines().collect();

        let start_idx = lines.len().saturating_sub(max_lines);

        Ok(lines[start_idx..].join("\n"))
    }

    pub fn cleanup(&mut self) {
        if let Some(path) = self.history.close_and_path()
            && path.exists()
            && let Err(e) = std::fs::remove_file(&path)
        {
            tracing::warn!(
                error = %e,
                path = %path.display(),
                "Failed to cleanup output file"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use dapper_dap_protocol::data_types::Seq;

    use super::*;

    #[test]
    fn test_output_state_file_operations() {
        let session_id = make_test_session_id("file-ops");
        let mut output_state = OutputState::new(&session_id, 20);

        // Write multiple lines with different DAP seq numbers
        output_state
            .add_output("Line 1\n", Some(&OutputCategory::Stdout), Seq(100))
            .unwrap();
        output_state
            .add_output("Line 2\n", Some(&OutputCategory::Stdout), Seq(101))
            .unwrap();
        output_state
            .add_output("Line 3\n", Some(&OutputCategory::Stdout), Seq(102))
            .unwrap();

        // Verify file exists and has content
        assert!(output_state.has_any());
        assert_eq!(
            output_state.history_file_path(),
            Some(output_state.output_file_path())
        );

        // Read last lines
        let content = output_state.read_last_lines(10).unwrap();
        assert!(content.contains("Line 1"));
        assert!(content.contains("Line 2"));
        assert!(content.contains("Line 3"));

        // Cleanup
        output_state.cleanup();
        assert!(!output_state.output_file_path().exists());
    }

    #[test]
    fn test_output_state_read_last_lines() {
        let session_id = make_test_session_id("last-lines");
        let mut output_state = OutputState::new(&session_id, 20);

        // Write 5 lines in a single output event
        output_state
            .add_output(
                "Line 1\nLine 2\nLine 3\nLine 4\nLine 5\n",
                Some(&OutputCategory::Stdout),
                Seq(100),
            )
            .unwrap();

        // Read last 3 lines
        let content = output_state.read_last_lines(3).unwrap();
        assert!(!content.contains("Line 1"));
        assert!(!content.contains("Line 2"));
        assert!(content.contains("Line 3"));
        assert!(content.contains("Line 4"));
        assert!(content.contains("Line 5"));

        // Read all lines (more than available)
        let content = output_state.read_last_lines(10).unwrap();
        assert!(content.contains("Line 1"));
        assert!(content.contains("Line 5"));

        // Cleanup
        output_state.cleanup();
    }

    #[test]
    fn test_output_state_disabled_when_max_lines_zero() {
        let session_id = make_test_session_id("disabled");
        let mut output_state = OutputState::new(&session_id, 0);

        // Should silently succeed when disabled (no error, no file created)
        let result = output_state.add_output("This should not be written\n", None, Seq(100));
        assert!(result.is_ok());

        // File should not exist since disabled
        assert!(!output_state.output_file_path().exists());
    }

    #[test]
    fn test_output_is_buffered_when_history_file_is_unavailable() {
        let session_id = make_test_session_id("no-history-file");
        let not_a_directory = std::env::temp_dir().join(format!("dapper-{session_id}"));
        std::fs::write(&not_a_directory, "").unwrap();
        let mut output_state = OutputState::with_dir(&session_id, 20, not_a_directory.clone());

        output_state.add_output("Event 1\n", None, Seq(1)).unwrap();
        output_state.add_output("Event 2\n", None, Seq(2)).unwrap();
        assert_eq!(take_and_flush(&mut output_state).total_count, 2);
        assert_eq!(output_state.history_file_path(), None);

        std::fs::remove_file(&not_a_directory).unwrap();
    }

    #[test]
    fn test_take_buffered_output_within_capacity() {
        let session_id = make_test_session_id("take-buf");
        let mut output_state = OutputState::new(&session_id, 20);

        for i in 1..=5 {
            output_state
                .add_output(
                    &format!("Event {}\n", i),
                    Some(&OutputCategory::Stdout),
                    Seq(i as i64),
                )
                .unwrap();
        }

        let buffered = take_and_flush(&mut output_state);
        assert_eq!(buffered.total_count, 5);
        assert_eq!(buffered.head.len(), 5);
        assert!(buffered.tail.is_empty());
        assert_eq!(buffered.head[0].output, "Event 1\n");
        assert_eq!(buffered.head[4].output, "Event 5\n");

        // Buffer should be empty after draining
        assert!(!output_state.has_buffered_output());

        // Cleanup
        output_state.cleanup();
    }

    fn take_and_flush(state: &mut OutputState) -> BufferedOutput {
        let (buffered, pending_flush) = state.take_buffered_output();
        let _ = pending_flush.flush();
        buffered
    }

    fn make_test_session_id(label: &str) -> SessionId {
        format!(
            "test-{}-{}",
            label,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
        .into()
    }

    #[test]
    fn test_bounded_buffer_retains_head_and_tail() {
        let session_id = make_test_session_id("bounded-head-tail");
        let mut output_state = OutputState::new(&session_id, 4);

        for i in 1..=10 {
            output_state
                .add_output(
                    &format!("Event {}\n", i),
                    Some(&OutputCategory::Stdout),
                    Seq(i as i64),
                )
                .unwrap();
        }

        assert_eq!(output_state.buffer_len(), 10);

        let buffered = take_and_flush(&mut output_state);
        assert_eq!(buffered.total_count, 10);
        assert_eq!(buffered.head.len(), 2);
        assert_eq!(buffered.tail.len(), 2);
        assert_eq!(buffered.head[0].output, "Event 1\n");
        assert_eq!(buffered.head[1].output, "Event 2\n");
        assert_eq!(buffered.tail[0].output, "Event 9\n");
        assert_eq!(buffered.tail[1].output, "Event 10\n");

        let content = output_state.read_last_lines(100).unwrap();
        for i in 1..=10 {
            assert!(
                content.contains(&format!("Event {}", i)),
                "Disk file should contain Event {}",
                i
            );
        }

        output_state.cleanup();
    }

    #[test]
    fn test_bounded_buffer_no_truncation_within_limit() {
        let session_id = make_test_session_id("bounded-within-limit");
        let mut output_state = OutputState::new(&session_id, 10);

        for i in 1..=5 {
            output_state
                .add_output(
                    &format!("Event {}\n", i),
                    Some(&OutputCategory::Stdout),
                    Seq(i as i64),
                )
                .unwrap();
        }

        assert_eq!(output_state.buffer_len(), 5);

        let buffered = take_and_flush(&mut output_state);
        assert_eq!(buffered.total_count, 5);
        let all_events: Vec<_> = buffered.head.iter().chain(buffered.tail.iter()).collect();
        assert_eq!(all_events.len(), 5);
        for (i, event) in all_events.iter().enumerate() {
            assert_eq!(event.output, format!("Event {}\n", i + 1));
        }

        output_state.cleanup();
    }

    #[test]
    fn test_bounded_buffer_resets_after_drain() {
        let session_id = make_test_session_id("bounded-reset");
        let mut output_state = OutputState::new(&session_id, 4);

        for i in 1..=10 {
            output_state
                .add_output(
                    &format!("Event {}\n", i),
                    Some(&OutputCategory::Stdout),
                    Seq(i as i64),
                )
                .unwrap();
        }

        let buffered = take_and_flush(&mut output_state);
        assert_eq!(buffered.total_count, 10);
        assert_eq!(buffered.head.len(), 2);
        assert_eq!(buffered.tail.len(), 2);
        assert_eq!(buffered.head[0].output, "Event 1\n");
        assert_eq!(buffered.head[1].output, "Event 2\n");
        assert_eq!(buffered.tail[0].output, "Event 9\n");
        assert_eq!(buffered.tail[1].output, "Event 10\n");

        assert_eq!(output_state.buffer_len(), 0);
        assert!(!output_state.has_buffered_output());

        for i in 11..=13 {
            output_state
                .add_output(
                    &format!("Event {}\n", i),
                    Some(&OutputCategory::Stdout),
                    Seq(i as i64),
                )
                .unwrap();
        }

        assert_eq!(output_state.buffer_len(), 3);

        let buffered = take_and_flush(&mut output_state);
        assert_eq!(buffered.total_count, 3);
        let all_events: Vec<_> = buffered.head.iter().chain(buffered.tail.iter()).collect();
        assert_eq!(all_events.len(), 3);
        assert_eq!(all_events[0].output, "Event 11\n");
        assert_eq!(all_events[1].output, "Event 12\n");
        assert_eq!(all_events[2].output, "Event 13\n");

        output_state.cleanup();
    }

    #[test]
    fn test_bounded_buffer_size_one_keeps_last_event() {
        let session_id = make_test_session_id("bounded-size-one");
        let mut output_state = OutputState::new(&session_id, 1);

        for i in 1..=5 {
            output_state
                .add_output(
                    &format!("Event {}\n", i),
                    Some(&OutputCategory::Stdout),
                    Seq(i as i64),
                )
                .unwrap();
        }

        let buffered = take_and_flush(&mut output_state);
        assert_eq!(buffered.total_count, 5);
        assert!(buffered.head.is_empty());
        assert_eq!(buffered.tail.len(), 1);
        assert_eq!(buffered.tail[0].output, "Event 5\n");

        output_state.cleanup();
    }

    #[test]
    fn test_huge_max_output_lines_does_not_preallocate() {
        let session_id = make_test_session_id("huge-max-lines");
        let mut output_state = OutputState::new(&session_id, usize::MAX / 2);

        output_state
            .add_output("Event 1\n", Some(&OutputCategory::Stdout), Seq(1))
            .unwrap();

        assert_eq!(take_and_flush(&mut output_state).total_count, 1);
        output_state.cleanup();
    }

    #[test]
    fn test_bounded_buffer_exactly_at_capacity() {
        let session_id = make_test_session_id("bounded-exact-cap");
        let mut output_state = OutputState::new(&session_id, 4);

        for i in 1..=4 {
            output_state
                .add_output(
                    &format!("Event {}\n", i),
                    Some(&OutputCategory::Stdout),
                    Seq(i as i64),
                )
                .unwrap();
        }

        let buffered = take_and_flush(&mut output_state);
        assert_eq!(buffered.total_count, 4);
        assert_eq!(buffered.head.len(), 2);
        assert_eq!(buffered.tail.len(), 2);
        assert_eq!(buffered.head[0].output, "Event 1\n");
        assert_eq!(buffered.head[1].output, "Event 2\n");
        assert_eq!(buffered.tail[0].output, "Event 3\n");
        assert_eq!(buffered.tail[1].output, "Event 4\n");

        output_state.cleanup();
    }

    #[test]
    fn test_buffered_output_bytes_are_capped_per_event_and_total() {
        let dir = std::env::temp_dir().join(format!(
            "dapper-output-cap-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let out_dir = dir.join("output");
        let session_id = make_test_session_id("byte-cap");
        let mut output_state = OutputState::with_dir(&session_id, 100, out_dir);

        let huge = "x".repeat(256 * 1024);
        for i in 1..=10 {
            output_state
                .add_output(&huge, Some(&OutputCategory::Stdout), Seq(i))
                .unwrap();
        }

        let buffered = take_and_flush(&mut output_state);
        let path = output_state
            .history_file_path()
            .expect("history file should exist")
            .to_path_buf();
        assert_eq!(buffered.total_count, 10);

        let all_events: Vec<_> = buffered.head.iter().chain(buffered.tail.iter()).collect();
        assert!(!all_events.is_empty());
        let total_ram_bytes: usize = all_events.iter().map(|e| e.output.len()).sum();
        assert!(total_ram_bytes <= MAX_BUFFERED_OUTPUT_BYTES);
        for event in &all_events {
            assert!(event.output.len() <= MAX_EVENT_OUTPUT_BYTES);
            assert!(event.output.ends_with(TRUNCATED_SUFFIX));
        }

        let on_disk_len = std::fs::metadata(&path).unwrap().len() as usize;
        assert!(on_disk_len >= 10 * huge.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_history_dir_and_file_have_private_permissions_and_reject_unsafe_session_id() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "dapper-output-perm-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let out_dir = dir.join("output");
        let session_id = make_test_session_id("perms");
        let mut output_state = OutputState::with_dir(&session_id, 20, out_dir.clone());

        output_state
            .add_output("secret line\n", Some(&OutputCategory::Stdout), Seq(1))
            .unwrap();
        let path = output_state
            .flush()
            .expect("history file should be created");

        let dir_mode = std::fs::symlink_metadata(&out_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        let escape_target = dir.join("escape.log");
        std::fs::write(&escape_target, "keep").unwrap();
        let bad_id: SessionId = "../escape".into();
        let mut bad_state = OutputState::with_dir(&bad_id, 20, out_dir);
        bad_state
            .add_output("should stay in ram only\n", None, Seq(1))
            .unwrap();
        assert_eq!(bad_state.flush(), None);
        assert_eq!(bad_state.history_file_path(), None);
        bad_state.cleanup();
        assert_eq!(
            std::fs::read_to_string(&escape_target).unwrap(),
            "keep",
            "cleanup must not delete an unvalidated path it never created"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
