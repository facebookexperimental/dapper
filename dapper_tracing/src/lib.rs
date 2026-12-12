// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

pub mod events;

use std::backtrace::Backtrace;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::IsTerminal;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Once;

use anyhow::Context;
use anyhow::Result;
use tracing_glog::Glog;
use tracing_glog::GlogFields;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

/// Get a user-specific temporary directory for dapper.
/// On Unix, appends the username to avoid collisions on shared multi-user systems.
/// On Windows, temp_dir() is already per-user.
///
/// Deliberate copy of `dapper_session::get_user_temp_dir` so this crate
/// stays dependency-free; the two must agree so logs and session artifacts
/// land under the same directory. Change both together.
fn get_user_temp_dir() -> PathBuf {
    let base = std::env::temp_dir();
    #[cfg(unix)]
    {
        let username = std::env::var("USER").unwrap_or_else(|_| "unknown".to_string());
        base.join(format!("dapper-{}", username))
    }
    #[cfg(not(unix))]
    {
        base.join("dapper")
    }
}

/// Get the default log file path for dapper proxy server logs.
///
/// Returns a platform-appropriate path based on the DAPPER_LOG_PATH environment
/// variable, or uses the system temp directory if not set.
pub fn default_log_file_path() -> PathBuf {
    default_log_file_path_from(std::env::var_os("DAPPER_LOG_PATH"))
}

fn default_log_file_path_from(log_path_env: Option<OsString>) -> PathBuf {
    log_path_env
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| get_user_temp_dir().join("dapper_proxy_server.log"))
}

/// Cap on a caller-supplied reason, marker included. `dapper proxy` stamps one
/// onto every Scuba sample for the life of the process, and an MCP client can
/// send one per tool call, so an unbounded string is amplified across a whole
/// session.
pub(crate) const MAX_REASON_LEN: usize = 200;

const TRUNCATION_MARKER: &str = "...";

/// Characters dropped outright from a reason: C0/C1 controls, plus the
/// zero-width and bidi formatters that can hide or visually reorder the rest of
/// a log line. Whitespace is handled separately, as a word separator.
fn is_unsafe_in_logs(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{feff}')
}

/// Make a caller-supplied `--reason` (CLI) or `reason` (MCP tool argument) safe
/// to log, or `None` if nothing is left.
///
/// Truncation is marked so a cut reason stays distinguishable in telemetry from
/// one that genuinely ended there.
pub fn normalize_reason(reason: &str) -> Option<String> {
    let mut normalized = reason
        .split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|c| !is_unsafe_in_logs(*c))
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .fold(String::new(), |mut acc, word| {
            if !acc.is_empty() {
                acc.push(' ');
            }
            acc.push_str(&word);
            acc
        });

    if normalized.is_empty() {
        return None;
    }
    if normalized.chars().count() > MAX_REASON_LEN {
        normalized = normalized
            .chars()
            .take(MAX_REASON_LEN.saturating_sub(TRUNCATION_MARKER.chars().count()))
            .collect();
        normalized.push_str(TRUNCATION_MARKER);
    }
    Some(normalized)
}

pub type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync + 'static>;

/// Events with this target are kept out of the stderr console, for errors the
/// binary already reports to the user itself; log files and telemetry layers
/// still receive them.
pub const NOT_ON_CONSOLE: &str = "dapper::not_on_console";

pub fn default_layers() -> Result<Vec<BoxedLayer>> {
    let filter = EnvFilter::from_default_env();
    let console_layer: BoxedLayer = Box::new(
        console_logging_layer()
            .with_filter(filter.clone())
            .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                metadata.target() != NOT_ON_CONSOLE
            })),
    );

    let mut layers = vec![console_layer];

    // Add file logging layer if available, but don't fail if file can't be opened
    match file_logging_layer(&default_log_file_path()) {
        Ok(file_layer) => {
            layers.push(Box::new(file_layer.with_filter(filter)));
        }
        Err(e) => {
            eprintln!("Warning: {:#}. File logging disabled.", e);
        }
    }

    Ok(layers)
}

