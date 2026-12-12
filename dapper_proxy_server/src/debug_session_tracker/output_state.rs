// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::VecDeque;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufWriter;
use std::io::ErrorKind;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::enums::OutputCategory;
use dapper_session::BufferedOutput;
use dapper_session::OutputEvent;
use dapper_session::SessionId;

const MAX_EVENT_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_BUFFERED_OUTPUT_BYTES: usize = 64 * 1024;
const HISTORY_FILE_ATTEMPTS: usize = 8;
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

fn open_history_file(dir: &Path, session_id: &SessionId) -> std::io::Result<(PathBuf, File)> {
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
            Ok(file) => return Ok((path, file)),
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

/// Encapsulates output messages from the debugger (stdout, stderr, console).
/// Writes output to a file so agents can read more if needed.
/// Maintains a bounded buffer of output events (capped by both event count and
/// RAM bytes) that is cleared after each context response.
#[derive(Debug)]
pub(super) struct OutputState {
    output_dir: PathBuf,
    session_id: SessionId,
    output_file_path: Option<PathBuf>,
    history_file: HistoryFile,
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

#[derive(Debug)]
enum HistoryFile {
    Unopened,
    Open(BufWriter<File>),
    Failed,
}

impl OutputState {
    pub fn new(session_id: &SessionId, max_output_lines: usize) -> Self {
        Self::with_dir(session_id, max_output_lines, get_dapper_output_dir())
    }

    fn with_dir(session_id: &SessionId, max_output_lines: usize, output_dir: PathBuf) -> Self {
        Self {
            output_dir,
            session_id: session_id.clone(),
            output_file_path: None,
            history_file: HistoryFile::Unopened,
            disabled: max_output_lines == 0,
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

    fn flush(&mut self) {
        if let HistoryFile::Open(writer) = &mut self.history_file
            && let Err(e) = writer.flush()
        {
            tracing::warn!(
                path = ?self.output_file_path,
                error = %e,
                "Failed to flush output history file; disabling history file"
            );
            self.history_file = HistoryFile::Failed;
        }
    }

    /// Buffer an output event for the context footer and append it to the history file.
    /// Only the first history file error is returned; the file is abandoned after it.
    pub fn add_output(
        &mut self,
        output: &str,
        category: Option<&OutputCategory>,
        dap_seq: Seq,
    ) -> std::io::Result<()> {
        if self.disabled {
            return Ok(());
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

        let written = self.write_history(output, category, dap_seq);
        if written.is_err() {
            self.history_file = HistoryFile::Failed;
        }
        written
    }

    fn write_history(
        &mut self,
        output: &str,
        category: Option<&OutputCategory>,
        dap_seq: Seq,
    ) -> std::io::Result<()> {
        if matches!(self.history_file, HistoryFile::Unopened) {
            let (path, file) = open_history_file(&self.output_dir, &self.session_id)?;
            self.output_file_path = Some(path);
            self.history_file = HistoryFile::Open(BufWriter::new(file));
        }
        if let HistoryFile::Open(writer) = &mut self.history_file {
            let category_str = category.map(|c| c.as_ref()).unwrap_or("unspecified");
            write!(writer, "[seq:{} {}] {}", dap_seq, category_str, output)?;
        }
        Ok(())
    }

    pub fn history_file_path(&self) -> Option<&Path> {
        match self.history_file {
            HistoryFile::Open(_) => self.output_file_path.as_deref(),
            HistoryFile::Unopened | HistoryFile::Failed => None,
        }
    }

    pub fn has_buffered_output(&self) -> bool {
        self.total_count > 0
    }

    pub fn take_buffered_output(&mut self) -> BufferedOutput {
        self.flush();
        let total_count = self.total_count;
        self.total_count = 0;
        self.head_bytes = 0;
        self.tail_bytes = 0;
        BufferedOutput {
            head: std::mem::take(&mut self.head),
            tail: self.tail.drain(..).collect(),
            total_count,
            ..Default::default()
        }
    }
}

#[cfg(test)]
impl OutputState {
    pub fn output_file_path(&self) -> PathBuf {
        self.output_file_path
            .clone()
            .unwrap_or_else(|| self.output_dir.join(format!("{}.log", self.session_id)))
    }

    pub fn buffer_len(&self) -> usize {
        self.total_count
    }

    /// Returns true if there is any output (file exists and has content)
    pub fn has_any(&mut self) -> bool {
        self.flush();
        self.output_file_path
            .as_ref()
            .and_then(|p| p.metadata().ok())
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    }

    pub fn read_last_lines(&mut self, max_lines: usize) -> std::io::Result<String> {
        self.flush();
        let path = self.output_file_path.as_ref().ok_or_else(|| {
            std::io::Error::new(ErrorKind::NotFound, "output history file unavailable")
        })?;

        let content = std::fs::read_to_string(path)?;
        let lines: Vec<&str> = content.lines().collect();

        let start_idx = lines.len().saturating_sub(max_lines);

        Ok(lines[start_idx..].join("\n"))
    }

    pub fn cleanup(&mut self) {
        self.history_file = HistoryFile::Unopened;
        if let Some(path) = self.output_file_path.take()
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
            Some(output_state.output_file_path().as_path())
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

        assert!(output_state.add_output("Event 1\n", None, Seq(1)).is_err());
        assert!(
            output_state.add_output("Event 2\n", None, Seq(2)).is_ok(),
            "only the first history file error should be reported"
        );
        assert_eq!(output_state.history_file_path(), None);
        assert_eq!(output_state.take_buffered_output().total_count, 2);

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

        let buffered = output_state.take_buffered_output();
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

        let buffered = output_state.take_buffered_output();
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

        let buffered = output_state.take_buffered_output();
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

        let buffered = output_state.take_buffered_output();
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

        let buffered = output_state.take_buffered_output();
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

        let buffered = output_state.take_buffered_output();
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

        assert_eq!(output_state.take_buffered_output().total_count, 1);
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

        let buffered = output_state.take_buffered_output();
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

        let buffered = output_state.take_buffered_output();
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
            .history_file_path()
            .expect("history file should be created")
            .to_path_buf();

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
        assert!(
            bad_state
                .add_output("should stay in ram only\n", None, Seq(1))
                .is_err()
        );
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
