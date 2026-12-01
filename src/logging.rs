use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// `FormatTime` impl that renders timestamps in the local timezone.
///
/// The default `tracing_subscriber` timer emits UTC, which forces timezone
/// math every time a log file is read alongside wall-clock observations
/// ("I saw it break around 7am"). `jiff` is already a dependency (see
/// `commands/util.rs`), its `TimeZone::system()` reads the tzdb safely, and
/// it tracks DST transitions for a daemon that runs for weeks.
struct LocalTimer;

/// Write `ts` as `YYYY-MM-DDTHH:MM:SS.ffffff±HH:MM` in the local timezone.
/// Split out from the trait impl so it is directly testable.
fn write_local_timestamp(out: &mut impl std::fmt::Write, ts: jiff::Timestamp) -> std::fmt::Result {
    let zoned = ts.to_zoned_datetime(jiff::tz::TimeZone::system());
    write!(out, "{}", zoned.strftime("%Y-%m-%dT%H:%M:%S.%6f%:z"))
}

impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        write_local_timestamp(w, jiff::Timestamp::now())
    }
}

/// True while the interactive client owns the terminal -- raw-mode attach
/// (`RawModeGuard`) or tail's input-suppressed viewer (`SuppressInputGuard`).
/// Raw mode disables the kernel's LF->CRLF translation and the reconnect
/// status line parks the cursor mid-line, so untreated stderr log lines
/// staircase across the screen or splice into the spinner.
static TERMINAL_OWNED: AtomicBool = AtomicBool::new(false);

/// Record whether the interactive client currently owns the terminal.
/// Toggled by the client's terminal guards on enter/drop and around suspend.
pub fn set_terminal_owned(owned: bool) {
    TERMINAL_OWNED.store(owned, Ordering::Relaxed);
}

/// Rewrite one formatted log event for a terminal the client owns: erase the
/// current line first (the reconnect spinner may have parked the cursor
/// mid-line) and give every bare LF a CR so raw mode does not staircase the
/// output. LFs already preceded by a CR are left alone.
fn owned_terminal_transform(buf: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len() + 8);
    out.extend_from_slice(b"\r\x1b[K");
    let mut prev = 0u8;
    for &b in buf {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    out
}

/// Write one formatted event to `out`, applying `owned_terminal_transform`
/// while the client owns the terminal. Split from [`TerminalAwareStderr`] so
/// the routing decision is testable against an in-memory writer.
fn write_event(out: &mut impl std::io::Write, buf: &[u8], owned: bool) -> std::io::Result<usize> {
    if owned {
        out.write_all(&owned_terminal_transform(buf))?;
        Ok(buf.len())
    } else {
        out.write(buf)
    }
}

/// Stderr writer for client commands: passes bytes through untouched until
/// the client takes terminal ownership, then repaints defensively via
/// [`owned_terminal_transform`]. `transform` is latched at init to "stderr is
/// a terminal" -- a redirected stderr keeps clean `\n`-terminated lines.
struct TerminalAwareStderr {
    transform: bool,
}

impl std::io::Write for TerminalAwareStderr {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let owned = self.transform && TERMINAL_OWNED.load(Ordering::Relaxed);
        write_event(&mut std::io::stderr().lock(), buf, owned)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}

type ReloadFn = Box<dyn Fn(&str) + Send + Sync>;

/// Type-erased handle for reloading the tracing filter at runtime.
/// Stored in a global so the daemon's SIGUSR1 handler can cycle log levels.
static LOG_RELOAD: OnceLock<ReloadFn> = OnceLock::new();

/// Current log level index (0=info, 1=debug, 2=trace). Daemon cycles
/// through these on SIGUSR1.
static LOG_LEVEL_INDEX: AtomicU8 = AtomicU8::new(0);

/// Set when `RUST_LOG` drove the filter -- SIGUSR1 cycling is then disabled
/// (it would discard the user's filter) and the level name reports `RUST_LOG`.
static RUST_LOG_ACTIVE: AtomicBool = AtomicBool::new(false);

const LOG_LEVELS: [&str; 3] = ["gritty=info", "gritty=debug", "gritty=trace"];

/// Cycle to the next log level. Called from the daemon's SIGUSR1 handler.
pub fn cycle_log_level() {
    // Load-then-store is not atomic. That is sound because the daemon's signal
    // loop is the only caller. `AtomicU8::update` would be atomic, but it needs
    // Rust 1.95, which is above the MSRV.
    let next_level_idx = (LOG_LEVEL_INDEX.load(Ordering::Relaxed) + 1) % LOG_LEVELS.len() as u8;
    LOG_LEVEL_INDEX.store(next_level_idx, Ordering::Relaxed);
    if let Some(reload) = LOG_RELOAD.get() {
        reload(LOG_LEVELS[next_level_idx as usize]);
    }
}