/// Create a console logging layer for stderr output.
///
/// This function creates a tracing layer that outputs human-readable logs to stderr
/// with appropriate ANSI color formatting based on terminal capabilities.
pub fn console_logging_layer() -> impl Layer<Registry> {
    tracing_subscriber::fmt::Layer::default()
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .event_format(Glog::default().with_timer(tracing_glog::LocalTime::default()))
        .fmt_fields(GlogFields::default())
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: POSIX `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

fn log_parent_dir(file_path: &Path) -> Option<&Path> {
    file_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
}

#[cfg(unix)]
fn ensure_safe_log_parent_unix(parent: &Path) -> Result<()> {
    use std::io::ErrorKind;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    let mut current = PathBuf::new();
    for comp in parent.components() {
        current.push(comp);
        if matches!(comp, Component::RootDir | Component::CurDir) {
            continue;
        }
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if meta.uid() != 0 {
                        anyhow::bail!(
                            "Refusing to traverse symlinked log directory '{}'",
                            current.display()
                        );
                    }
                    continue;
                }
                if !meta.is_dir() {
                    anyhow::bail!(
                        "Log path ancestor '{}' is not a directory",
                        current.display()
                    );
                }
                if meta.uid() != current_uid() && meta.uid() != 0 {
                    anyhow::bail!(
                        "Refusing to use log directory '{}' not owned by the current user",
                        current.display()
                    );
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                match std::fs::DirBuilder::new().mode(0o700).create(&current) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("Failed to create log directory '{}'", current.display())
                        });
                    }
                }
                let meta = std::fs::symlink_metadata(&current).with_context(|| {
                    format!("Failed to inspect log directory '{}'", current.display())
                })?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    anyhow::bail!(
                        "Refusing to use symlinked or non-directory log path '{}'",
                        current.display()
                    );
                }
                if meta.uid() != current_uid() && meta.uid() != 0 {
                    anyhow::bail!(
                        "Refusing to use log directory '{}' not owned by the current user",
                        current.display()
                    );
                }
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("Failed to inspect log directory '{}'", current.display())
                });
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn open_private_log_file_unix(file_path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;

    if file_path == Path::new("/dev/null") {
        let mut opts = OpenOptions::new();
        opts.append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = opts
            .open(file_path)
            .with_context(|| format!("Failed to open '{}'", file_path.display()))?;
        let meta = file
            .metadata()
            .with_context(|| format!("Failed to inspect '{}'", file_path.display()))?;
        if !meta.file_type().is_char_device() {
            anyhow::bail!(
                "Expected '{}' to be a character device",
                file_path.display()
            );
        }
        return Ok(file);
    }

    if let Some(parent) = log_parent_dir(file_path) {
        ensure_safe_log_parent_unix(parent)?;
    }

    let mut opts = OpenOptions::new();
    // `O_NOFOLLOW` atomically rejects symlinks (including raced-in symlinks with
    // `O_CREAT`), and `O_NONBLOCK` prevents blocking if a FIFO was planted.
    opts.append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let log_file = opts
        .open(file_path)
        .with_context(|| format!("Failed to open log file '{}'", file_path.display()))?;

    let fd_meta = log_file
        .metadata()
        .with_context(|| format!("Failed to inspect log file '{}'", file_path.display()))?;
    if !fd_meta.is_file() {
        anyhow::bail!(
            "Refusing to use non-regular log file '{}'",
            file_path.display()
        );
    }
    if fd_meta.uid() != current_uid() {
        anyhow::bail!(
            "Refusing to use log file '{}' not owned by the current user",
            file_path.display()
        );
    }
    if fd_meta.nlink() != 1 {
        anyhow::bail!(
            "Refusing to use hardlinked log file '{}'",
            file_path.display()
        );
    }
    if fd_meta.permissions().mode() & 0o777 != 0o600 {
        log_file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!(
                    "Failed to set 0600 permissions on log file '{}'",
                    file_path.display()
                )
            })?;
    }

    Ok(log_file)
}

/// Create a file logging layer for the specified file path.
///
/// This function creates a tracing layer that outputs structured JSON logs to a file.
/// The file is created if it doesn't exist and logs are appended to existing content.
pub fn file_logging_layer(file_path: &Path) -> Result<impl Layer<Registry>> {
    #[cfg(unix)]
    let log_file = open_private_log_file_unix(file_path)?;

    #[cfg(not(unix))]
    let log_file = {
        if let Some(parent) = log_parent_dir(file_path) {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create log directory '{}'", parent.display())
            })?;
        }
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(file_path)
            .with_context(|| format!("Failed to open log file '{}'", file_path.display()))?
    };

    Ok(tracing_subscriber::fmt::Layer::default()
        .json()
        .with_file(true)
        .with_line_number(true)
        .with_writer(log_file))
}

fn format_and_log_panic(info: &std::panic::PanicHookInfo<'_>) {
    let backtrace = Backtrace::force_capture();

    let payload = info.payload();
    let message = if let Some(s) = payload.downcast_ref::<&str>() {
        *s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "Unknown panic payload"
    };

    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "unknown location".to_string());

    tracing::error!(
        "Process panicked: {} at {}\nBacktrace:\n{}",
        message,
        location,
        backtrace
    );
}

fn install_panic_hook() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Run the previous hook first so the original panic always reaches
        // stderr even if `tracing::error!` panics inside the hook (which causes
        // std to abort immediately via `MustAbort::PanicInHook`).
        previous_hook(info);
        format_and_log_panic(info);
    }));
}

/// Set up a panic hook that runs the previous hook and logs panics with their
/// backtraces, so a panic still reaches stderr when the log filter drops it or
/// logging fails. Safe to call multiple times: the hook is installed at most
/// once per process.
pub fn set_panic_hook() {
    static PANIC_HOOK_ONCE: Once = Once::new();
    PANIC_HOOK_ONCE.call_once(install_panic_hook);
}

/// Install `layers` as the global tracing subscriber and set the panic hook.
pub fn init_logging(layers: Vec<BoxedLayer>) -> Result<()> {
    let subscriber = Registry::default().with(layers);

    tracing::subscriber::set_global_default(subscriber)
        .context("Failed to set global subscriber")?;

    set_panic_hook();

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;

    type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

    struct RestorePanicHook(Option<Arc<PanicHook>>);

    impl Drop for RestorePanicHook {
        fn drop(&mut self) {
            if !std::thread::panicking()
                && let Some(saved) = self.0.take()
            {
                std::panic::set_hook(Box::new(move |info| saved(info)));
            }
        }
    }

    struct OrderRecordingLayer {
        order: Arc<Mutex<Vec<&'static str>>>,
    }

    impl<S: tracing::Subscriber> Layer<S> for OrderRecordingLayer {
        fn on_event(
            &self,
            _event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.order.lock().unwrap().push("tracing");
        }
    }

    #[test]
    fn panic_hook_runs_previous_hook_first_and_is_idempotent() {
        const MARKER: &str = "dapper_tracing panic hook test";
        let test_thread = std::thread::current().id();
        let original = Arc::new(std::panic::take_hook());
        let restore = RestorePanicHook(Some(Arc::clone(&original)));
        let prev_calls = Arc::new(AtomicUsize::new(0));
        let prev_calls_hook = Arc::clone(&prev_calls);
        let order = Arc::new(Mutex::new(Vec::new()));
        let order_hook = Arc::clone(&order);

        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == test_thread
                && info.payload().downcast_ref::<&str>() == Some(&MARKER)
            {
                prev_calls_hook.fetch_add(1, Ordering::SeqCst);
                order_hook.lock().unwrap().push("previous");
            } else {
                // Tests run in parallel: another test's panic must still print.
                original(info);
            }
        }));
        set_panic_hook();
        set_panic_hook();

        let subscriber = Registry::default().with(OrderRecordingLayer {
            order: Arc::clone(&order),
        });
        let result = tracing::subscriber::with_default(subscriber, || {
            std::panic::catch_unwind(|| std::panic::panic_any(MARKER))
        });
        drop(restore);

        assert!(result.is_err());
        assert_eq!(
            prev_calls.load(Ordering::SeqCst),
            1,
            "the previous hook must run once even if set_panic_hook is called repeatedly"
        );
        assert_eq!(
            *order.lock().unwrap(),
            vec!["previous", "tracing"],
            "previous hook must run before tracing::error! and each must fire only once"
        );
    }

    #[test]
    fn empty_log_path_env_falls_back_to_default() {
        let default = default_log_file_path_from(None);
        assert_eq!(default_log_file_path_from(Some(OsString::new())), default);
        assert_eq!(
            default_log_file_path_from(Some(OsString::from("/custom/dapper.log"))),
            PathBuf::from("/custom/dapper.log")
        );
    }

    #[test]
    fn log_parent_dir_skips_empty_parents() {
        assert_eq!(log_parent_dir(Path::new("bare.log")), None);
        assert_eq!(log_parent_dir(Path::new("")), None);
        assert_eq!(log_parent_dir(Path::new("/")), None);
        assert_eq!(
            log_parent_dir(Path::new("logs/dapper.log")),
            Some(Path::new("logs"))
        );
        assert_eq!(
            log_parent_dir(Path::new("/tmp/dapper/dapper.log")),
            Some(Path::new("/tmp/dapper"))
        );
    }

    #[test]
    fn file_logging_layer_sets_and_tightens_private_permissions() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let base = std::env::temp_dir().join(format!("dapper-tracing-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let _cleanup = TempDirGuard(base.clone());
        let log_dir = base.join("logs");
        let log_file = log_dir.join("dapper.log");

        let _layer = file_logging_layer(&log_file).expect("layer creation should succeed");
        assert!(log_file.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::symlink_metadata(&log_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "newly created log dir must be mode 0700");

            let file_mode = std::fs::symlink_metadata(&log_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "log file must be created mode 0600");

            // Pre-existing regular file with loose permissions must be tightened to 0600.
            let loose_file = log_dir.join("loose.log");
            std::fs::write(&loose_file, "prior\n").unwrap();
            std::fs::set_permissions(&loose_file, std::fs::Permissions::from_mode(0o644)).unwrap();
            let _layer =
                file_logging_layer(&loose_file).expect("tightening owned log file should succeed");
            let tightened_mode = std::fs::symlink_metadata(&loose_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                tightened_mode, 0o600,
                "pre-existing log file must be tightened to mode 0600"
            );

            // Character devices such as /dev/null are not regular files and must stay usable.
            let _null_layer =
                file_logging_layer(Path::new("/dev/null")).expect("/dev/null should remain usable");

            // Symlinked log files must be refused without touching the target's mode or contents.
            let victim = log_dir.join("victim.txt");
            std::fs::write(&victim, "keep-me\n").unwrap();
            std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
            let symlink_log = log_dir.join("symlink.log");
            std::os::unix::fs::symlink(&victim, &symlink_log).unwrap();
            assert!(
                file_logging_layer(&symlink_log).is_err(),
                "symlinked log file must be refused"
            );
            let victim_mode = std::fs::symlink_metadata(&victim)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                victim_mode, 0o644,
                "symlink target mode must remain untouched"
            );
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me\n");

            // Symlinked log directories (both direct parent and ancestor components) must be refused.
            let link_dir = base.join("link-dir");
            std::os::unix::fs::symlink(&log_dir, &link_dir).unwrap();
            assert!(
                file_logging_layer(&link_dir.join("via-link.log")).is_err(),
                "symlinked log directory must be refused"
            );
            assert!(
                file_logging_layer(&link_dir.join("nested").join("via-ancestor-link.log")).is_err(),
                "symlinked ancestor directory must be refused before creating child dirs"
            );
            assert!(
                !log_dir.join("nested").exists(),
                "child directory must not be created through a symlinked ancestor"
            );

            // Hardlinked log files must be refused without touching the target.
            let hardlink_log = log_dir.join("hardlink.log");
            std::fs::hard_link(&victim, &hardlink_log).unwrap();
            assert!(
                file_logging_layer(&hardlink_log).is_err(),
                "hardlinked log file must be refused"
            );
            let victim_mode_after_hardlink = std::fs::symlink_metadata(&victim)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                victim_mode_after_hardlink, 0o644,
                "hardlink target mode must remain untouched"
            );
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me\n");

            // FIFOs must be refused without blocking, both with no reader and with an attached reader.
            let fifo_path = log_dir.join("planted.fifo");
            let c_path = std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `c_path` is a valid NUL-terminated path string.
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
            assert!(
                file_logging_layer(&fifo_path).is_err(),
                "readerless FIFO log path must be refused without blocking"
            );
            use std::os::unix::fs::OpenOptionsExt;
            let _fifo_reader = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo_path)
                .unwrap();
            assert!(
                file_logging_layer(&fifo_path).is_err(),
                "reader-attached FIFO log path must be refused by non-regular file check"
            );
        }
    }

    #[test]
    fn collapses_whitespace_and_control_characters() {
        assert_eq!(
            normalize_reason("  step past\n the retry\tloop  ").as_deref(),
            Some("step past the retry loop")
        );
        assert_eq!(
            normalize_reason("drop \u{1b}[31m esc").as_deref(),
            Some("drop [31m esc"),
            "an escape sequence must not reach the terminal verbatim"
        );
    }

    #[test]
    fn blank_input_yields_nothing() {
        for input in ["", "   ", "\n\t", "\u{1b}"] {
            assert_eq!(normalize_reason(input), None, "for {input:?}");
        }
    }

    #[test]
    fn overlong_input_is_capped_and_marked() {
        let capped = normalize_reason(&"x".repeat(500)).expect("a long reason survives");
        assert_eq!(
            capped.chars().count(),
            MAX_REASON_LEN,
            "the marker counts against the cap"
        );
        assert!(
            capped.ends_with(TRUNCATION_MARKER),
            "truncation must be visible"
        );
    }

    #[test]
    fn bidi_and_zero_width_formatters_are_stripped() {
        assert_eq!(
            normalize_reason("safe\u{202e}gnippops\u{200b}text\u{2060}joined\u{061c}mark")
                .as_deref(),
            Some("safegnippopstextjoinedmark"),
            "dropped, not replaced with a space, so the obfuscation does not survive"
        );
    }
}
