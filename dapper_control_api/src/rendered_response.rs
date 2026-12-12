// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Context;

const MAX_RESPONSE_SIZE: usize = 100_000;
const SPILL_FILE_ATTEMPTS: usize = 8;

fn truncate_at_char_boundary(s: &str, max_bytes: usize) -> &str {
    &s[..s.floor_char_boundary(max_bytes)]
}

/// A rendered DAP response, split by whether it fits inline.
///
/// Purely a size decision — the *caller* chooses whether and where to
/// persist the full text of an oversized response.
pub enum RenderedResponse {
    Complete(String),
    Truncated {
        /// The first `MAX_RESPONSE_SIZE` bytes (rounded down to a char
        /// boundary).
        shown: String,
        /// The full rendered text, for the caller to persist.
        full: String,
    },
}

impl RenderedResponse {
    pub fn from_text(text: String) -> Self {
        if text.len() > MAX_RESPONSE_SIZE {
            let shown = truncate_at_char_boundary(&text, MAX_RESPONSE_SIZE).to_string();
            Self::Truncated { shown, full: text }
        } else {
            Self::Complete(text)
        }
    }

    /// Spill an oversized response to the user temp dir (best-effort) and
    /// return the final text. Does blocking filesystem IO on the truncated
    /// path — async callers should run this via `spawn_blocking`.
    pub fn spill_to_temp_and_render(self) -> String {
        self.spill_to_dir_and_render(&dapper_session::get_user_temp_dir())
    }

    fn spill_to_dir_and_render(self, dir: &Path) -> String {
        match self {
            Self::Complete(text) => text,
            Self::Truncated { shown, full } => {
                let path = save_response_to_temp_file_in(dir, &full)
                    .inspect_err(|e| {
                        tracing::warn!("Failed to save large response to file: {:#}", e);
                    })
                    .ok();
                match path {
                    Some(path) => format!(
                        "{}...\n\n[Response truncated: {} bytes total, showing first {}. Full response saved to: {}]",
                        shown,
                        full.len(),
                        shown.len(),
                        path
                    ),
                    None => format!(
                        "{}...\n\n[Response truncated: {} bytes total, showing first {}]",
                        shown,
                        full.len(),
                        shown.len()
                    ),
                }
            }
        }
    }
}

fn save_response_to_temp_file_in(dir: &Path, content: &str) -> anyhow::Result<String> {
    // Timestamp alone can collide across processes or rapid calls; the pid
    // and a per-process counter make the name unique.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    dapper_session::ensure_private_dir(dir)
        .with_context(|| format!("Failed to prepare temp directory '{}'", dir.display()))?;

    for _ in 0..SPILL_FILE_ATTEMPTS {
        let path = dir.join(format!(
            "dapper-response-{}-{}-{}.json",
            timestamp,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                if let Err(e) = file
                    .write_all(content.as_bytes())
                    .and_then(|()| file.flush())
                {
                    let _ = std::fs::remove_file(&path);
                    return Err(e).with_context(|| {
                        format!("Failed to write response file '{}'", path.display())
                    });
                }
                return Ok(path.to_string_lossy().into_owned());
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Failed to create response file '{}'", path.display())
                });
            }
        }
    }
    anyhow::bail!(
        "Could not create a unique response spill file in '{}'",
        dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_at_char_boundary_rounds_down_to_char() {
        let s = "a★b";
        assert_eq!(truncate_at_char_boundary(s, 2), "a");
        assert_eq!(truncate_at_char_boundary(s, 3), "a");
        assert_eq!(truncate_at_char_boundary(s, 4), "a★");
        assert_eq!(truncate_at_char_boundary(s, s.len()), s);
        assert_eq!(truncate_at_char_boundary(s, s.len() + 1), s);
        assert_eq!(truncate_at_char_boundary("", 0), "");
    }

    #[test]
    fn rendered_response_small_text_is_complete() {
        let text = "small".to_string();
        match RenderedResponse::from_text(text.clone()) {
            RenderedResponse::Complete(t) => assert_eq!(t, text),
            RenderedResponse::Truncated { .. } => panic!("small text must not truncate"),
        }
    }

    #[test]
    fn rendered_response_oversized_text_truncates_at_char_boundary() {
        // 3-byte chars ensure MAX_RESPONSE_SIZE can land mid-character;
        // truncation must round down to a boundary instead of panicking.
        let ch = "\u{2501}"; // ━, 3 bytes
        let repeat = MAX_RESPONSE_SIZE / ch.len() + 10;
        let text = ch.repeat(repeat);
        assert!(text.len() > MAX_RESPONSE_SIZE);

        match RenderedResponse::from_text(text.clone()) {
            RenderedResponse::Complete(_) => panic!("oversized text must truncate"),
            RenderedResponse::Truncated { shown, full } => {
                assert_eq!(full, text, "the full text must be preserved for spilling");
                assert!(shown.len() <= MAX_RESPONSE_SIZE);
                assert!(
                    shown.is_char_boundary(shown.len()),
                    "shown prefix must end on a char boundary"
                );
                assert!(text.starts_with(&shown));
            }
        }
    }

    #[test]
    fn spill_uses_private_permissions_and_reports_shown_byte_count() {
        let tmp = tempfile::tempdir().unwrap();
        let spill_dir = tmp.path().join("spill");
        // 3-byte char rounds 100_000 down to 99_999.
        let ch = "\u{2501}";
        let text = ch.repeat(MAX_RESPONSE_SIZE / ch.len() + 10);
        let expected_shown = (MAX_RESPONSE_SIZE / ch.len()) * ch.len();
        assert_ne!(expected_shown, MAX_RESPONSE_SIZE);

        let rendered =
            RenderedResponse::from_text(text.clone()).spill_to_dir_and_render(&spill_dir);

        assert!(
            rendered.contains(&format!(
                "[Response truncated: {} bytes total, showing first {}. Full response saved to: ",
                text.len(),
                expected_shown
            )),
            "notice must report shown.len(), not MAX_RESPONSE_SIZE: {rendered}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::symlink_metadata(&spill_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "spill dir must have mode 0700");

            let entries: Vec<_> = std::fs::read_dir(&spill_dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(entries.len(), 1);
            let file_mode = std::fs::symlink_metadata(&entries[0])
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "spill file must have mode 0600");
            assert_eq!(std::fs::read_to_string(&entries[0]).unwrap(), text);
        }
    }

    #[cfg(unix)]
    #[test]
    fn spill_refuses_symlinked_dir_and_still_reports_shown_byte_count() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let ch = "\u{2501}";
        let text = ch.repeat(MAX_RESPONSE_SIZE / ch.len() + 10);
        let expected_shown = (MAX_RESPONSE_SIZE / ch.len()) * ch.len();

        let rendered = RenderedResponse::from_text(text.clone()).spill_to_dir_and_render(&link);

        assert!(
            rendered.ends_with(&format!(
                "[Response truncated: {} bytes total, showing first {}]",
                text.len(),
                expected_shown
            )),
            "fallback notice must report shown.len(): {rendered}"
        );
        assert_eq!(
            std::fs::read_dir(&target).unwrap().count(),
            0,
            "nothing may be written through a symlinked spill dir"
        );
    }
}