/// Return the human-readable name of the current log level.
pub fn current_log_level_name() -> &'static str {
    if RUST_LOG_ACTIVE.load(Ordering::Relaxed) {
        return "RUST_LOG";
    }
    let idx = LOG_LEVEL_INDEX.load(Ordering::Relaxed) as usize;
    match LOG_LEVELS.get(idx) {
        Some(s) => s.strip_prefix("gritty=").unwrap_or(s),
        None => "unknown",
    }
}

/// Writer that can be told to reopen its underlying file (for log rotation).
/// The daemon's SIGUSR2 handler sets the reopen flag; the next write reopens.
pub struct ReopenableWriter {
    path: PathBuf,
    file: Mutex<std::fs::File>,
    reopen: AtomicBool,
}

impl ReopenableWriter {
    fn new(path: PathBuf, file: std::fs::File) -> Self {
        Self { path, file: Mutex::new(file), reopen: AtomicBool::new(false) }
    }

    fn request_reopen(&self) {
        self.reopen.store(true, Ordering::Relaxed);
    }
}

impl std::io::Write for &ReopenableWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut file = self.file.lock().unwrap();
        // Retire the reopen request only once the new file is in hand. Clearing
        // it first would strand us on the old fd forever whenever the open
        // fails -- and the open failing (socket dir wiped out from under us) is
        // precisely the case the daemon's self-heal path exists to survive.
        // Leaving the request pending makes the next write retry.
        if self.reopen.load(Ordering::Relaxed)
            && let Ok(new_file) = open_log_file(&self.path)
        {
            *file = new_file;
            self.reopen.store(false, Ordering::Relaxed);
        }
        file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.lock().unwrap().flush()
    }
}

/// Global writer so the SIGUSR2 handler can trigger a reopen.
static LOG_WRITER: OnceLock<Arc<ReopenableWriter>> = OnceLock::new();

/// Reopen the daemon log file. Called from the daemon's SIGUSR2 handler.
pub fn reopen_log_file() {
    if let Some(w) = LOG_WRITER.get() {
        w.request_reopen();
    }
}

fn open_log_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path)
}

/// Resolve the requested log file into an open handle, or a warning the
/// caller must surface before falling back to stderr. A failed open must
/// never silently reroute telemetry -- that writer swap once took a
/// multi-machine forensic session to spot.
fn resolve_log_destination(
    log_path: Option<&Path>,
) -> (Option<(PathBuf, std::fs::File)>, Option<String>) {
    let Some(path) = log_path else {
        return (None, None);
    };
    match open_log_file(path) {
        Ok(file) => (Some((path.to_path_buf(), file)), None),
        Err(e) => {
            (None, Some(format!("cannot open log file {}: {e}; logging to stderr", path.display())))
        }
    }
}

/// Pick the default filter spec. `None` means "defer to RUST_LOG".
///
/// Log files keep `info` -- they are forensics, and entries like the
/// invocation audit line are cheap there. On stderr the caller chooses
/// `stderr_default`: interactive client commands pass `gritty=warn` so
/// routine telemetry stays out of the terminal, while `server -f` /
/// `tunnel-create -f` pass `gritty=info` because foreground mode exists
/// to watch the process.
fn choose_filter_spec(
    rust_log_set: bool,
    verbose: bool,
    to_file: bool,
    stderr_default: &'static str,
) -> Option<&'static str> {
    if rust_log_set {
        return None; // RUST_LOG takes priority, no cycling
    }
    if verbose {
        return Some("gritty=debug");
    }
    Some(if to_file { "gritty=info" } else { stderr_default })
}

/// Initialize the tracing subscriber.
///
/// When `log_path` is `Some`, logs to a file with reload support (SIGUSR1
/// cycles the level, SIGUSR2 reopens the file). Otherwise logs to stderr
/// with `stderr_default` as the filter (see `choose_filter_spec`).
pub fn init_tracing(verbose: bool, log_path: Option<&Path>, stderr_default: &'static str) {
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let rust_log_set = std::env::var("RUST_LOG").is_ok();
    RUST_LOG_ACTIVE.store(rust_log_set, Ordering::Relaxed);
    if !rust_log_set && verbose {
        LOG_LEVEL_INDEX.store(1, Ordering::Relaxed);
    }
    // Resolve the destination BEFORE choosing the filter: a failed open falls
    // back to stderr and must take the (quieter) stderr filter with it, not
    // drag the file's `info` default onto an interactive terminal.
    let (destination, open_failure) = resolve_log_destination(log_path);
    if let Some(msg) = &open_failure {
        crate::ui::warn(msg);
    }
    let filter_spec =
        choose_filter_spec(rust_log_set, verbose, destination.is_some(), stderr_default);

    let filter = match filter_spec {
        Some(spec) => EnvFilter::new(spec),
        None => EnvFilter::from_default_env(),
    };

    match destination {
        Some((path, file)) => {
            let writer = Arc::new(ReopenableWriter::new(path, file));
            let _ = LOG_WRITER.set(writer.clone());

            let (filter_layer, reload_handle) = tracing_subscriber::reload::Layer::new(filter);
            // Only wire SIGUSR1 level-cycling when RUST_LOG is unset: otherwise
            // the first `kill -USR1` would reload a plain `gritty=debug` filter
            // and silently discard the user's RUST_LOG spec (often a verbosity
            // downgrade from trace, plus loss of per-module filters).
            if !rust_log_set {
                let _ = LOG_RELOAD.set(Box::new(move |spec: &str| {
                    let _ = reload_handle.reload(EnvFilter::new(spec));
                }));
            }

            tracing_subscriber::registry()
                .with(filter_layer)
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_writer(writer)
                        .with_ansi(false)
                        .with_timer(LocalTimer)
                        .with_line_number(true)
                        .with_file(true)
                        .with_target(true),
                )
                .init();
        }
        None => {
            // The file layer above hardcodes `with_ansi(false)`; stderr needs the
            // same courtesy whenever it is not a terminal, or `server -f 2>log`
            // and `RUST_LOG=debug gritty ls 2>log` bake color escapes into the log.
            let stderr_is_terminal = std::io::stderr().is_terminal();
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(move || TerminalAwareStderr { transform: stderr_is_terminal })
                .with_ansi(stderr_is_terminal)
                .with_timer(LocalTimer)
                .init();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_log_overrides_everything() {
        assert_eq!(choose_filter_spec(true, true, true, "gritty=warn"), None);
        assert_eq!(choose_filter_spec(true, false, false, "gritty=warn"), None);
    }

    #[test]
    fn verbose_beats_defaults() {
        assert_eq!(choose_filter_spec(false, true, true, "gritty=warn"), Some("gritty=debug"));
        assert_eq!(choose_filter_spec(false, true, false, "gritty=warn"), Some("gritty=debug"));
    }

    #[test]
    fn file_logging_defaults_to_info_regardless_of_stderr_default() {
        assert_eq!(choose_filter_spec(false, false, true, "gritty=warn"), Some("gritty=info"));
    }

    #[test]
    fn stderr_uses_caller_default() {
        assert_eq!(choose_filter_spec(false, false, false, "gritty=warn"), Some("gritty=warn"));
        assert_eq!(choose_filter_spec(false, false, false, "gritty=info"), Some("gritty=info"));
    }

    #[test]
    fn local_timestamp_has_rfc3339_shape_and_offset() {
        let mut s = String::new();
        // 2024-03-10T12:34:56.789000Z
        let ts = jiff::Timestamp::new(1_710_074_096, 789_000_000).unwrap();
        write_local_timestamp(&mut s, ts).unwrap();
        // YYYY-MM-DDTHH:MM:SS.ffffff±HH:MM -- exact wall-clock values depend on
        // the host TZ, so assert shape, not content.
        assert_eq!(s.len(), "2024-03-10T05:34:56.789000-07:00".len(), "{s}");
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[10..11], "T");
        assert_eq!(&s[19..20], ".");
        assert_eq!(&s[20..26], "789000");
        assert!(matches!(&s[26..27], "+" | "-"), "expected offset sign in {s}");
        assert_eq!(&s[29..30], ":");
    }

    /// Build a writer over `path` and return it plus a handle usable as `Write`.
    fn writer_at(path: &Path) -> ReopenableWriter {
        ReopenableWriter::new(path.to_path_buf(), open_log_file(path).expect("open"))
    }

    #[test]
    fn reopen_recreates_an_unlinked_log_file() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        let w = writer_at(&path);

        (&w).write_all(b"before\n").unwrap();
        std::fs::remove_file(&path).unwrap(); // logrotate / dir wipe

        w.request_reopen();
        (&w).write_all(b"after\n").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
        assert!(!w.reopen.load(Ordering::Relaxed), "flag should clear on success");
    }

    #[test]
    fn failed_reopen_stays_pending_and_retries_on_the_next_write() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("gritty");
        std::fs::create_dir(&sub).unwrap();
        let path = sub.join("daemon.log");
        let w = writer_at(&path);
        (&w).write_all(b"before\n").unwrap();

        // The whole socket dir vanishes: the reopen cannot succeed yet.
        std::fs::remove_dir_all(&sub).unwrap();
        w.request_reopen();
        (&w).write_all(b"stranded\n").unwrap();
        assert!(w.reopen.load(Ordering::Relaxed), "failed reopen must stay pending");

        // The daemon's self-heal recreates the dir; the next write must land in
        // a file that has a name again.
        std::fs::create_dir(&sub).unwrap();
        (&w).write_all(b"recovered\n").unwrap();

        assert!(!w.reopen.load(Ordering::Relaxed), "flag should clear once open succeeds");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "recovered\n");
    }

    #[test]
    fn writes_without_a_reopen_request_append_to_the_same_file() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        let w = writer_at(&path);
        (&w).write_all(b"a\n").unwrap();
        (&w).write_all(b"b\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb\n");
    }

    #[test]
    fn resolve_log_destination_no_path_means_stderr_with_no_warning() {
        let (dest, warning) = resolve_log_destination(None);
        assert!(dest.is_none());
        assert!(warning.is_none());
    }

    #[test]
    fn resolve_log_destination_opens_the_requested_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.log");
        let (dest, warning) = resolve_log_destination(Some(&path));
        let (opened_path, _file) = dest.expect("openable path should resolve to a file");
        assert_eq!(opened_path, path);
        assert!(warning.is_none());
        assert!(path.exists(), "open must create the file");
    }

    #[test]
    fn resolve_log_destination_surfaces_a_failed_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-such-dir").join("client.log");
        let (dest, warning) = resolve_log_destination(Some(&path));
        assert!(dest.is_none(), "unopenable path must fall back to stderr");
        let warning = warning.expect("fallback must not be silent");
        assert!(
            warning.contains(path.to_str().unwrap()),
            "warning should name the path: {warning}"
        );
        assert!(warning.contains("stderr"), "warning should say where logs go now: {warning}");
    }

    #[test]
    fn owned_transform_gives_bare_lf_a_cr_and_erases_the_line_first() {
        let out = owned_terminal_transform(b"INFO link down\n");
        assert_eq!(out, b"\r\x1b[KINFO link down\r\n");
    }

    #[test]
    fn owned_transform_leaves_existing_crlf_alone() {
        let out = owned_terminal_transform(b"a\r\nb\n");
        assert_eq!(out, b"\r\x1b[Ka\r\nb\r\n");
    }

    #[test]
    fn owned_transform_converts_every_bare_lf_in_a_multiline_event() {
        let out = owned_terminal_transform(b"line1\nline2\n");
        assert_eq!(out, b"\r\x1b[Kline1\r\nline2\r\n");
    }

    #[test]
    fn write_event_passes_through_when_terminal_not_owned() {
        let mut sink = Vec::new();
        let n = write_event(&mut sink, b"plain\n", false).unwrap();
        assert_eq!(n, 6);
        assert_eq!(sink, b"plain\n");
    }

    #[test]
    fn write_event_transforms_but_reports_original_length_when_owned() {
        let mut sink = Vec::new();
        let n = write_event(&mut sink, b"spun\n", true).unwrap();
        // Claim the caller's bytes consumed, not the expanded count, so
        // write_all in the fmt layer never re-sends a partial suffix.
        assert_eq!(n, 5);
        assert_eq!(sink, b"\r\x1b[Kspun\r\n");
    }

    #[test]
    fn terminal_owned_flag_round_trips() {
        assert!(!TERMINAL_OWNED.load(Ordering::Relaxed));
        set_terminal_owned(true);
        assert!(TERMINAL_OWNED.load(Ordering::Relaxed));
        set_terminal_owned(false);
        assert!(!TERMINAL_OWNED.load(Ordering::Relaxed));
    }

    #[test]
    fn cycle_log_level_wraps_from_trace_back_to_info() {
        assert_eq!(current_log_level_name(), "info");
        cycle_log_level();
        assert_eq!(current_log_level_name(), "debug");
        cycle_log_level();
        assert_eq!(current_log_level_name(), "trace");
        cycle_log_level();
        assert_eq!(current_log_level_name(), "info");
    }

    #[test]
    fn local_timestamp_microsecond_padding() {
        let mut s = String::new();
        write_local_timestamp(&mut s, jiff::Timestamp::new(0, 1_000).unwrap()).unwrap();
        assert!(s.contains(".000001"), "micros not zero-padded: {s}");
    }
}
