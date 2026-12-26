use crate::ui;
use anyhow::{Context, bail};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tracing::{Instrument, debug, info, warn};

// ---------------------------------------------------------------------------
// Destination parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Destination {
    user: Option<String>,
    host: String,
    port: Option<u16>,
}

impl Destination {
    fn parse(s: &str) -> anyhow::Result<Self> {
        if s.is_empty() {
            bail!("empty destination");
        }
        // ssh gets the destination after its options with no `--`, so a
        // leading dash would be parsed as an option (`-oProxyCommand=...`).
        if s.starts_with('-') {
            bail!("destination must not start with '-': {s}");
        }

        let (user, remainder) = if let Some(at) = s.find('@') {
            let u = &s[..at];
            if u.is_empty() {
                bail!("empty user in destination: {s}");
            }
            (Some(u.to_string()), &s[at + 1..])
        } else {
            (None, s)
        };

        // Handle bracketed IPv6: [::1] or [::1]:port
        let (host, port) = if remainder.starts_with('[') {
            if let Some(bracket) = remainder.find(']') {
                let h = &remainder[1..bracket];
                let after = &remainder[bracket + 1..];
                let p = if let Some(rest) = after.strip_prefix(':') {
                    Some(
                        rest.parse::<u16>()
                            .with_context(|| format!("invalid port in destination: {s}"))?,
                    )
                } else if after.is_empty() {
                    None
                } else {
                    bail!("unexpected characters after bracketed host: {s}");
                };
                (h.to_string(), p)
            } else {
                bail!("unclosed bracket in destination: {s}");
            }
        } else if remainder.matches(':').count() > 1 {
            // Multiple colons without brackets -- bare IPv6 address (no port)
            (remainder.to_string(), None)
        } else if let Some(colon) = remainder.rfind(':') {
            let h = &remainder[..colon];
            match remainder[colon + 1..].parse::<u16>() {
                Ok(p) => (h.to_string(), Some(p)),
                Err(_) => (remainder.to_string(), None),
            }
        } else {
            (remainder.to_string(), None)
        };

        if host.is_empty() {
            bail!("empty host in destination: {s}");
        }

        Ok(Self { user, host, port })
    }

    /// Build the SSH destination string (`user@host` or just `host`).
    fn ssh_dest(&self) -> String {
        match &self.user {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        }
    }

    /// Common SSH args for port, if set.
    fn port_args(&self) -> Vec<String> {
        match self.port {
            Some(p) => vec!["-p".to_string(), p.to_string()],
            None => vec![],
        }
    }
}

/// Reject connection names that could cause path traversal or corruption.
fn validate_connection_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() {
        bail!("connection name must not be empty");
    }
    if name.contains('/') || name.contains('\0') || name.contains("..") {
        bail!("invalid connection name: {name:?}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// SSH helpers
// ---------------------------------------------------------------------------

/// Tunnel-specific SSH `-o` options (keepalive, cleanup, failure behavior).
const TUNNEL_SSH_OPTS: &[&str] = &[
    "ServerAliveInterval=3",
    "ServerAliveCountMax=2",
    "StreamLocalBindUnlink=yes",
    "ExitOnForwardFailure=yes",
    // Prevent user config from leaking forwarding into the tunnel
    // (gritty handles agent forwarding separately).
    "ForwardAgent=no",
    "ForwardX11=no",
];

/// PATH prefix prepended to remote commands so gritty is discoverable
/// in non-interactive SSH shells.
const REMOTE_PATH_PREFIX: &str = "$HOME/bin:$HOME/.local/bin:$HOME/.cargo/bin:$HOME/.nix-profile/bin:/usr/local/bin:/opt/homebrew/bin:/snap/bin:$PATH";

/// Build the common SSH args that precede the destination in every invocation:
/// port, user-supplied options, ConnectTimeout, and BatchMode (background only).
/// `connect_timeout == 0` means "don't pass ConnectTimeout" (defer to ssh_config).
fn base_ssh_args(
    dest: &Destination,
    extra_ssh_opts: &[String],
    foreground: bool,
    connect_timeout: u64,
) -> Vec<String> {
    let mut args = Vec::new();
    args.extend(dest.port_args());
    for opt in extra_ssh_opts {
        args.push("-o".into());
        args.push(opt.clone());
    }
    if connect_timeout > 0 {
        args.push("-o".into());
        args.push(format!("ConnectTimeout={connect_timeout}"));
    }
    if !foreground {
        args.push("-o".into());
        args.push("BatchMode=yes".into());
    }
    args
}

/// Build the SSH command for remote execution (without stdio config).
fn remote_exec_command(
    dest: &Destination,
    remote_cmd: &str,
    extra_ssh_opts: &[String],
    foreground: bool,
    connect_timeout: u64,
) -> Command {
    let mut preamble = if let Ok(dir) = std::env::var("GRITTY_BIN_DIR") {
        format!("PATH=\"{dir}:{REMOTE_PATH_PREFIX}\"")
    } else {
        format!("PATH=\"{REMOTE_PATH_PREFIX}\"")
    };
    if let Ok(dir) = std::env::var("GRITTY_SOCKET_DIR") {
        preamble.push_str(&format!("; export GRITTY_SOCKET_DIR=\"{dir}\""));
    }
    let wrapped_cmd = format!("{preamble}; {remote_cmd}");
    let mut cmd = Command::new("ssh");
    cmd.args(base_ssh_args(dest, extra_ssh_opts, foreground, connect_timeout));
    // Bound post-connect hangs for remote_exec: the ConnectTimeout in
    // base_ssh_args only covers TCP/auth handshake. Without ServerAlive*
    // a remote that wedges after login blocks indefinitely.
    for opt in ["ServerAliveInterval=3", "ServerAliveCountMax=2"] {
        cmd.arg("-o");
        cmd.arg(opt);
    }
    cmd.arg(dest.ssh_dest());
    cmd.arg(&wrapped_cmd);
    // Kill the spawned ssh if this future is dropped (timeout / cancellation).
    cmd.kill_on_drop(true);
    cmd
}

/// `remote_exec` could not find `gritty` on the remote's non-interactive
/// PATH. Typed so `bootstrap` can tell it apart from ssh failing.
#[derive(Debug)]
struct RemoteGrittyMissing {
    ssh_dest: String,
}

impl std::fmt::Display for RemoteGrittyMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "gritty not found on remote host\n  \
             quick install:  gritty bootstrap {}\n  \
             manual install: ssh {} 'cargo install gritty-cli'",
            self.ssh_dest, self.ssh_dest
        )
    }
}

impl std::error::Error for RemoteGrittyMissing {}

/// Why an ssh invocation failed, as far as its stderr tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SshFailure {
    /// ssh never reached the host, so no login was attempted and a quick
    /// retry cannot count as a failed login.
    Unreachable,
    /// Anything else, including a refused login.
    Other,
}

/// Classifies ssh's stderr. Example inputs that are `Unreachable`:
/// `ssh: connect to host devbox port 22: Network is unreachable`
/// `ssh: Could not resolve hostname devbox: Name or service not known`
fn classify_ssh_stderr(stderr: &str) -> SshFailure {
    // Every line is checked, because with a ProxyJump the jump's own ssh
    // prints the reason and the outer ssh then adds "Connection closed by ...".
    let is_unreachable = stderr.lines().any(|line| {
        line.starts_with("ssh: connect to host ")
            || line.starts_with("ssh: Could not resolve hostname ")
    });
    if is_unreachable { SshFailure::Unreachable } else { SshFailure::Other }
}

/// A failed [`remote_exec`], typed so that the respawn loop can tell why.
#[derive(Debug)]
struct RemoteExecError {
    failure: SshFailure,
    message: String,
}

impl std::fmt::Display for RemoteExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RemoteExecError {}

/// Run a command on the remote host via SSH, returning stdout.
///
/// Stderr is always piped so we can include SSH errors in our error messages.
/// SSH interactive prompts use `/dev/tty` directly, not stderr.
/// In background mode, `BatchMode=yes` is set so SSH fails fast instead of hanging.
async fn remote_exec(
    dest: &Destination,
    remote_cmd: &str,
    extra_ssh_opts: &[String],
    foreground: bool,
    connect_timeout: u64,
) -> anyhow::Result<String> {
    debug!("ssh {}: {remote_cmd}", dest.ssh_dest());

    let mut cmd =
        remote_exec_command(dest, remote_cmd, extra_ssh_opts, foreground, connect_timeout);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.stdin(Stdio::null());

    // Wall-clock ceiling on the entire ssh invocation. ServerAlive* bounds
    // post-connect TCP hangs, but we still want an upper bound on e.g. a
    // stuck shell profile or a fuse-stalled remote filesystem.
    let output = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "ssh command timed out after 60s\n  to diagnose: {}",
                format_ssh_diag(dest, extra_ssh_opts, foreground, connect_timeout)
            )
        })?
        .context("failed to run ssh")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        debug!("ssh failed (status {}): {stderr}", output.status);
        // bash: "gritty: command not found"; zsh: "command not found: gritty";
        // dash: "gritty: not found"; a stale symlink: "No such file".
        if stderr.contains("not found") || stderr.contains("No such file") {
            return Err(RemoteGrittyMissing { ssh_dest: dest.ssh_dest() }.into());
        }
        let diag = format_ssh_diag(dest, extra_ssh_opts, foreground, connect_timeout);
        if stderr.is_empty() {
            // ExitStatus renders as `exit status: N` / `signal: N (SIGX)`.
            bail!("ssh command failed ({})\n  to diagnose: {diag}", output.status);
        }
        let failure = classify_ssh_stderr(stderr);
        let message = format!("ssh command failed: {stderr}\n  to diagnose: {diag}");
        return Err(RemoteExecError { failure, message }.into());
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    debug!("ssh output: {stdout}");
    Ok(stdout)
}

/// Format a diagnostic SSH command for display in error messages.
/// Mirrors `base_ssh_args` so the suggestion matches what was actually run.
fn format_ssh_diag(
    dest: &Destination,
    extra_ssh_opts: &[String],
    foreground: bool,
    connect_timeout: u64,
) -> String {
    let mut parts = vec!["ssh".to_string()];
    for arg in base_ssh_args(dest, extra_ssh_opts, foreground, connect_timeout) {
        parts.push(shell_quote(&arg));
    }
    parts.push(dest.ssh_dest());
    parts.join(" ")
}

/// Shell-quote a string if it contains characters that need quoting.
/// Used only for display (--dry-run output), never for command execution.
fn shell_quote(s: &str) -> String {
    shlex::try_quote(s).map(|c| c.into_owned()).unwrap_or_else(|_| s.to_string())
}

/// Format a tokio Command as a shell string for display.
fn format_command(cmd: &Command) -> String {
    let std_cmd = cmd.as_std();
    let prog = std_cmd.get_program().to_string_lossy();
    let args: Vec<_> = std_cmd.get_args().map(|a| shell_quote(&a.to_string_lossy())).collect();
    if args.is_empty() { prog.to_string() } else { format!("{prog} {}", args.join(" ")) }
}

/// Build the SSH tunnel command with hardened options.
///
/// Stderr is always piped so we can capture SSH errors on failure.
/// (SSH interactive prompts use `/dev/tty` directly, not stderr.)
fn tunnel_command(
    dest: &Destination,
    local_sock: &Path,
    remote_sock: &str,
    extra_ssh_opts: &[String],
    foreground: bool,
    isolate_control_path: bool,
    connect_timeout: u64,
) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(base_ssh_args(dest, extra_ssh_opts, foreground, connect_timeout));
    for opt in TUNNEL_SSH_OPTS {
        cmd.arg("-o").arg(opt);
    }
    if isolate_control_path {
        cmd.arg("-o").arg("ControlPath=none");
    }
    cmd.arg("-T");
    let forward = format!("{}:{}", local_sock.display(), remote_sock);
    cmd.arg("-L").arg(forward);
    if isolate_control_path {
        // Standalone ssh: -N blocks until the connection closes and spawns no
        // remote process -- so a half-open TCP (ServerAliveInterval kills the
        // local side; remote sshd waits ~2h for TCP keepalive) leaks nothing
        // user-visible on the remote.
        cmd.arg("-N");
    }
    cmd.arg(dest.ssh_dest());
    if !isolate_control_path {
        // Mux client: -N exits 0 immediately after the master accepts the
        // forward, so the supervisor can't track the forward's lifetime. A
        // blocking remote command keeps a session channel open so the child's
        // lifetime tracks the forward. This can leak `sleep` processes on the
        // remote across half-open drops -- documented opt-in footgun.
        cmd.arg("exec sleep 2147483647");
    }
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::piped());
    cmd.stdin(Stdio::null());
    cmd
}

/// Spawn the SSH tunnel, returning the child process and its stderr drain.
///
/// Stderr is drained here (not in the monitor) so that forward-setup errors
/// like `mux_client_forward: forwarding request failed` surface in `.out`
/// while `wait_for_socket` is still polling -- otherwise they sit unread in
/// the pipe and are dropped when the wait times out.
async fn spawn_tunnel(
    dest: &Destination,
    local_sock: &Path,
    remote_sock: &str,
    extra_ssh_opts: &[String],
    foreground: bool,
    isolate_control_path: bool,
    connect_timeout: u64,
) -> anyhow::Result<(Child, StderrDrain)> {
    // Last line of defense: a non-absolute remote path spliced into the -L
    // spec makes ssh exit instantly with "Bad local forwarding specification",
    // which the monitor classifies as transient and respawns forever. Refuse
    // here with a message that names the real problem instead.
    if !remote_sock.starts_with('/') {
        bail!("invalid remote socket path {remote_sock:?}; refusing to build ssh -L forward");
    }
    // Clear any stale socket so SSH's bind() doesn't hit EADDRINUSE. With the
    // default isolate_control_path=true this is sufficient; when a user opts
    // back into ControlMaster mux, a master that still holds this forward will
    // keep its listener on the now-deleted inode -- that's the opt-in footgun.
    let _ = std::fs::remove_file(local_sock);
    let mut cmd = tunnel_command(
        dest,
        local_sock,
        remote_sock,
        extra_ssh_opts,
        foreground,
        isolate_control_path,
        connect_timeout,
    );
    cmd.kill_on_drop(true);
    info!("spawning ssh tunnel: {}", format_command(&cmd));
    let mut child = cmd.spawn().context("failed to spawn ssh tunnel")?;
    info!("ssh tunnel pid: {:?}", child.id());
    let stderr_drain = drain_stderr(&mut child);
    Ok((child, stderr_drain))
}

/// How long to wait for the tunnel socket to appear, given the ssh
/// ConnectTimeout. Leaves headroom for ProxyCommand startup and forward setup.
fn socket_wait_deadline(connect_timeout: u64) -> Duration {
    Duration::from_secs(if connect_timeout == 0 { 60 } else { connect_timeout.max(5) + 10 })
}

/// Poll until the local socket is connectable (200ms interval).
///
/// On timeout, the last `connect()` error is included so callers can tell
/// NotFound (ssh never bound the -L listener) from ConnectionRefused
/// (socket exists, nothing listening) from InvalidInput (path too long).
async fn wait_for_socket(path: &Path, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut last_kind = None;
    loop {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => return Ok(()),
            Err(e) => {
                if last_kind != Some(e.kind()) {
                    info!("waiting for tunnel socket {}: {}: {e}", path.display(), e.kind());
                    last_kind = Some(e.kind());
                }
                if Instant::now() >= deadline {
                    bail!(
                        "timed out after {}s waiting for SSH tunnel socket at {} ({}: {e})",
                        timeout.as_secs(),
                        path.display(),
                        e.kind(),
                    );
                }
            }
        }
        tokio::time::sleep(SOCKET_BIND_POLL).await;
    }
}

/// Drain a child's piped stderr in the background so it can never fill the
/// kernel pipe buffer and wedge SSH. Output goes to our own stderr, which in
/// daemonized mode is the tunnel's `.out` file. The task ends when ssh closes
/// its stderr and returns why ssh failed.
fn drain_stderr(child: &mut Child) -> StderrDrain {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let stderr = child.stderr.take();
    tokio::spawn(async move {
        let Some(mut stderr) = stderr else { return SshFailure::Other };
        // ssh reports a failed connect before anything else, so the start of
        // its output is enough to classify it.
        let mut output_start = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(len) = stderr.read(&mut chunk).await
            && len > 0
        {
            if output_start.len() < chunk.len() {
                output_start.extend_from_slice(&chunk[..len]);
            }
            let _ = tokio::io::stderr().write_all(&chunk[..len]).await;
        }
        classify_ssh_stderr(&String::from_utf8_lossy(&output_start))
    })
}

type StderrDrain = tokio::task::JoinHandle<SshFailure>;

// ---------------------------------------------------------------------------
// Tunnel monitor timing constants and pure helpers
// ---------------------------------------------------------------------------

/// Minimum backoff between respawn attempts; also the initial value.
const MIN_RESPAWN_BACKOFF: Duration = Duration::from_secs(1);
/// Maximum backoff between respawn attempts.
const MAX_RESPAWN_BACKOFF: Duration = Duration::from_secs(60);
/// A child that lived at least this long before dying is considered a
/// healthy cycle; the next respawn uses `MIN_RESPAWN_BACKOFF`.
const HEALTHY_CHILD_THRESHOLD: Duration = Duration::from_secs(30);
/// App-layer tunnel liveness probe cadence. SSH's ServerAliveInterval
/// covers TCP-level liveness, but can't detect a remote gritty daemon
/// that died while ssh stayed up (OOM, crash, manual kill).
const PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// Consecutive *app-layer* probe failures before we kill ssh to force a
/// respawn -- a single failure can be a slow remote. A missing socket file
/// is not an app-layer failure; see [`respawn_now`].
const PROBE_FAILURES_BEFORE_RESPAWN: u32 = 2;

/// Should this probe tick kill ssh so it respawns? Two triggers:
///
/// * the local `-L` socket *file* is gone (external `rm`, a `/tmp` sweeper,
///   a wiped dir) -- ssh is still listening on an unlinked inode nobody can
///   reach, and no amount of waiting changes that, so this is definitive on
///   the first tick rather than a strike (with 30s ticks and two strikes it
///   used to take up to a minute);
/// * otherwise, `PROBE_FAILURES_BEFORE_RESPAWN` consecutive failed probes,
///   which is the ambiguous "remote daemon may be dead" signal.
fn respawn_now(socket_file_exists: bool, consecutive_failures: u32) -> bool {
    !socket_file_exists || consecutive_failures >= PROBE_FAILURES_BEFORE_RESPAWN
}
/// Debounce window for the net-change-triggered probe. macOS
/// `nw_path_monitor` fires a burst of events (~100-200ms apart) during wifi
/// renegotiation; probing on the first one races the outage itself and
/// kills an SSH whose TCP would have survived a sub-second blip. Waiting
/// for the burst to settle lets the probe test the post-transition state.
const NET_PROBE_DEBOUNCE: Duration = Duration::from_millis(500);
/// How often to check whether an ssh has bound its `-L` socket.
const SOCKET_BIND_POLL: Duration = Duration::from_millis(200);
/// If wall-clock time advanced this much more than monotonic time across a
/// backoff sleep, the process was suspended (lid close / Power Nap). Used to
/// reset the respawn backoff for one immediate attempt on wake, since the
/// Unsatisfied->Satisfied edge detector can't observe the Unsatisfied that
/// happened while the process was frozen. 5s is well above NTP slew/step
/// noise and well below any real suspend.
const SUSPEND_JUMP_THRESHOLD: Duration = Duration::from_secs(5);
/// How often to sample for a suspend jump during backoff. Instant-based, so
/// after a suspend this fires ~2s (monotonic) after wake.
const SUSPEND_POLL: Duration = Duration::from_secs(2);
/// How long after a sign that the network may be back (a wake, a recovered
/// path, a kick) an unreachable host is retried quickly. Wifi and DNS often
/// need a few seconds more than the first attempt gives them.
const NETWORK_RETRY_WINDOW: Duration = Duration::from_secs(30);
/// Wait between those quick retries.
const NETWORK_RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// How long to wait for a dead ssh's stderr to reach EOF. A ProxyCommand that
/// outlives ssh can hold the pipe open.
const STDERR_EOF_TIMEOUT: Duration = Duration::from_millis(500);
/// If the tunnel last passed an app-layer probe within this window, skip
/// `ensure_remote_ready` on respawn -- the remote daemon was just seen
/// alive, so the ~2s SSH-exec round-trip to re-verify it is pure latency
/// on a transient network blip. Beyond this window, re-verify (covers
/// remote reboot / daemon upgrade).
const SKIP_ENSURE_REMOTE_THRESHOLD: Duration = Duration::from_secs(60);

/// Classification of an ssh child's exit status. The monitor retries on
/// `Transient` and gives up on `NonTransient`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitClass {
    Transient,
    NonTransient,
}

/// Map an ssh exit status to our retry policy.
///
/// Transient (retry):
/// - `None` (code): locally signal-killed; typically our own
///   `child.kill()` after a probe failure.
/// - `Some(255)`: ssh's own connection-error exit.
/// - `Some(128..=159)`: remote-side signal death (reboot, OOM,
///   SIGTERM during remote shutdown) -- ssh reports these as
///   `128 + signum`.
///
/// Non-transient (give up):
/// - Any other exit code (auth failure, config error, etc.).
fn classify_exit(status: std::process::ExitStatus) -> ExitClass {
    match status.code() {
        None => ExitClass::Transient,
        Some(255) => ExitClass::Transient,
        Some(c) if (128..=159).contains(&c) => ExitClass::Transient,
        Some(_) => ExitClass::NonTransient,
    }
}

/// How long to wait before the next respawn, given the previous backoff and
/// the just-exited child's uptime.
///
/// If the prior child lived at least `HEALTHY_CHILD_THRESHOLD` the cycle is
/// considered healthy and the sleep resets to `MIN_RESPAWN_BACKOFF` -- so a
/// tunnel that stabilized for 30s+ gets an aggressive 1s retry on its first
/// death. Otherwise the already-climbing previous backoff is reused. The
/// progression is advanced separately via [`double_backoff`] after the wait
/// (the wait can shorten `sleep`, e.g. on a network-recovery wake).
fn respawn_sleep(prev: Duration, prior_uptime: Duration) -> Duration {
    if prior_uptime >= HEALTHY_CHILD_THRESHOLD { MIN_RESPAWN_BACKOFF } else { prev }
}

/// True when wall-clock time advanced at least [`SUSPEND_JUMP_THRESHOLD`]
/// more than the monotonic clock over the same interval -- the process was
/// frozen (lid close / Power Nap) for part of it. `Instant` stops during
/// suspend (`CLOCK_UPTIME_RAW` on macOS, `CLOCK_MONOTONIC` on Linux) while
/// `SystemTime` keeps running, so the gap between the two is suspend time.
fn suspend_jump(mono: Duration, wall: Duration) -> bool {
    wall > mono + SUSPEND_JUMP_THRESHOLD
}

/// Advance the respawn backoff: double it, clamped to
/// `[MIN_RESPAWN_BACKOFF, MAX_RESPAWN_BACKOFF]`.
///
/// The lower clamp is load-bearing, not cosmetic: the `we_killed` path sleeps
/// for `Duration::ZERO`, so a plain `* 2` would pin the backoff at zero and
/// defeat the climb. This is the single source of the doubling rule.
fn double_backoff(cur: Duration) -> Duration {
    (cur.max(MIN_RESPAWN_BACKOFF) * 2).min(MAX_RESPAWN_BACKOFF)
}

/// Per-child supervised state. Grouping child handle, spawn time, and
/// probe-failure counter into one struct prevents counters from leaking
/// across respawns: replacing the `ChildState` is the only way to
/// install a new child, and that construction zeroes `probe_failures`
/// and resets `spawned_at` by virtue of the `new()` constructor.
struct ChildState {
    child: Child,
    spawned_at: Instant,
    /// Wall-clock twin of `spawned_at`. Comparing wall vs monotonic uptime at
    /// exit reveals a suspend that spanned the child's lifetime (see
    /// [`suspend_jump`]) -- the in-sleep suspend detector can't observe a
    /// suspend that ended before the backoff sleep started.
    spawned_at_wall: std::time::SystemTime,
    probe_failures: u32,
    /// Whether this ssh's `-L` socket file has been seen. `spawn_tunnel`
    /// removes the old file first, so one that exists later is this child's.
    /// Until then a missing file means "still logging in", and afterwards it
    /// means someone deleted it.
    has_bound_socket: bool,
    /// `None` for the child that `run` hands over, which already connected.
    stderr_drain: Option<StderrDrain>,
}

impl ChildState {
    /// The first child, whose socket `run` has already connected to.
    fn already_bound(child: Child) -> Self {
        Self::new(child, true, None)
    }

    fn respawned(child: Child, stderr_drain: StderrDrain) -> Self {
        Self::new(child, false, Some(stderr_drain))
    }

    fn new(child: Child, has_bound_socket: bool, stderr_drain: Option<StderrDrain>) -> Self {
        Self {
            child,
            stderr_drain,
            spawned_at: Instant::now(),
            spawned_at_wall: std::time::SystemTime::now(),
            probe_failures: 0,
            has_bound_socket,
        }
    }

    fn uptime(&self) -> Duration {
        self.spawned_at.elapsed()
    }

    /// Why ssh failed. Call once it has exited.
    async fn failure(&mut self) -> SshFailure {
        let Some(stderr_drain) = self.stderr_drain.take() else { return SshFailure::Other };
        let drained = tokio::time::timeout(STDERR_EOF_TIMEOUT, stderr_drain).await;
        match drained {
            Ok(Ok(failure)) => failure,
            Ok(Err(_)) | Err(_) => SshFailure::Other,
        }
    }
}

/// Immutable configuration for the tunnel supervisor. Grouped so the respawn
/// path is a single-argument call rather than a 10-argument one.
struct MonitorConfig {
    dest: Destination,
    local_sock: PathBuf,
    extra_ssh_opts: Vec<String>,
    foreground: bool,
    no_server_start: bool,
    isolate_control_path: bool,
    connect_timeout: u64,
    lock_path: PathBuf,
    lock_identity: Option<LockIdentity>,
    /// `connect-<name>.kick`: client-created nudge file. The respawn backoff
    /// wait consumes it, retries immediately and restarts its climb. See
    /// [`kick_all_tunnels`].
    kick_path: PathBuf,
    /// Write-once sidecars re-touched from every steady state; see
    /// [`sweeper_exposed_sidecars`].
    keep_fresh: Vec<PathBuf>,
}

/// Mutable supervisor state, previously a handful of scattered `let mut`
/// locals. Grouping them keeps each flag's reset invariant in one place.
struct MonitorState {
    /// Remote ctl socket path; re-derived via `ensure_remote_ready` when the
    /// tunnel has been down long enough that a reboot / daemon upgrade /
    /// remote relocation is plausible.
    remote_sock: String,
    /// Current respawn backoff, advanced by `double_backoff`.
    backoff: Duration,
    /// Most recent time the remote daemon was confirmed alive. `SystemTime`
    /// (not `Instant`) so a laptop suspend counts toward
    /// `SKIP_ENSURE_REMOTE_THRESHOLD`.
    last_healthy: Option<std::time::SystemTime>,
    /// Armed debounced net-change probe deadline (see `NET_PROBE_DEBOUNCE`).
    net_probe_at: Option<Instant>,
    /// Set when the supervisor itself killed the child (probe failure), so the
    /// next respawn skips the backoff sleep.
    we_killed: bool,
    /// End of the current [`NETWORK_RETRY_WINDOW`], if one was opened.
    network_retry_until: Option<Instant>,
}

impl MonitorState {
    fn open_network_retry_window(&mut self) {
        self.network_retry_until = Some(Instant::now() + NETWORK_RETRY_WINDOW);
    }

    /// The wait after a failed attempt: a quick retry while the network may
    /// still be coming back, else `climbing_sleep`.
    fn wait_after(&self, failure: SshFailure, climbing_sleep: Duration) -> RespawnWait {
        let in_retry_window =
            self.network_retry_until.is_some_and(|window_end| Instant::now() < window_end);
        match failure {
            SshFailure::Unreachable if in_retry_window => RespawnWait::NetworkRetry,
            SshFailure::Unreachable | SshFailure::Other => RespawnWait::Climbing(climbing_sleep),
        }
    }

    /// Account for a wait that ended in `outcome`, before the next attempt.
    fn finish_wait(&mut self, wait: RespawnWait, outcome: WaitOutcome) {
        match outcome {
            WaitOutcome::Wake | WaitOutcome::NetRecovered | WaitOutcome::Kicked => {
                self.open_network_retry_window();
            }
            WaitOutcome::Elapsed | WaitOutcome::Cancelled => {}
        }
        if outcome == WaitOutcome::Kicked {
            self.backoff = double_backoff(MIN_RESPAWN_BACKOFF);
        } else if let RespawnWait::Climbing(sleep) = wait {
            self.backoff = double_backoff(sleep);
        }
    }
}

/// The wait before one respawn attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RespawnWait {
    /// A step of the exponential backoff.
    Climbing(Duration),
    /// A quick retry of an unreachable host. It leaves the climb alone, so a
    /// refused login afterwards still waits as long as it would have.
    NetworkRetry,
}

/// How the child that [`respawn_tunnel`] replaces came to die.
struct ChildExit {
    uptime: Duration,
    /// The machine slept during the child's lifetime.
    woke_from_suspend: bool,
    failure: SshFailure,
}

/// Outcome of [`respawn_tunnel`].
enum RespawnResult {
    /// A replacement ssh child was spawned; install it and keep supervising.
    NewChild(Child, StderrDrain),
    /// The supervisor must exit (cancelled, or lock ownership lost).
    Exit,
}

/// Why one [`backoff_wait`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    /// The full sleep was served.
    Elapsed,
    /// Wall-clock jumped past monotonic mid-wait: the process was suspended.
    /// Retry now, but keep the climbed backoff -- a dark wake with a locked
    /// Keychain should cost exactly one failed auth.
    Wake,
    /// The client's kick file appeared (and was consumed): the user is
    /// at the machine. Retry now and restart the climb: the screen is
    /// unlocked, so the failed logins that `Wake` guards against are unlikely.
    Kicked,
    /// Network path recovered (`Unsatisfied -> Satisfied` edge). Retry now,
    /// but keep the climb like `Wake`: a dark wake can produce this edge too.
    NetRecovered,
    /// Supervisor shutdown requested.
    Cancelled,
}

/// Wait out one respawn backoff sleep, watching for reasons to cut it short:
/// shutdown, a suspend/wake jump, a client kick, or a network-recovery edge.
/// Pure network noise (a burst that stays `Satisfied`) does not interrupt.
///
/// An outage that began before this wait still counts, so its end is a
/// recovery even if the report of its start was consumed elsewhere.
async fn backoff_wait(
    sleep: Duration,
    stop: &tokio_util::sync::CancellationToken,
    net: &crate::net_watch::NetWatcher,
    kick_path: &Path,
) -> WaitOutcome {
    // Fixed deadline so net.changed() noise doesn't restart the sleep.
    let deadline = tokio::time::Instant::now() + sleep;
    // Anchors for suspend detection: wall-clock advances across suspend,
    // the monotonic clock does not.
    let wall_anchor = std::time::SystemTime::now();
    let mono_anchor = Instant::now();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return WaitOutcome::Elapsed,
            _ = tokio::time::sleep(SUSPEND_POLL) => {
                // remove_file doubles as an atomic consume: Ok only when the
                // kick existed and we unlinked it.
                if std::fs::remove_file(kick_path).is_ok() {
                    info!("client kick received during backoff; retrying now");
                    return WaitOutcome::Kicked;
                }
                let wall = std::time::SystemTime::now()
                    .duration_since(wall_anchor)
                    .unwrap_or_default();
                let mono = mono_anchor.elapsed();
                if suspend_jump(mono, wall) {
                    info!(
                        jump_s = wall.saturating_sub(mono).as_secs(),
                        "detected wake from suspend during backoff; retrying now"
                    );
                    return WaitOutcome::Wake;
                }
            }
            _ = net.changed() => {
                let status = net.status();
                if status == crate::net_watch::PathStatus::Unsatisfied {
                    debug!(?status, "network path changed during backoff (no route); continuing to wait");
                } else if net.saw_outage() {
                    info!(?status, "network path recovered during backoff; retrying now");
                    net.forget_past_outage();
                    return WaitOutcome::NetRecovered;
                } else {
                    debug!(?status, "network path changed during backoff (noise); ignoring");
                }
            }
            _ = stop.cancelled() => return WaitOutcome::Cancelled,
        }
    }
}

/// Back off, then respawn the ssh child, re-running `ensure_remote_ready`
/// unless the tunnel was recently healthy.
///
/// The backoff wait is interruptible: a suspend/wake jump, a client kick, or a
/// network-recovery edge cuts it short, while pure network noise does not.
/// `died.woke_from_suspend` means the caller detected a suspend spanning the dead
/// child's lifetime -- the exit is a wake artifact, so the first wait is
/// skipped entirely (one immediate attempt) while the climb is preserved; the
/// in-wait suspend detector can't see a suspend that ended before the wait
/// started. Returns [`RespawnResult::Exit`] if cancelled or the tunnel lock
/// was taken over mid-wait (the caller then returns without killing -- there
/// is no live child during the wait).
async fn respawn_tunnel(
    cfg: &MonitorConfig,
    stop: &tokio_util::sync::CancellationToken,
    net: &crate::net_watch::NetWatcher,
    ms: &mut MonitorState,
    died: ChildExit,
) -> RespawnResult {
    // A kick predating this respawn episode is stale -- only kicks arriving
    // while we actually wait below may cut sleeps short.
    let _ = std::fs::remove_file(&cfg.kick_path);
    if died.woke_from_suspend {
        ms.open_network_retry_window();
    }
    // Apply the healthy-reset ONCE, based on how long the child that just died
    // actually ran -- re-deriving it every retry let a long-dead child's
    // ever-growing uptime pin backoff at MIN and hammer the remote at ~1s.
    let mut wait = if ms.we_killed {
        ms.we_killed = false;
        RespawnWait::Climbing(Duration::ZERO)
    } else {
        ms.wait_after(died.failure, respawn_sleep(ms.backoff, died.uptime))
    };
    let mut skip_wait = died.woke_from_suspend;

    loop {
        // Re-check lock ownership every iteration: the probe_ticker arm that
        // otherwise does this never runs while we're inside respawn, so a
        // ghost whose lock was replaced must bail here or it would eventually
        // spawn_tunnel -> remove the real owner's socket.
        if !lock_still_owned(cfg.lock_identity, &cfg.lock_path) {
            warn!(
                lock_path = %cfg.lock_path.display(),
                held = ?cfg.lock_identity,
                on_disk = ?LockIdentity::of_path(&cfg.lock_path),
                "lock ownership lost during respawn; another supervisor \
                 owns this tunnel -- exiting"
            );
            return RespawnResult::Exit;
        }
        refresh_mtimes(&cfg.keep_fresh);
        let (sleep, reason) = match wait {
            RespawnWait::Climbing(sleep) => (sleep, "backoff"),
            RespawnWait::NetworkRetry => (NETWORK_RETRY_INTERVAL, "network not ready"),
        };
        let outcome = if skip_wait {
            skip_wait = false;
            info!(
                skipped_s = sleep.as_secs(),
                "respawn: skipping backoff (woke from suspend while ssh was up)"
            );
            WaitOutcome::Wake
        } else {
            info!("respawn: sleeping {}s ({reason})", sleep.as_secs());
            backoff_wait(sleep, stop, net, &cfg.kick_path).await
        };
        if outcome == WaitOutcome::Cancelled {
            return RespawnResult::Exit;
        }
        ms.finish_wait(wait, outcome);

        // Re-run ensure_remote_ready so a remote that rebooted/upgraded gets
        // its server started before we point SSH at its ctl socket. Skipped
        // when the tunnel was just proven healthy (a sub-minute blip can't
        // have rebooted the remote).
        let healthy_ago = ms.last_healthy.map(|t| t.elapsed().unwrap_or(Duration::ZERO));
        let recently_healthy = healthy_ago.is_some_and(|d| d < SKIP_ENSURE_REMOTE_THRESHOLD);
        if recently_healthy && !ms.remote_sock.is_empty() {
            info!(
                ago_s = healthy_ago.map(|d| d.as_secs()),
                "skipping ensure_remote_ready (tunnel recently healthy)"
            );
        } else {
            match ensure_remote_ready(
                &cfg.dest,
                cfg.no_server_start,
                &cfg.extra_ssh_opts,
                cfg.foreground,
                cfg.connect_timeout,
            )
            .await
            {
                Ok((sock, _ver)) => {
                    ms.remote_sock = sock;
                }
                Err(e) => {
                    warn!(error = %e, "ensure_remote_ready failed on respawn");
                    let failure = e
                        .downcast_ref::<RemoteExecError>()
                        .map_or(SshFailure::Other, |exec_error| exec_error.failure);
                    wait = ms.wait_after(failure, ms.backoff);
                    continue;
                }
            }
        }

        match spawn_tunnel(
            &cfg.dest,
            &cfg.local_sock,
            &ms.remote_sock,
            &cfg.extra_ssh_opts,
            cfg.foreground,
            cfg.isolate_control_path,
            cfg.connect_timeout,
        )
        .await
        {
            Ok((child, stderr_drain)) => return RespawnResult::NewChild(child, stderr_drain),
            Err(e) => {
                warn!(error = %e, "failed to respawn ssh tunnel");
                wait = RespawnWait::Climbing(ms.backoff);
                continue;
            }
        }
    }
}

/// Background task: monitor SSH child, respawn on transient failure.
/// Uses exponential backoff (1s..60s) and never gives up on transient errors.
///
/// `lock_path` + `lock_identity` let the monitor notice when it has become a
/// ghost: if the lock file is unlinked or replaced (another supervisor now
/// owns the path), this process keeps holding an flock on a deleted inode that
/// no one else can observe. Rather than silently compete with the real owner
/// over the `-L` socket, it exits on the next probe tick; `ConnectGuard::drop`
/// then sees `!matches_path` and leaves the owner's files alone.
#[allow(clippy::too_many_arguments)]
async fn tunnel_monitor(
    child: Child,
    dest: Destination,
    local_sock: PathBuf,
    initial_remote_sock: String,
    extra_ssh_opts: Vec<String>,
    foreground: bool,
    no_server_start: bool,
    isolate_control_path: bool,
    connect_timeout: u64,
    lock_path: PathBuf,
    lock_identity: Option<LockIdentity>,
    kick_path: PathBuf,
    keep_fresh: Vec<PathBuf>,
    stop: tokio_util::sync::CancellationToken,
) {
    let cfg = MonitorConfig {
        dest,
        local_sock,
        extra_ssh_opts,
        foreground,
        no_server_start,
        isolate_control_path,
        connect_timeout,
        lock_path,
        lock_identity,
        kick_path,
        keep_fresh,
    };
    // `last_healthy` is seeded now because the caller's ensure_remote_ready
    // just verified the remote; SystemTime so suspend counts toward
    // SKIP_ENSURE_REMOTE_THRESHOLD. `backoff` starts at MIN and climbs via
    // double_backoff; `remote_sock` is reused on a fast respawn and re-derived
    // when the tunnel has been down long enough.
    let mut ms = MonitorState {
        last_healthy: if initial_remote_sock.is_empty() {
            None
        } else {
            Some(std::time::SystemTime::now())
        },
        remote_sock: initial_remote_sock,
        backoff: MIN_RESPAWN_BACKOFF,
        net_probe_at: None,
        we_killed: false,
        network_retry_until: None,
    };
    let net = crate::net_watch::NetWatcher::spawn();
    let mut probe_ticker = tokio::time::interval(PROBE_INTERVAL);
    probe_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    probe_ticker.tick().await; // consume the immediate first tick
    let mut state = ChildState::already_bound(child);

    loop {
        tokio::select! {
            _ = stop.cancelled() => {
                let _ = state.child.kill().await;
                return;
            }
            _ = net.changed() => {
                // OS says the network path changed. Don't probe yet --
                // nw_path_monitor fires a burst during wifi renegotiation,
                // and probing mid-burst races the outage itself. Arm a
                // debounced probe; each further event pushes it out.
                let status = net.status();
                info!(?status, saw_outage = net.saw_outage(), "network path changed; arming debounced probe");
                ms.net_probe_at = Some(Instant::now() + NET_PROBE_DEBOUNCE);
                continue;
            }
            _ = async {
                match ms.net_probe_at {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            } => {
                // Debounce window elapsed with no further path changes --
                // probe the post-transition state. ssh's ServerAlive* would
                // self-detect a dead TCP socket in ~6-9s; this gets us to
                // respawn in ~1.5s instead. Single-strike, but only once
                // this child has bound its socket: a failure before that
                // means "not ready yet", not "broken".
                ms.net_probe_at = None;
                if !net.saw_outage() {
                    info!("debounced network probe: path never went unsatisfied; skipping");
                    continue;
                }
                info!(
                    status = ?net.status(),
                    uptime_s = state.uptime().as_secs(),
                    "debounced network probe"
                );
                match probe_tunnel_alive(&cfg.local_sock).await {
                    // Version is irrelevant to tunnel liveness -- the
                    // supervisor is a byte proxy and must not kill ssh over a
                    // protocol mismatch; that is the client handshake's job.
                    Ok(_) => {
                        state.probe_failures = 0;
                        ms.last_healthy = Some(std::time::SystemTime::now());
                        net.forget_past_outage();
                    }
                    Err(why) if state.has_bound_socket => {
                        info!("tunnel probe failed after path change ({why}); killing ssh to respawn");
                        ms.we_killed = true;
                        let _ = state.child.kill().await;
                    }
                    Err(why) => {
                        info!(
                            uptime_s = state.uptime().as_secs(),
                            "tunnel probe failed after path change ({why}); ssh has not bound its socket yet, not killing"
                        );
                    }
                }
                continue;
            }
            _ = tokio::time::sleep(SOCKET_BIND_POLL), if !state.has_bound_socket => {
                if cfg.local_sock.exists() {
                    info!(uptime_s = state.uptime().as_secs(), "tunnel socket bound");
                    state.has_bound_socket = true;
                } else if state.uptime() >= socket_wait_deadline(cfg.connect_timeout) {
                    warn!(
                        uptime_s = state.uptime().as_secs(),
                        "ssh never bound its tunnel socket; killing it to respawn"
                    );
                    ms.we_killed = true;
                    let _ = state.child.kill().await;
                }
            }
            _ = probe_ticker.tick() => {
                if !lock_still_owned(cfg.lock_identity, &cfg.lock_path) {
                    warn!(
                        lock_path = %cfg.lock_path.display(),
                        held = ?cfg.lock_identity,
                        on_disk = ?LockIdentity::of_path(&cfg.lock_path),
                        "lock file replaced or removed; another supervisor owns this \
                         tunnel -- exiting"
                    );
                    let _ = state.child.kill().await;
                    return;
                }
                refresh_mtimes(&cfg.keep_fresh);
                if !state.has_bound_socket {
                    continue;
                }
                let socket_file_exists = cfg.local_sock.exists();
                if !socket_file_exists {
                    warn!(
                        path = %cfg.local_sock.display(),
                        "tunnel socket file is gone; ssh is listening on an unlinked inode -- \
                         killing it to respawn"
                    );
                } else {
                    match probe_tunnel_alive(&cfg.local_sock).await {
                        Ok(_) => {
                            if state.probe_failures > 0 {
                                info!("tunnel probe recovered");
                            }
                            state.probe_failures = 0;
                            ms.last_healthy = Some(std::time::SystemTime::now());
                            net.forget_past_outage();
                        }
                        Err(why) => {
                            state.probe_failures += 1;
                            info!(
                                "tunnel probe failed ({why}) [{}/{PROBE_FAILURES_BEFORE_RESPAWN}]",
                                state.probe_failures
                            );
                        }
                    }
                }
                if respawn_now(socket_file_exists, state.probe_failures) {
                    if socket_file_exists {
                        warn!(
                            "tunnel probe failed {}x; remote daemon looks dead, killing ssh to respawn",
                            state.probe_failures
                        );
                    }
                    ms.we_killed = true;
                    let _ = state.child.kill().await;
                    // The failure counter is zeroed when the replacement
                    // ChildState is installed below.
                }
                continue;
            }
            status = state.child.wait() => {
                let status = match status {
                    Ok(s) => s,
                    Err(e) => {
                        warn!(error = %e, "failed to wait on ssh tunnel");
                        return;
                    }
                };

                if stop.is_cancelled() {
                    return;
                }

                let code = status.code();
                info!("ssh tunnel exited: {:?}", code);

                if classify_exit(status) == ExitClass::NonTransient {
                    warn!("ssh tunnel exited with code {code:?} (not retrying)");
                    return;
                }

                let died_uptime = state.uptime();
                // Our own kill says nothing about the network.
                let failure =
                    if ms.we_killed { SshFailure::Other } else { state.failure().await };
                // A wall/monotonic gap across the child's lifetime means the
                // machine slept while ssh was nominally up: this exit is a
                // wake artifact (ServerAlive firing on a connection that died
                // during suspend), not a fresh failure -- respawn_tunnel
                // skips its first backoff wait so lid-open reconnects
                // immediately instead of sitting out a climbed 60s sleep.
                let died_wall =
                    state.spawned_at_wall.elapsed().unwrap_or(died_uptime);
                let woke_from_suspend = suspend_jump(died_uptime, died_wall);
                let died = ChildExit { uptime: died_uptime, woke_from_suspend, failure };
                match respawn_tunnel(&cfg, &stop, &net, &mut ms, died).await {
                    RespawnResult::NewChild(new_child, stderr_drain) => {
                        info!("ssh tunnel respawned");
                        state = ChildState::respawned(new_child, stderr_drain);
                        ms.net_probe_at = None;
                        // An outage that is over says nothing about this ssh.
                        net.forget_past_outage();
                        // The ticker is not polled during a respawn, so a
                        // tick that came due meanwhile would fire at once.
                        probe_ticker.reset();
                    }
                    RespawnResult::Exit => return,
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Remote server management
// ---------------------------------------------------------------------------

// Stdout contract: socket path, protocol version, then an optional third
// line. On success the third line is absent. On failure it starts with
// `ERR:` and carries the stderr of the `gritty ls local` probe -- which is
// the most useful diagnostic because `ls` already produces precise errors
// like "protocol version mismatch: run gritty restart" or "no server
// running". Previously, any failure in the `ls || server` fallback collapsed
// the whole `&&` chain to empty stdout and the user got the unhelpful
// "remote host returned empty socket path" with no clue which step broke.
//
// A `socket-path` failure short-circuits to a lone `ERR:` line (there is no
// path to report). The parser scans every line for the tag, so the tag being
// first (or the leading echo lines being empty and trimmed away by
// remote_exec) is handled either way.
//
// Any command before the `echo`s must redirect stdout to /dev/null so its
// output doesn't leak into the line protocol. `gritty server` today only
// prints to stderr, but redirecting defensively keeps the contract from
// silently breaking if that ever changes.
const REMOTE_ENSURE_CMD: &str = "\
    SOCK=$(gritty socket-path) || \
    { echo \"ERR:gritty socket-path failed on the remote (binary missing or broken? try gritty bootstrap)\"; exit 0; }; \
    V=$(gritty protocol-version 2>/dev/null || true); \
    LS_ERR=$(gritty ls local 2>&1 >/dev/null) && \
    { echo \"$SOCK\"; echo \"$V\"; exit 0; }; \
    gritty server >/dev/null 2>&1 && sleep 0.3 && \
    { echo \"$SOCK\"; echo \"$V\"; exit 0; }; \
    echo \"$SOCK\"; echo \"$V\"; echo \"ERR:$LS_ERR\"";

/// Parse the 2-or-3-line `REMOTE_ENSURE_CMD` output. Factored out so the
/// line-protocol contract can be tested without an SSH host.
fn parse_ensure_remote_output(output: &str) -> anyhow::Result<(String, Option<u16>)> {
    // The ERR: tag is nominally the third line, but it can arrive as the
    // *first*: remote_exec trims the whole stdout, so when `gritty
    // socket-path` fails the two leading empty echo lines collapse and ERR:
    // floats to the top. Scan every line so a failure can never be mistaken
    // for a socket path -- one poisoned parse here once looped the supervisor
    // on `ssh -L ...:ERR:` ("Bad local forwarding specification").
    if let Some(reason) = output.lines().find_map(|l| l.trim().strip_prefix("ERR:")) {
        let reason = reason.trim();
        if reason.is_empty() {
            bail!("remote daemon is unusable and could not be started");
        }
        bail!(
            "remote daemon is unusable and could not be started: {reason}\n  \
             hint: `gritty restart <host>` kills the remote daemon and respawns the tunnel"
        );
    }
    let mut lines = output.lines();
    let sock_path = lines.next().unwrap_or("").trim().to_string();
    let remote_version = lines.next().and_then(|s| s.trim().parse::<u16>().ok());
    if sock_path.is_empty() {
        bail!("remote host returned empty socket path");
    }
    // Anything that isn't an absolute path (shell-profile chatter on stdout,
    // a partial line) would be spliced verbatim into the ssh -L forward spec.
    if !sock_path.starts_with('/') {
        bail!(
            "remote host returned invalid socket path {sock_path:?} (expected an absolute path)\n  \
             hint: shell startup output on stdout corrupts the probe; keep \
             echo/motd out of non-interactive shells on the remote"
        );
    }
    Ok((sock_path, remote_version))
}

/// Get the remote socket path and optionally auto-start the server.
/// Returns (socket_path, remote_protocol_version).
async fn ensure_remote_ready(
    dest: &Destination,
    no_server_start: bool,
    extra_ssh_opts: &[String],
    foreground: bool,
    connect_timeout: u64,
) -> anyhow::Result<(String, Option<u16>)> {
    let remote_cmd = if no_server_start { "gritty socket-path" } else { REMOTE_ENSURE_CMD };
    info!("ensuring remote server (no_server_start={no_server_start})");

    let output = remote_exec(dest, remote_cmd, extra_ssh_opts, foreground, connect_timeout).await?;
    parse_ensure_remote_output(&output)
}

// ---------------------------------------------------------------------------
// Local socket path
// ---------------------------------------------------------------------------

/// Path of a per-tunnel sidecar file: `{socket_dir}/connect-{name}.{ext}`.
///
/// Single source of the sidecar naming convention -- all the typed accessors
/// below delegate here so the `connect-` prefix and per-extension layout
/// cannot drift.
fn connect_sidecar_path(connection_name: &str, ext: &str) -> PathBuf {
    crate::daemon::socket_dir().join(format!("connect-{connection_name}.{ext}"))
}

/// Compute a deterministic local socket path based on the destination.
///
/// Using the raw destination string means re-running `gritty tunnel-create user@host`
/// produces the same socket path, so sessions that used `--ctl-socket` can
/// auto-reconnect after a tunnel restart.
fn local_socket_path(destination: &str) -> PathBuf {
    connect_sidecar_path(destination, "sock")
}

fn connect_pid_path(connection_name: &str) -> PathBuf {
    connect_sidecar_path(connection_name, "pid")
}

fn connect_lock_path(connection_name: &str) -> PathBuf {
    connect_sidecar_path(connection_name, "lock")
}

/// `connect-<name>.kick`: client-created nudge file. See [`kick_all_tunnels`].
fn connect_kick_path(connection_name: &str) -> PathBuf {
    connect_sidecar_path(connection_name, "kick")
}

pub fn connect_dest_path(connection_name: &str) -> PathBuf {
    connect_sidecar_path(connection_name, "dest")
}

/// Pure core of [`resolve_destination`]: a trimmed, non-empty sidecar value,
/// else the config-implied destination, else the connection name.
fn destination_from_sidecar(
    contents: Option<String>,
    config_dest: Option<&str>,
    connection_name: &str,
) -> String {
    contents
        .and_then(|s| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        })
        .or_else(|| config_dest.map(str::to_string))
        .unwrap_or_else(|| connection_name.to_string())
}

/// The SSH destination for a tunnel: the original `user@host:port` (or
/// `--name` alias target) recorded in the `.dest` sidecar by `connect::run`.
///
/// When the sidecar is missing or empty (first-ever connection, or a wiped
/// socket dir), falls back to `config_dest` -- the first `[host.<name>]
/// aliases` entry from config -- and only then to the connection name itself.
/// Using the connection name unconditionally would collapse
/// `user@server.example.com:2222` to the friendly alias and break SSH, so
/// this must stay the single source for that recovery.
pub fn resolve_destination(connection_name: &str, config_dest: Option<&str>) -> String {
    destination_from_sidecar(
        std::fs::read_to_string(connect_dest_path(connection_name)).ok(),
        config_dest,
        connection_name,
    )
}

/// Sidecar recording the CLI `-o` SSH options (one per line) so a restart /
/// auto-start can replay them. Only the *pre-merge* CLI options are stored --
/// config-file `ssh-options` are re-resolved by `tunnel-create`, so persisting
/// the merged set would double them on replay.
pub fn connect_ssh_opts_path(connection_name: &str) -> PathBuf {
    connect_sidecar_path(connection_name, "ssh-opts")
}

/// Read the persisted CLI `-o` SSH options for a tunnel (empty if none).
pub fn read_persisted_ssh_options(connection_name: &str) -> Vec<String> {
    std::fs::read_to_string(connect_ssh_opts_path(connection_name))
        .map(|s| s.lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Merge CLI `-o` options ahead of configured `ssh-options`.
///
/// CLI first, configured next: OpenSSH honors the *first* value it sees for a
/// given keyword, so a CLI `-o` wins while configured options still apply. This
/// is the single source of the SSH-option precedence rule -- every SSH entry
/// point (tunnel-create, bootstrap, remote refresh) merges the same way, so it
/// must not be re-inlined.
pub fn merge_ssh_options(cli: &[String], configured: &[String]) -> Vec<String> {
    let mut merged = Vec::with_capacity(cli.len() + configured.len());
    merged.extend_from_slice(cli);
    merged.extend_from_slice(configured);
    merged
}

/// Build the `tunnel-create` argument list to recreate a tunnel on restart /
/// auto-start, replaying any persisted CLI `-o` options. Config `ssh-options`
/// are intentionally omitted -- `tunnel-create` re-resolves them.
pub fn tunnel_recreate_args(connection_name: &str, destination: &str) -> Vec<String> {
    build_tunnel_recreate_args(
        connection_name,
        destination,
        &read_persisted_ssh_options(connection_name),
    )
}

fn build_tunnel_recreate_args(
    connection_name: &str,
    destination: &str,
    ssh_options: &[String],
) -> Vec<String> {
    let mut args =
        vec!["tunnel-create".to_string(), "--name".to_string(), connection_name.to_string()];
    for opt in ssh_options {
        args.push("-o".to_string());
        args.push(opt.clone());
    }
    args.push(destination.to_string());
    args
}

/// Cache of the remote daemon's ctl socket path. Lets a subsequent
/// `tunnel-create` skip the ~2s `ensure_remote_ready` SSH-exec when the
/// path is known (it only changes if the remote UID / `XDG_RUNTIME_DIR`
/// changes). Deliberately NOT removed on tunnel teardown -- it is a
/// persistence cache, not live state.
pub fn connect_remote_sock_path(connection_name: &str) -> PathBuf {
    connect_sidecar_path(connection_name, "remote-sock")
}

pub fn connect_log_path(connection_name: &str) -> PathBuf {
    connect_sidecar_path(connection_name, "log")
}

pub fn connect_out_path(connection_name: &str) -> PathBuf {
    connect_sidecar_path(connection_name, "out")
}

/// Every regular file a live supervisor depends on but never rewrites while
/// the tunnel is healthy. The socket dir usually lives under `/tmp` or
/// `$XDG_RUNTIME_DIR`, where age-based sweepers (macOS `tmp_cleaner`,
/// `dirhelper`, systemd-tmpfiles) unlink files nothing has touched for a
/// few days -- so the supervisor re-touches this whole set from its steady
/// states via [`refresh_mtimes`]. Losing `.lock` kills the tunnel; losing
/// `.pid`/`.info` blinds `doctor`/`refresh` (a live supervisor with no
/// `.info` is restarted by every `refresh`); losing `.dest`/`.ssh-opts` makes
/// the next restart reconnect to the wrong place; losing `.log`/`.out`
/// silently discards the post-mortem trail. The socket is recreated on every
/// respawn and the kick file is transient, so neither is listed.
fn sweeper_exposed_sidecars(connection_name: &str) -> Vec<PathBuf> {
    vec![
        connect_lock_path(connection_name),
        connect_pid_path(connection_name),
        crate::runinfo::connect_info_path(connection_name),
        connect_dest_path(connection_name),
        connect_ssh_opts_path(connection_name),
        connect_remote_sock_path(connection_name),
        connect_log_path(connection_name),
        connect_out_path(connection_name),
    ]
}

/// The most recent ssh forward failure in the tail of the tunnel's `.out`
/// file, if any. When the `-L` listener accepts a client but the remote
/// socket connect fails (daemon down, stale path), ssh logs
/// `channel N: open failed: ...` and closes the stream -- the client only
/// sees a bare EOF, so this line is the actual diagnostic.
pub fn last_forward_error(connection_name: &str) -> Option<String> {
    let text = read_file_tail(&connect_out_path(connection_name), 8192)?;
    last_forward_error_line(&text).map(str::to_string)
}

/// Pure core of [`last_forward_error`]: the last line matching a known ssh
/// forward-failure signature.
fn last_forward_error_line(text: &str) -> Option<&str> {
    text.lines().rev().map(str::trim).find(|l| {
        l.contains("open failed")
            || l.contains("Bad local forwarding specification")
            || l.contains("forwarding request failed")
    })
}

/// Read up to the last `max_bytes` of a file, lossily decoded.
fn read_file_tail(path: &Path, max_bytes: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len > max_bytes {
        f.seek(SeekFrom::Start(len - max_bytes)).ok()?;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Compute the local socket path for a given connection name.
/// Public so main.rs can compute the path in the parent process after daemonize.
pub fn connection_socket_path(connection_name: &str) -> PathBuf {
    local_socket_path(connection_name)
}

/// Return the tunnel lock path corresponding to a ctl socket path, if the
/// ctl path looks like one produced by `tunnel-create` (i.e. a
/// `connect-<name>.sock` file in the gritty socket dir). Returns `None`
/// for a plain local daemon ctl socket or any unrecognized path -- the
/// client uses this to distinguish a tunnel respawning (socket temporarily
/// gone but supervisor still holding the lock) from a tunnel destroyed.
pub fn ctl_socket_lock_path(ctl_path: &Path) -> Option<PathBuf> {
    Some(connect_lock_path(ctl_socket_tunnel_name(ctl_path)?))
}

/// The tunnel connection name embedded in a `connect-<name>.sock` ctl path,
/// or `None` for a plain local daemon socket / unrecognized path.
pub fn ctl_socket_tunnel_name(ctl_path: &Path) -> Option<&str> {
    let file = ctl_path.file_name()?.to_str()?;
    file.strip_prefix("connect-")?.strip_suffix(".sock")
}

/// Ask every live tunnel supervisor to cut its respawn backoff short.
///
/// Called when the user presses a key in a disconnected client or runs
/// `gritty connect` on a tunnel that is down. Either one shows that someone is
/// at the machine, which is as true for the other tunnels as for this one.
///
/// Best-effort: touches each `connect-<name>.kick` sidecar, which the
/// supervisor's backoff wait polls (at `SUSPEND_POLL` cadence) and consumes.
/// Harmless for a healthy tunnel, because a kick nobody is waiting on is
/// discarded at the next respawn episode's entry and removed with the other
/// sidecars on shutdown. A tunnel with no supervisor is skipped, so no kick
/// file is left behind for it.
pub fn kick_all_tunnels() {
    use std::os::unix::fs::OpenOptionsExt;
    let live_tunnels =
        enumerate_tunnels().into_iter().filter(|name| is_lock_held(&connect_lock_path(name)));
    for name in live_tunnels {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(connect_kick_path(&name));
    }
}

/// Extract the host component from a destination string (`[user@]host[:port]`).
pub fn parse_host(destination: &str) -> anyhow::Result<String> {
    Ok(Destination::parse(destination)?.host)
}

/// Synchronous, non-interactive SSH connectivity check, run before
/// daemonizing so that the common first-connect failures (unknown host key,
/// no usable key, typo'd host) are reported on the user's terminal with
/// ssh's own diagnostic, instead of surfacing later as a dead tunnel.
pub fn preflight_ssh(
    dest_str: &str,
    ssh_options: &[String],
    connect_timeout: u64,
) -> anyhow::Result<()> {
    let dest = Destination::parse(dest_str)?;
    let output = std::process::Command::new("ssh")
        .args(base_ssh_args(&dest, ssh_options, false, connect_timeout))
        .arg(dest.ssh_dest())
        .arg("true")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .context("failed to run ssh")?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The interactive form of the same command: what the user should run by
    // hand, since it can answer the prompts BatchMode refused.
    let interactive = format_ssh_diag(&dest, ssh_options, true, connect_timeout);
    bail!("{}", preflight_failure(&dest.ssh_dest(), &stderr, &interactive));
}

/// The preflight error: ssh's last diagnostic line (the part that actually
/// says what is wrong -- BatchMode turns every prompt into one), plus the
/// remedy that line calls for. Pure, so the wording is testable.
fn preflight_failure(ssh_dest: &str, ssh_stderr: &str, interactive_cmd: &str) -> String {
    let reason = ssh_stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("ssh exited without a diagnostic");
    let remedy = if reason.contains("Host key verification failed") {
        format!("accept the host key once, then retry: {interactive_cmd}")
    } else if reason.contains("Permission denied") {
        format!(
            "the tunnel runs unattended, so `{interactive_cmd}` must log in without a password \
             prompt (key + agent); fix that, then retry"
        )
    } else {
        format!("check the connection by hand: {interactive_cmd}")
    };
    format!("ssh to {ssh_dest} failed: {reason}\n  {remedy}")
}

// ---------------------------------------------------------------------------
// Bootstrap
// ---------------------------------------------------------------------------

const INSTALL_SCRIPT_URL: &str =
    "https://raw.githubusercontent.com/chipturner/gritty/main/install.sh";

/// Quote `--install-dir` for safe interpolation into the remote bootstrap
/// shell command. A leading `~` becomes `"$HOME"` so it still expands on the
/// remote; the rest is single-quoted so spaces and shell metacharacters in the
/// path are inert. (A naive "just single-quote it" would break the shipped
/// `~/.local/bin` default, which only works because it is unquoted.)
fn quote_remote_install_dir(install_dir: &str) -> String {
    let quote =
        |s: &str| shlex::try_quote(s).map(|c| c.into_owned()).unwrap_or_else(|_| s.to_string());
    if install_dir == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(rest) = install_dir.strip_prefix("~/") {
        format!("\"$HOME\"/{}", quote(rest))
    } else {
        quote(install_dir)
    }
}

/// The remote install command line. install.sh reads the release from `$1`
/// (`sh -c "$script" sh <release>`); the release is shell-quoted because it
/// comes from the command line.
///
/// The script is fetched into a variable first: `sh -c "$(curl ...)"` alone
/// runs an empty command -- exit 0 -- when the fetch fails, and the install
/// would be reported as done. An assignment carries the substitution's exit
/// status, so a failed fetch reaches `bootstrap` as a failed ssh command.
fn install_command(install_dir: &str, release: &str) -> String {
    format!(
        "s=$(curl -sSfL {INSTALL_SCRIPT_URL}) || {{ rc=$?; echo \"could not fetch install.sh\" >&2; exit $rc; }}; \
         GRITTY_INSTALL_DIR={} sh -c \"$s\" sh {}",
        quote_remote_install_dir(install_dir),
        shell_quote(release)
    )
}

/// What the post-install probe (`gritty protocol-version` through the
/// tunnel's PATH prefix) established about the remote binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// The installed binary answered with its protocol version.
    Version(u16),
    /// The install dir is outside `REMOTE_PATH_PREFIX`, so the tunnel will
    /// not find the binary either.
    NotOnPath,
    /// ssh failed, or the binary printed something that is not a version.
    Unknown,
}

/// The probe's answer is its last stdout line; a remote rc file that echoes
/// on login puts noise in front of it.
fn parse_probe_output(out: &str) -> Probe {
    out.lines().last().and_then(|l| l.trim().parse().ok()).map_or(Probe::Unknown, Probe::Version)
}

/// The two closing lines of a bootstrap: what got installed (and whether its
/// protocol matches ours, when the post-install probe answered), and the
/// command to run next -- `connection_name` is what `connect` takes, which
/// differs from the ssh destination for `user@host` / aliased hosts.
fn bootstrap_report(
    connection_name: &str,
    ssh_dest: &str,
    release: &str,
    install_dir: &str,
    probe: Probe,
    local_protocol: u16,
) -> (String, String) {
    let what = if release == "latest" {
        "gritty (latest)".to_string()
    } else {
        format!("gritty {release}")
    };
    let line = match probe {
        Probe::Version(v) if v == local_protocol => {
            format!("installed {what} on {ssh_dest} (protocol v{v}, matches this machine)")
        }
        Probe::Version(v) => format!(
            "installed {what} on {ssh_dest} (protocol v{v}, but this machine speaks v{local_protocol} -- upgrade one side before connecting)"
        ),
        Probe::NotOnPath => format!(
            "installed {what} on {ssh_dest}, but {install_dir} is not on the PATH gritty uses over ssh \
             (~/bin, ~/.local/bin, ~/.cargo/bin, ...) -- reinstall with --install-dir ~/.local/bin or symlink it there"
        ),
        Probe::Unknown => format!(
            "installed {what} on {ssh_dest} (could not confirm the installed version; try `gritty refresh` after connecting)"
        ),
    };
    // A daemon already running there is still the old binary until restarted.
    let next = format!(
        "next: gritty connect {connection_name}:<name> \
         (or `gritty refresh {connection_name}` first if a daemon was already running there)"
    );
    (line, next)
}

/// `gritty bootstrap`: install the given release on the remote via install.sh
/// (interactively, so ssh may prompt), then confirm what landed by asking the
/// remote binary for its protocol version.
pub async fn bootstrap(
    dest_str: &str,
    connection_name: &str,
    ssh_options: &[String],
    install_dir: &str,
    release: &str,
    connect_timeout: u64,
) -> anyhow::Result<()> {
    let dest = Destination::parse(dest_str)?;

    ui::status(&format!("installing gritty {release} on {}...", dest.ssh_dest()));

    // Run interactively (foreground=true) so SSH can prompt if needed,
    // and pipe stdout/stderr through so the user sees install progress.
    let mut cmd = Command::new("ssh");
    cmd.args(base_ssh_args(&dest, ssh_options, true, connect_timeout));
    cmd.arg(dest.ssh_dest());
    cmd.arg(install_command(install_dir, release));

    let status = cmd.status().await.context("failed to run ssh")?;
    if !status.success() {
        bail!(
            "remote install failed ({status})\n  \
             if release {release} has no published build, retry with --release latest"
        );
    }

    // Post-install probe through the same PATH prefix the tunnel will use, so
    // this also proves the install dir is reachable non-interactively.
    let probe =
        match remote_exec(&dest, "gritty protocol-version", ssh_options, true, connect_timeout)
            .await
        {
            Ok(out) => parse_probe_output(&out),
            Err(e) if e.downcast_ref::<RemoteGrittyMissing>().is_some() => Probe::NotOnPath,
            Err(_) => Probe::Unknown,
        };
    let (line, next) = bootstrap_report(
        connection_name,
        &dest.ssh_dest(),
        release,
        install_dir,
        probe,
        crate::protocol::PROTOCOL_VERSION,
    );
    match probe {
        Probe::Version(v) if v == crate::protocol::PROTOCOL_VERSION => ui::success(&line),
        _ => ui::warn(&line),
    }
    ui::detail(&next);
    Ok(())
}

/// Run `gritty <args>` on a remote host interactively (stdin/stdout/stderr
/// inherited so the user sees progress live). Used by `gritty refresh <host>`
/// to delegate the remote-side daemon refresh to the remote binary rather
/// than reimplementing it over the wire -- keeps the remote the source of
/// truth about its own daemon staleness.
pub async fn run_remote_gritty(
    dest_str: &str,
    gritty_args: &[&str],
    ssh_options: &[String],
    connect_timeout: u64,
) -> anyhow::Result<std::process::ExitStatus> {
    let dest = Destination::parse(dest_str)?;
    // Prefix PATH so `gritty` resolves even when SSH's non-interactive shell
    // skips the user's profile (same rationale as `remote_exec_command`).
    let remote_cmd = format!("PATH=\"{REMOTE_PATH_PREFIX}\" gritty {}", gritty_args.join(" "));
    let mut cmd = Command::new("ssh");
    cmd.args(base_ssh_args(&dest, ssh_options, true, connect_timeout));
    cmd.arg(dest.ssh_dest());
    cmd.arg(&remote_cmd);
    cmd.status().await.context("failed to run ssh")
}

// ---------------------------------------------------------------------------
// Lockfile-based liveness
// ---------------------------------------------------------------------------

/// Try to acquire an exclusive flock (non-blocking). Returns Err if already held.
fn try_acquire_lock(
    lock_path: &Path,
) -> Result<nix::fcntl::Flock<std::fs::File>, nix::errno::Errno> {
    use std::fs::OpenOptions;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(lock_path)
        .map_err(|_| nix::errno::Errno::EIO)?;
    nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock).map_err(|(_, e)| e)
}

/// Probe whether a lockfile is held by a live process.
/// Returns true if the lock is held (process alive), false if free (process dead).
pub fn is_lock_held(lock_path: &Path) -> bool {
    use std::fs::OpenOptions;
    let file = match OpenOptions::new().read(true).open(lock_path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    // Non-blocking exclusive lock attempt: if it succeeds, the old process is dead.
    // The lock is released immediately when the Flock drops.
    nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock).is_err()
}

/// Device + inode pair that uniquely names the file a supervisor flock'd at
/// startup. An flock is held on an *inode*, not a *path*: if the lock file
/// is unlinked out from under the supervisor (an external `rm`, a racy
/// cleanup, or another supervisor's Drop), our flock keeps existing on a
/// deleted inode while `is_lock_held(path)` reports false and a fresh
/// `tunnel-create` O_CREATs a new inode at the same path. Comparing
/// `(dev, ino)` against the on-disk path is the only way to tell whether
/// the lock we hold is the one the rest of the system can observe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LockIdentity {
    dev: u64,
    ino: u64,
}

impl LockIdentity {
    /// Identity of the open file backing a held flock.
    fn of_held(lock: &nix::fcntl::Flock<std::fs::File>) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let m = lock.metadata().ok()?;
        Some(Self { dev: m.dev(), ino: m.ino() })
    }

    /// Identity of whatever is currently at `path` (if anything).
    fn of_path(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path).ok()?;
        Some(Self { dev: m.dev(), ino: m.ino() })
    }

    /// Does this held-lock identity still match the file at `path`?
    /// False if `path` is gone or points at a different inode (a fresh
    /// supervisor re-created it) -- either way, we no longer own the path
    /// and must not disturb it.
    fn matches_path(self, path: &Path) -> bool {
        Self::of_path(path) == Some(self)
    }
}

/// Is the lock at `path` still the one we flock'd at startup? Treats an
/// unknown startup identity (a failed `fstat` -- pathological, never
/// observed) as "still owned" so a one-off stat failure can't make the
/// supervisor exit and tear down a working tunnel.
fn lock_still_owned(held: Option<LockIdentity>, path: &Path) -> bool {
    held.is_none_or(|id| id.matches_path(path))
}

/// Bump atime+mtime of every listed file that exists to "now" (never
/// creating or truncating anything). These are the write-once sidecars from
/// [`sweeper_exposed_sidecars`]: created at supervisor start and never
/// written again -- the flock in particular lives on the open fd, not the
/// path -- so an age-based /tmp sweeper (macOS `tmp_cleaner` at midnight,
/// `dirhelper` at 3:35am) would otherwise unlink them out from under a
/// long-lived supervisor. Once `.lock` is gone, `is_lock_held` and
/// `lock_still_owned` both report false and every attached client gives up
/// after `DAEMON_GONE_GRACE`. Called from both the healthy probe tick and the
/// respawn backoff loop so neither steady state lets the files age past the
/// sweeper's threshold. A second open+close does not disturb the held flock.
fn refresh_mtimes(paths: &[PathBuf]) {
    let now = std::time::SystemTime::now();
    let times = std::fs::FileTimes::new().set_accessed(now).set_modified(now);
    for path in paths {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) {
            let _ = f.set_times(times);
        }
    }
}

/// Remove a stale tunnel's sidecar files, but only after proving no live
/// supervisor holds the lock. Acquiring the flock non-blocking both verifies
/// staleness *and* guards the unlink window: while we hold the flock on this
/// inode, no concurrent `try_acquire_lock` can observe the lock as free (it
/// opens the same path, same inode), so nothing can sneak in and re-create
/// sidecar files between our check and our unlink. Returns `true` if cleanup
/// ran, `false` if a live supervisor held the lock.
///
/// This replaces the old pattern of `is_lock_held(p)` followed by
/// `cleanup_stale_files(name, true)`, which had a TOCTOU window: a new
/// supervisor could acquire the lock between the probe and the unlink, and
/// the unlink would then yank the winner's fresh lock file.
fn cleanup_if_unheld(name: &str) -> bool {
    let lock_path = connect_lock_path(name);
    let lock = match try_acquire_lock(&lock_path) {
        Ok(lock) => lock,
        Err(_) => return false,
    };
    cleanup_stale_files(name);
    // Unlink *before* releasing: a racer that O_CREATs the path after the
    // unlink gets a brand-new inode and flocks it independently of ours, so
    // there is never a window where the path points at an inode we're about
    // to delete. See `ConnectGuard::drop` for the same ordering rationale.
    let _ = std::fs::remove_file(&lock_path);
    drop(lock);
    true
}

/// Tunnel health status.
#[derive(Debug, PartialEq, Eq)]
pub enum TunnelStatus {
    Healthy,
    Reconnecting,
    Stale,
}

/// Probe a tunnel's status using lockfile + socket connectivity.
/// App-layer tunnel probe for the monitor loop. Opens the local socket and
/// exchanges Hello/HelloAck with whatever the tunnel is forwarding to; any
/// failure (connection refused, timeout, EOF) means "daemon unresponsive".
///
/// Uses tight timeouts (3s total, 1s handshake) because this runs in the
/// hot path -- a slow probe that blocks the select loop is worse than a
/// false positive that triggers an unnecessary respawn.
/// Gate the connect on remote/local protocol compatibility.
///
/// A mismatch bails with an actionable message unless `ignore` is set, in
/// which case it only warns. Shared by the slow path (the version
/// `ensure_remote_ready` reports) and the cached fast path (the version
/// `probe_tunnel_alive` observes): without this being applied on *both*, a
/// cached connect to a freshly-upgraded remote would silently succeed and
/// defeat the fail-fast diagnostic this check exists to provide.
/// The version gate. Ignoring a mismatch is a user decision that they must
/// be able to see they made: the warning goes back through the readiness
/// pipe so the `tunnel-create` (or auto-starting `connect`) in the terminal
/// prints it, not just the supervisor's log.
fn check_remote_protocol_version(
    remote: u16,
    ignore: bool,
    ready_fd: &Option<OwnedFd>,
) -> anyhow::Result<()> {
    match mismatch_message(remote, crate::protocol::PROTOCOL_VERSION, ignore) {
        None => Ok(()),
        Some(msg) if ignore => {
            warn!("{msg}");
            crate::signal_warning(ready_fd, &msg);
            Ok(())
        }
        Some(msg) => bail!("{msg}"),
    }
}

/// `None` when the versions agree; otherwise the text for the gate's verdict.
fn mismatch_message(remote: u16, local: u16, ignoring: bool) -> Option<String> {
    if remote == local {
        return None;
    }
    Some(if ignoring {
        format!(
            "remote speaks protocol v{remote}, this gritty speaks v{local} -- tunnel started \
             anyway (--ignore-version-mismatch); session commands will be refused until the \
             versions match"
        )
    } else {
        format!(
            "remote speaks protocol v{remote}, this gritty speaks v{local}; upgrade one side \
             (gritty bootstrap <host>), or pass --ignore-version-mismatch to start the tunnel \
             anyway"
        )
    })
}

/// Probe the tunnel for a live remote daemon, returning the remote's protocol
/// version from its `HelloAck`. The caller uses it to apply the version gate
/// on the cached fast path (where `ensure_remote_ready` was skipped).
async fn probe_tunnel_alive(local_sock: &std::path::Path) -> Result<u16, &'static str> {
    use crate::protocol::{Frame, PROTOCOL_VERSION};
    use futures_util::{SinkExt, StreamExt};

    let probe = async {
        let stream =
            tokio::net::UnixStream::connect(local_sock).await.map_err(|_| "connect failed")?;
        let codec = crate::protocol::FrameCodec;
        let mut framed = tokio_util::codec::Framed::new(stream, codec);
        framed
            .send(Frame::Hello { version: PROTOCOL_VERSION, capabilities: 0, device_id: 0 })
            .await
            .map_err(|_| "Hello send failed")?;
        let remote_version = match tokio::time::timeout(Duration::from_secs(1), framed.next()).await
        {
            Ok(Some(Ok(Frame::HelloAck { version, .. }))) => version,
            Ok(Some(Ok(_))) => return Err("unexpected frame"),
            Ok(Some(Err(_))) => return Err("decode error"),
            Ok(None) => return Err("EOF before HelloAck"),
            Err(_) => return Err("HelloAck timeout"),
        };
        // Send a control frame so the daemon doesn't wait 5s for one and
        // log a spurious "control connection timed out" warning on every probe.
        framed.send(Frame::ListSessions).await.map_err(|_| "ListSessions send failed")?;
        let _ = tokio::time::timeout(Duration::from_secs(1), framed.next()).await;
        Ok(remote_version)
    };
    tokio::time::timeout(Duration::from_secs(3), probe).await.unwrap_or(Err("probe timeout"))
}

/// The local socket path of the SSH tunnel for `name` (where clients connect
/// to reach the remote daemon).
pub fn tunnel_local_socket_path(name: &str) -> PathBuf {
    local_socket_path(name)
}

/// Probe a daemon control socket end to end: Hello/HelloAck, returning the
/// peer's protocol version.
///
/// Works across protocol mismatches (HelloAck always carries the server's
/// version) and through SSH tunnel forwards, so `gritty refresh <host>` can
/// verify cross-machine compatibility -- the one thing per-process `.info`
/// staleness checks fundamentally cannot see.
pub async fn probe_socket_protocol(sock: &Path) -> Result<u16, String> {
    probe_tunnel_alive(sock).await.map_err(str::to_string)
}

pub fn probe_tunnel_status(name: &str) -> TunnelStatus {
    let lock_path = connect_lock_path(name);
    if is_lock_held(&lock_path) {
        let sock_path = local_socket_path(name);
        if std::os::unix::net::UnixStream::connect(&sock_path).is_ok() {
            TunnelStatus::Healthy
        } else {
            TunnelStatus::Reconnecting
        }
    } else {
        TunnelStatus::Stale
    }
}

pub fn read_pid_hint(name: &str) -> Option<u32> {
    std::fs::read_to_string(connect_pid_path(name)).ok().and_then(|s| s.trim().parse().ok())
}

/// `tunnel-create`'s one line of stdout: the local socket path, for scripts
/// (`sock=$(gritty tunnel-create host)`). A human at a terminal gets only the
/// status line -- the raw path was noise there, most visibly when `connect`
/// auto-started a tunnel and the path landed above the shell.
pub fn announce_socket_path(local_sock: &Path) {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        println!("{}", local_sock.display());
    }
}

/// `tunnel-create`'s report for a tunnel that is already up: the socket path
/// on stdout (same rule as a fresh start, so scripts see one shape) and a
/// success line naming the existing supervisor. Shared by the parent's
/// pre-fork check in `main.rs` and the lock-held branch of [`run`], so the two
/// can't drift.
pub fn report_already_running(connection_name: &str, local_sock: &Path) {
    announce_socket_path(local_sock);
    match read_pid_hint(connection_name) {
        Some(pid) => ui::success(&format!("tunnel {connection_name} already running (pid {pid})")),
        None => ui::success(&format!("tunnel {connection_name} already running")),
    }
}

/// Remove a stale tunnel's *live-state* sidecars (`.sock`, `.pid`, `.info`,
/// `.kick`). The persistence caches -- `.remote-sock`, `.dest`, `.ssh-opts`
/// -- are deliberately left: they are how a later auto-start (`connect
/// devbox` after a `tunnel-destroy`, or after the supervisor died) gets back
/// to the same `user@host:port` with the same `-o` options; a fresh
/// `tunnel-create` overwrites them at startup anyway. No signals are sent --
/// the process is confirmed dead (lock released); orphaned ssh children
/// self-terminate via ServerAliveInterval/ServerAliveCountMax.
/// Callers must hold the tunnel flock -- either they just acquired it
/// (`run()`, `cleanup_if_unheld()`) or they verified ownership via
/// `LockIdentity::matches_path` (`ConnectGuard::drop`). The lock file itself
/// is never removed here: it is the thing that *makes* this call safe, and
/// its removal has its own inode-ownership rules.
fn cleanup_stale_files(name: &str) {
    let _ = std::fs::remove_file(local_socket_path(name));
    let _ = std::fs::remove_file(connect_pid_path(name));
    let _ = std::fs::remove_file(crate::runinfo::connect_info_path(name));
    let _ = std::fs::remove_file(connect_kick_path(name));
}

/// Extract tunnel connection names by globbing lock files in the socket dir.
///
/// Sorted by name: this feeds `tunnels`, `doctor`, `info`, `refresh`, and the
/// `ls` dashboard, all of which would otherwise print in `read_dir` order and
/// shuffle between runs.
pub fn enumerate_tunnels() -> Vec<String> {
    let dir = crate::daemon::socket_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.strip_prefix("connect-")?.strip_suffix(".lock").map(str::to_string)
        })
        .collect();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// Cleanup guard
// ---------------------------------------------------------------------------

struct ConnectGuard {
    child: Option<Child>,
    local_sock: PathBuf,
    pid_file: PathBuf,
    info_file: PathBuf,
    lock_file: PathBuf,
    kick_file: PathBuf,
    _lock: Option<nix::fcntl::Flock<std::fs::File>>,
    stop: tokio_util::sync::CancellationToken,
}

impl Drop for ConnectGuard {
    fn drop(&mut self) {
        self.stop.cancel();

        if let Some(ref mut child) = self.child
            && let Some(pid) = child.id()
        {
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }

        // Only touch the sidecar files if we still own the inode at the lock
        // path. Two supervisors can end up concurrently alive when the lock
        // file is unlinked out from under one of them (external `rm`, a /tmp
        // sweeper, or a pre-fix racy cleanup): the loser keeps its flock on a
        // *deleted* inode while a fresh `tunnel-create` O_CREATs a new one and
        // becomes the real owner. If the loser's Drop blindly `remove_file`s
        // the path, it yanks the winner's fresh lock file and strands it with
        // `is_lock_held() == false` -- which the client interprets as
        // "tunnel destroyed, give up" instead of "transient, retry".
        //
        // Ordering once we've confirmed ownership:
        //   1. Check + unlink *while still holding the flock*. A racer that
        //      O_CREATs the path after our unlink gets a brand-new inode and
        //      flocks it independently; there is never a window where the path
        //      points at an inode we're about to delete.
        //   2. Release the flock last. It only covers a deleted inode at that
        //      point, so releasing it is invisible to everyone else.
        let owns_lock = self
            ._lock
            .as_ref()
            .and_then(LockIdentity::of_held)
            .is_some_and(|id| id.matches_path(&self.lock_file));
        if owns_lock {
            let _ = std::fs::remove_file(&self.local_sock);
            let _ = std::fs::remove_file(&self.pid_file);
            let _ = std::fs::remove_file(&self.info_file);
            // `.dest` / `.ssh-opts` / `.remote-sock` stay: see cleanup_stale_files.
            let _ = std::fs::remove_file(&self.kick_file);
            let _ = std::fs::remove_file(&self.lock_file);
        } else {
            warn!(
                lock_path = %self.lock_file.display(),
                held = ?self._lock.as_ref().and_then(LockIdentity::of_held),
                on_disk = ?LockIdentity::of_path(&self.lock_file),
                "lock file was replaced or removed out from under us; \
                 leaving sidecar files for the current owner"
            );
        }
        let _ = self._lock.take();
    }
}

/// Removes a just-created tunnel lock file if setup fails *before* the
/// long-lived [`ConnectGuard`] assumes ownership of cleanup.
///
/// Between `try_acquire_lock` and `ConnectGuard` construction we run fallible
/// setup (`ensure_remote_ready`, the version gate, `spawn_tunnel`). An early
/// `?` return there drops the `Flock` -- releasing the advisory lock -- but
/// leaves the lock *file* on disk. That orphan is a "ghost lock": every other
/// live supervisor sits on a different inode, so `is_lock_held(path)` reads
/// false for all of them, and the client's reconnect loop reads that as a
/// crashed daemon and kills the session. (Wake-from-suspend is the trigger in
/// practice: an auto-start `tunnel-create` grabs the lock, then `ssh` can't
/// sign because the Secure-Enclave agent is still locked, so setup bails right
/// in this window.)
///
/// Only removes the file while it is still the inode we flock'd
/// ([`lock_still_owned`]), so it can never yank a racing supervisor's fresh
/// lock. Disarmed once `ConnectGuard` owns cleanup.
struct LockFileBailGuard {
    name: String,
    lock_path: PathBuf,
    identity: Option<LockIdentity>,
    armed: bool,
}

impl LockFileBailGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LockFileBailGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if lock_still_owned(self.identity, &self.lock_path) {
            warn!(
                lock_path = %self.lock_path.display(),
                "tunnel setup failed before the supervisor started; removing \
                 lock file to avoid a ghost lock"
            );
            // The .pid/.info written right after the lock describe a
            // supervisor that never started; sweep them with it (never the
            // persistence caches).
            cleanup_stale_files(&self.name);
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

pub struct ConnectOpts {
    pub destination: String,
    pub no_server_start: bool,
    /// SSH options used to run ssh -- the merged CLI + config set.
    pub ssh_options: Vec<String>,
    /// Just the CLI `-o` options (pre-merge), persisted so a restart /
    /// auto-start can replay them without double-counting config options.
    pub cli_ssh_options: Vec<String>,
    /// Canonical connection name, already alias-resolved by the caller --
    /// the same name it announced on stdout, so every sidecar lands under it.
    pub name: String,
    pub dry_run: bool,
    pub foreground: bool,
    pub ignore_version_mismatch: bool,
    pub isolate_control_path: bool,
    pub connect_timeout: u64,
}

pub async fn run(opts: ConnectOpts, ready_fd: Option<OwnedFd>) -> anyhow::Result<i32> {
    unsafe {
        libc::umask(0o077);
    }

    let dest = Destination::parse(&opts.destination)?;
    let connection_name = opts.name;
    validate_connection_name(&connection_name)?;
    let local_sock = local_socket_path(&connection_name);

    if opts.dry_run {
        let remote_cmd =
            if opts.no_server_start { "gritty socket-path" } else { REMOTE_ENSURE_CMD };
        let ensure_cmd =
            remote_exec_command(&dest, remote_cmd, &opts.ssh_options, true, opts.connect_timeout);
        let tunnel_cmd = tunnel_command(
            &dest,
            &local_sock,
            "$REMOTE_SOCK",
            &opts.ssh_options,
            true,
            opts.isolate_control_path,
            opts.connect_timeout,
        );

        println!(
            "# Get remote socket path{}",
            if opts.no_server_start { "" } else { " and start server if needed" }
        );
        println!("REMOTE_SOCK=$({})", format_command(&ensure_cmd));
        println!();
        println!("# Start SSH tunnel");
        println!("{}", format_command(&tunnel_cmd));
        return Ok(0);
    }

    // 1. Ensure socket directory exists
    let pid_file = connect_pid_path(&connection_name);
    let lock_path = connect_lock_path(&connection_name);
    let dest_file = connect_dest_path(&connection_name);
    debug!("local socket: {}", local_sock.display());
    if let Some(parent) = local_sock.parent() {
        crate::security::secure_create_dir_all(parent)?;
    }

    // 2. Try to acquire lockfile (non-blocking). If someone else holds it,
    //    the tunnel is running or being created -- signal readiness and exit.
    let lock_fd = match try_acquire_lock(&lock_path) {
        Ok(lock) => {
            // We got the lock -- any leftover files are stale (process died).
            debug!("cleaning stale tunnel files for {connection_name}");
            cleanup_stale_files(&connection_name);
            // Write PID immediately so `tunnel-destroy` can find us even
            // during the startup window (ensure_remote_ready + spawn_tunnel
            // + wait_for_socket can take tens of seconds on WAN links).
            // Previously the PID was written only after the socket came up;
            // disconnect saw lock-held-but-no-PID and failed with
            // "cannot read PID".
            let _ = std::fs::write(&pid_file, std::process::id().to_string());
            // Record our identity so `gritty doctor` can detect a stale
            // supervisor (binary rebuilt after we daemonized). This is the
            // only way to catch it -- the supervisor is a pure byte proxy,
            // so handshake version checks never see its code at all.
            let _ = crate::runinfo::RunInfo::current()
                .write(&crate::runinfo::connect_info_path(&connection_name));
            lock
        }
        Err(_) => {
            // Another process holds the lock -- tunnel is alive or starting.
            let sock_exists = std::os::unix::net::UnixStream::connect(&local_sock).is_ok();
            let pid_hint = read_pid_hint(&connection_name);
            // If someone else holds the lock but the socket isn't up yet,
            // wait for it before claiming success. auto_start() relies on
            // "tunnel-create returned 0 ==> socket is ready to connect"
            // (util.rs:connect_or_start). Previously we signaled ready
            // immediately, so parallel invocations could race: one bound
            // the lock, the other saw the lock held and returned 0 before
            // the socket existed, causing connect_or_start to bail.
            if !sock_exists {
                match pid_hint {
                    Some(pid) => {
                        ui::status(&format!("tunnel {connection_name} starting (pid {pid})"))
                    }
                    None => ui::status(&format!("tunnel {connection_name} starting")),
                }
                // Race the socket-up wait against the peer supervisor
                // dying during its own startup. Without this second arm,
                // a peer that crashes after we've observed its lock would
                // leave us polling the socket path for the full deadline
                // before giving up. `is_lock_held` releases its probe
                // flock immediately, so polling it is cheap.
                let deadline = socket_wait_deadline(opts.connect_timeout);
                let peer_watch = async {
                    loop {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        if !is_lock_held(&lock_path) {
                            return;
                        }
                    }
                };
                tokio::select! {
                    r = wait_for_socket(&local_sock, deadline) => {
                        if let Err(e) = r {
                            bail!(
                                "another tunnel-create for {connection_name} is in progress but its socket never came up: {e}"
                            );
                        }
                    }
                    _ = peer_watch => {
                        bail!(
                            "another tunnel-create for {connection_name} released its lock before the socket came up; retry this command"
                        );
                    }
                }
                announce_socket_path(&local_sock);
                match pid_hint {
                    Some(pid) => {
                        ui::success(&format!("tunnel {connection_name} ready (pid {pid})"))
                    }
                    None => ui::success(&format!("tunnel {connection_name} ready")),
                }
            } else {
                report_already_running(&connection_name, &local_sock);
            }
            crate::signal_ready(&ready_fd);
            return Ok(0);
        }
    };

    // Snapshot the inode we flock'd: the monitor uses it to detect the lock
    // file being replaced/removed out from under us (see `LockIdentity`), and
    // the bail guard below uses it to clean up only our own lock file.
    let lock_identity = LockIdentity::of_held(&lock_fd);

    // Arm ghost-lock cleanup for the fallible setup that follows. An early `?`
    // return from ensure_remote_ready / the version gate / spawn_tunnel /
    // wait_for_socket would drop `lock_fd` (releasing the advisory lock) but
    // leave the lock *file* behind -- a ghost lock that trips the client's
    // reconnect loop. Disarmed once `ConnectGuard` takes over cleanup.
    let mut lock_file_bail = LockFileBailGuard {
        name: connection_name.clone(),
        lock_path: lock_path.clone(),
        identity: lock_identity,
        armed: true,
    };

    // 3. Install SIGTERM/SIGINT handlers *before* any slow step so a signal
    //    during ensure_remote_ready / spawn_tunnel / wait_for_socket no
    //    longer terminates us via the default handler -- which would skip
    //    ConnectGuard::drop and leave .sock/.pid/.lock behind for the next
    //    invocation to clean up. The handlers are queued until we poll
    //    them in the main select below.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    // 4. Ensure remote server is running and get socket path. If we have a
    //    cached path from a prior connect, use it and skip the ~2s SSH-exec;
    //    the post-wait_for_socket probe below falls back to the full
    //    ensure_remote_ready if the cache turns out to be stale or the
    //    remote daemon isn't running.
    let remote_sock_cache = connect_remote_sock_path(&connection_name);
    let cached_remote_sock = std::fs::read_to_string(&remote_sock_cache)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // A cache entry that isn't an absolute path is poison (a since-fixed bug
    // could cache a probe's `ERR:` line as the socket path). Discard the file
    // and take the slow path so the value is re-derived.
    let cached_remote_sock = cached_remote_sock.filter(|s| {
        let valid = s.starts_with('/');
        if !valid {
            warn!(cached = %s, "discarding invalid cached remote socket path");
            let _ = std::fs::remove_file(&remote_sock_cache);
        }
        valid
    });
    let used_cache = cached_remote_sock.is_some();
    let (remote_sock, remote_version) = match cached_remote_sock {
        Some(sock) => {
            info!(remote_sock = %sock, "using cached remote socket path");
            (sock, None)
        }
        None => {
            ensure_remote_ready(
                &dest,
                opts.no_server_start,
                &opts.ssh_options,
                opts.foreground,
                opts.connect_timeout,
            )
            .await?
        }
    };
    info!(remote_sock, ?remote_version, "remote socket path");

    // Check protocol version compatibility. Only the slow path
    // (ensure_remote_ready) reports a version here; the cached fast path has
    // `remote_version == None` and is gated later against the version
    // observed by probe_tunnel_alive.
    if let Some(rv) = remote_version {
        check_remote_protocol_version(rv, opts.ignore_version_mismatch, &ready_fd)?;
    }

    // 5. Spawn SSH tunnel
    let (child, _stderr_drain) = spawn_tunnel(
        &dest,
        &local_sock,
        &remote_sock,
        &opts.ssh_options,
        opts.foreground,
        opts.isolate_control_path,
        opts.connect_timeout,
    )
    .await?;
    let stop = tokio_util::sync::CancellationToken::new();

    let mut guard = ConnectGuard {
        child: Some(child),
        local_sock: local_sock.clone(),
        pid_file: pid_file.clone(),
        info_file: crate::runinfo::connect_info_path(&connection_name),
        lock_file: lock_path,
        kick_file: connect_kick_path(&connection_name),
        _lock: Some(lock_fd),
        stop: stop.clone(),
    };
    // ConnectGuard now owns lock-file cleanup (it unlinks only while it still
    // owns the inode), so the early-bail guard is no longer needed.
    lock_file_bail.disarm();

    // 6. Wait for local socket to become connectable (race against child exit).
    // SSH stderr is already draining to our own stderr (-> .out in daemonized
    // mode), so both the timeout arm and the child-exit arm point the user at
    // that output rather than trying to re-read the pipe here.
    let mut child = guard.child.take().unwrap();
    // The hand-diagnosis command is always the interactive form (no
    // BatchMode): preflight already proved non-interactive auth works, so
    // whatever is wrong now is something the user wants to see ssh say.
    let diag = format_ssh_diag(&dest, &opts.ssh_options, true, opts.connect_timeout);
    let fg_hint = if opts.foreground {
        String::new()
    } else {
        format!("\n  ssh output: {}", connect_out_path(&connection_name).display())
    };
    tokio::select! {
        result = wait_for_socket(&local_sock, socket_wait_deadline(opts.connect_timeout)) => {
            result.with_context(|| {
                format!("ssh is running but never bound the -L forward\n  to diagnose: {diag}{fg_hint}")
            })?;
            guard.child = Some(child);
        }
        status = child.wait() => {
            let status = status.context("failed to wait on ssh tunnel")?;
            bail!("ssh tunnel exited ({status})\n  to diagnose: {diag}{fg_hint}");
        }
    }
    info!("tunnel socket ready");

    // Verify the forward actually reaches a live remote daemon, and learn the
    // remote's protocol version from the probe handshake. On the cached-path
    // fast path we skipped ensure_remote_ready, so the remote server may not
    // be running yet (first connect after remote reboot) or the cached path
    // may be stale. On the slow path this is a cheap belt-and-suspenders check.
    let probed_version = match probe_tunnel_alive(&local_sock).await {
        Ok(v) => v,
        Err(why) => {
            if used_cache {
                info!(why, "cached remote socket unreachable; running ensure_remote_ready");
                let (fresh_sock, _) = ensure_remote_ready(
                    &dest,
                    opts.no_server_start,
                    &opts.ssh_options,
                    opts.foreground,
                    opts.connect_timeout,
                )
                .await?;
                if fresh_sock != remote_sock {
                    // Stale cache (remote UID / runtime dir changed). Our -L is
                    // aimed at the wrong path; invalidate and error -- a retry
                    // will take the slow path with the fresh value.
                    let _ = std::fs::remove_file(&remote_sock_cache);
                    bail!(
                        "cached remote socket path is stale ({remote_sock} -> {fresh_sock}); retry"
                    );
                }
                // Server was down; ensure_remote_ready started it. The existing
                // -L connects on-demand, so no respawn needed -- just re-probe.
                match probe_tunnel_alive(&local_sock).await {
                    Ok(v) => v,
                    Err(why) => bail!("remote daemon unreachable after start: {why}"),
                }
            } else {
                bail!("tunnel forward bound but remote daemon is not responding: {why}");
            }
        }
    };

    // The cached fast path skipped the version gate above (remote_version was
    // None). The probe just completed a real handshake with the remote daemon
    // through the tunnel, so apply the same gate to what it reported --
    // otherwise a cached connect to a freshly-upgraded remote would succeed
    // silently, defeating the fail-fast diagnostic the slow path provides.
    if used_cache {
        check_remote_protocol_version(probed_version, opts.ignore_version_mismatch, &ready_fd)?;
    }
    let _ = std::fs::write(&remote_sock_cache, &remote_sock);

    // PID is already written (right after we got the lock, above). Record
    // the original destination and the CLI -o options so `restart` /
    // auto-start can recover them.
    let _ = std::fs::write(&dest_file, &opts.destination);
    let ssh_opts_file = connect_ssh_opts_path(&connection_name);
    if opts.cli_ssh_options.is_empty() {
        let _ = std::fs::remove_file(&ssh_opts_file);
    } else {
        let _ = std::fs::write(&ssh_opts_file, opts.cli_ssh_options.join("\n"));
    }

    // 7. Signal readiness to parent (or print if foreground)
    crate::signal_ready(&ready_fd);

    // 8. Hand off the child to the tunnel monitor background task
    let original_child = guard.child.take().unwrap();
    let tunnel_span = tracing::info_span!("tunnel", name = %connection_name);
    let mut monitor_handle = tokio::spawn(
        tunnel_monitor(
            original_child,
            dest,
            local_sock.clone(),
            remote_sock,
            opts.ssh_options,
            opts.foreground,
            opts.no_server_start,
            opts.isolate_control_path,
            opts.connect_timeout,
            guard.lock_file.clone(),
            lock_identity,
            connect_kick_path(&connection_name),
            sweeper_exposed_sidecars(&connection_name),
            stop.clone(),
        )
        .instrument(tunnel_span),
    );

    // 9. Wait for signal or monitor death. Signal handlers were installed
    // back at step 3 so a signal during setup doesn't bypass cleanup.
    let monitor_done = tokio::select! {
        _ = sigterm.recv() => false,
        _ = sigint.recv() => false,
        res = &mut monitor_handle => { let _ = res; true }
    };

    // 10. Cleanup: cancel the monitor and wait for it to reap the SSH child
    // before we exit(0), otherwise the child.kill() races process teardown.
    stop.cancel();
    if !monitor_done {
        let _ = monitor_handle.await;
    }
    drop(guard);

    Ok(0)
}

// ---------------------------------------------------------------------------
// Disconnect
// ---------------------------------------------------------------------------

/// Does anything on disk mention this tunnel name -- a live or stale lock,
/// or any other `connect-<name>.*` sidecar (persistence caches included)?
fn has_sidecars_in(dir: &Path, name: &str) -> bool {
    let prefix = format!("connect-{name}.");
    std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        e.file_name()
            .to_str()
            .and_then(|f| f.strip_prefix(&prefix))
            // What remains must be a bare extension: names may contain dots,
            // so for name `dev` the file `connect-dev.box.sock` (tunnel
            // `dev.box`) leaves `box.sock` and must not count.
            .is_some_and(|ext| !ext.contains('.'))
    })
}

/// `gritty tunnel-destroy`: unlike the [`disconnect`] primitive (which
/// `restart`/`refresh` call and which treats "nothing to stop" as success), a
/// name gritty has never heard of is an error -- otherwise a typo reports
/// "already stopped" and the real tunnel keeps running.
pub async fn destroy_tunnel(name: &str) -> anyhow::Result<()> {
    validate_connection_name(name)?;
    if !has_sidecars_in(&crate::daemon::socket_dir(), name) {
        let known = enumerate_tunnels();
        if known.is_empty() {
            bail!("no tunnel named {name} (no tunnels exist)");
        }
        bail!("no tunnel named {name}; tunnels: {}", known.join(", "));
    }
    disconnect(name).await
}

pub async fn disconnect(name: &str) -> anyhow::Result<()> {
    validate_connection_name(name)?;
    // `cleanup_if_unheld` is the race-safe "acquire flock, sweep, unlink lock"
    // primitive. If it succeeds, nothing was holding the lock; if it fails,
    // something live holds it and we must SIGTERM it. A plain `is_lock_held`
    // probe followed by `cleanup_stale_files` would have a TOCTOU window
    // where a fresh `tunnel-create` could slip in between the probe and the
    // unlink and get its lock file yanked.
    if cleanup_if_unheld(name) {
        ui::status(&format!("tunnel {name} already stopped"));
        return Ok(());
    }

    // Read PID and send SIGTERM (let the process handle graceful shutdown)
    let pid_file = connect_pid_path(name);
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(|p| p as i32)
        .ok_or_else(|| anyhow::anyhow!("cannot read PID for tunnel {name}"))?;

    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }

    // Poll for up to 2s for the supervisor to release the lock and clean up
    // its own files via ConnectGuard::drop. Once `cleanup_if_unheld` succeeds
    // the lock is genuinely free and any remaining files are stragglers.
    let lock_path = connect_lock_path(name);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if cleanup_if_unheld(name) {
            ui::success(&format!("tunnel {name} stopped"));
            return Ok(());
        }
        if Instant::now() >= deadline {
            break;
        }
    }

    // Still alive after timeout -- escalate to SIGKILL + killpg.
    if is_lock_held(&lock_path) {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::killpg(pid, libc::SIGTERM);
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    // SIGKILL means ConnectGuard::drop never ran -- force the sweep. If the
    // process is somehow still holding the flock (kill raced), skip rather
    // than risk yanking a lock out from under a live supervisor.
    if cleanup_if_unheld(name) {
        ui::success(&format!("tunnel {name} killed"));
    } else {
        ui::warn(&format!(
            "tunnel {name} still holding its lock after SIGKILL; files left in place"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// List tunnels
// ---------------------------------------------------------------------------

/// Also the `--json` output contract of `gritty tunnels` -- extend rather
/// than rename/remove fields.
#[derive(serde::Serialize)]
pub struct TunnelInfo {
    pub name: String,
    pub destination: String,
    pub status: String,
    pub pid: Option<u32>,
    pub log_path: PathBuf,
}

/// Gather info for all live tunnels (cleans stale ones as a side effect).
pub fn get_tunnel_info() -> Vec<TunnelInfo> {
    gather_tunnel_info(true)
}

/// Read-only variant for diagnostic surfaces (`doctor --llm`): stale tunnels
/// are reported (status `"stale"`) instead of garbage-collected, so gathering
/// a report never destroys the evidence it is reporting on.
pub fn get_tunnel_info_readonly() -> Vec<TunnelInfo> {
    gather_tunnel_info(false)
}

fn gather_tunnel_info(gc_stale: bool) -> Vec<TunnelInfo> {
    let names = enumerate_tunnels();
    let mut infos = Vec::new();
    for name in &names {
        let status = probe_tunnel_status(name);
        if status == TunnelStatus::Stale && gc_stale {
            debug!("cleaning stale tunnel: {name}");
            // Race-safe: takes the flock before touching anything. If a
            // supervisor slipped in between `probe_tunnel_status` and here,
            // this is a no-op instead of yanking its fresh lock file.
            cleanup_if_unheld(name);
            continue;
        }
        let dest =
            std::fs::read_to_string(connect_dest_path(name)).unwrap_or_else(|_| "-".to_string());
        let status_str = match status {
            TunnelStatus::Healthy => "healthy".to_string(),
            TunnelStatus::Reconnecting => "reconnecting".to_string(),
            TunnelStatus::Stale => "stale".to_string(),
        };
        infos.push(TunnelInfo {
            name: name.clone(),
            destination: dest.trim().to_string(),
            status: status_str,
            pid: read_pid_hint(name),
            log_path: connect_log_path(name),
        });
    }
    infos
}

pub fn list_tunnels(json: bool) {
    let infos = get_tunnel_info();
    if json {
        println!("{}", serde_json::to_string_pretty(&infos).unwrap_or_else(|_| "[]".into()));
        return;
    }
    if infos.is_empty() {
        println!("no active tunnels");
        return;
    }

    let rows: Vec<Vec<String>> = infos
        .iter()
        .map(|i| vec![i.name.clone(), i.destination.clone(), i.status.clone()])
        .collect();
    crate::table::print_table(&["Name", "Destination", "Status"], &rows);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_destination_user_host() {
        let d = Destination::parse("user@host").unwrap();
        assert_eq!(d.user.as_deref(), Some("user"));
        assert_eq!(d.host, "host");
        assert_eq!(d.port, None);
    }

    #[test]
    fn has_sidecars_in_matches_the_exact_tunnel_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("connect-dev.box.remote-sock"), "").unwrap();
        std::fs::write(dir.path().join("connect-fate.x.net.dest"), "fate").unwrap();
        assert!(has_sidecars_in(dir.path(), "dev.box"));
        assert!(has_sidecars_in(dir.path(), "fate.x.net"));
        assert!(!has_sidecars_in(dir.path(), "dev"), "prefix of another tunnel's name");
        assert!(!has_sidecars_in(dir.path(), "fate"));
        assert!(!has_sidecars_in(dir.path(), "nope"));
        assert!(!has_sidecars_in(&dir.path().join("missing"), "dev.box"));
    }

    #[test]
    fn install_command_pins_the_release_and_quotes_it() {
        // install.sh takes the version as $1: `sh -c "$script" sh <version>`.
        // Pinning to the local release is what keeps a fresh remote on the
        // same protocol as the laptop that bootstrapped it; `latest` opts out.
        let cmd = install_command("~/.local/bin", "0.15.5");
        assert!(
            cmd.contains("GRITTY_INSTALL_DIR=\"$HOME\"/.local/bin sh -c \"$s\" sh 0.15.5"),
            "{cmd}"
        );
        assert!(install_command("/opt/bin", "latest").ends_with("\" sh latest"));
        // A hostile release string can't break out of the command line.
        let cmd = install_command("/opt/bin", "1.0; touch pwned");
        assert!(cmd.ends_with("\" sh '1.0; touch pwned'"), "{cmd}");
    }

    #[test]
    fn install_command_fetches_the_script_before_running_it() {
        // `sh -c "$(curl ...)"` runs an empty command -- exit 0 -- when the
        // fetch fails; capturing into a variable first carries curl's status
        // to ssh, and so to bootstrap's "remote install failed".
        let cmd = install_command("~/.local/bin", "0.15.5");
        assert!(cmd.starts_with(&format!("s=$(curl -sSfL {INSTALL_SCRIPT_URL}) || {{")), "{cmd}");
        assert!(!cmd.contains("sh -c \"$("), "{cmd}");
    }

    #[test]
    fn bootstrap_report_confirms_the_protocol_and_says_what_to_run_next() {
        let report = |release, probe| {
            bootstrap_report("devbox", "user@devbox", release, "~/.local/bin", probe, 23)
        };
        let (line, next) = report("0.15.5", Probe::Version(23));
        assert_eq!(
            line,
            "installed gritty 0.15.5 on user@devbox (protocol v23, matches this machine)"
        );
        // A daemon already running there is still the old binary: `connect`
        // for a fresh host, `refresh` for an upgrade.
        assert!(next.starts_with("next: gritty connect devbox:<name>"), "{next}");
        assert!(next.contains("gritty refresh devbox"), "{next}");

        let (line, _) = report("0.15.5", Probe::Version(22));
        assert!(
            line.contains("protocol v22") && line.contains("this machine speaks v23"),
            "{line}"
        );

        let (line, _) = report("latest", Probe::Unknown);
        assert!(line.contains("installed gritty (latest) on user@devbox"), "{line}");
        assert!(line.contains("could not confirm"), "{line}");
    }

    #[test]
    fn bootstrap_report_names_an_install_dir_the_tunnel_cannot_see() {
        // "could not confirm; try refresh" would send the user down the
        // wrong path: the binary is fine, the tunnel's fixed PATH prefix
        // just doesn't include where it went.
        let (line, _) = bootstrap_report(
            "devbox",
            "user@devbox",
            "0.15.5",
            "/opt/gritty",
            Probe::NotOnPath,
            23,
        );
        assert!(line.contains("/opt/gritty is not on the PATH gritty uses over ssh"), "{line}");
        assert!(line.contains("--install-dir ~/.local/bin"), "{line}");
        assert!(!line.contains("could not confirm"), "{line}");
    }

    #[test]
    fn probe_output_takes_the_last_line() {
        // A remote rc file that echoes to stdout lands in front of the
        // version; the answer is the last line, not the whole transcript.
        assert_eq!(parse_probe_output("23"), Probe::Version(23));
        assert_eq!(parse_probe_output("Welcome to devbox\nmotd noise\n23\n"), Probe::Version(23));
        assert_eq!(parse_probe_output(""), Probe::Unknown);
        assert_eq!(parse_probe_output("error: unrecognized subcommand"), Probe::Unknown);
    }

    #[test]
    fn destination_starting_with_dash_is_rejected() {
        // ssh gets the destination after its options with no `--`, so a
        // leading dash would be parsed as an option (`-oProxyCommand=...`)
        // and the command string would become the hostname.
        for bad in ["-oProxyCommand=touch /tmp/pwned", "-u@host", "-"] {
            let err = Destination::parse(bad).unwrap_err().to_string();
            assert!(err.contains("must not start with '-'"), "{bad}: {err}");
        }
        assert!(Destination::parse("user@host-with-dash").is_ok());
        assert!(Destination::parse("user@[::1]:22").is_ok());
    }

    #[test]
    fn quote_install_dir_default_expands_tilde() {
        // The shipped default must still resolve $HOME on the remote.
        assert_eq!(quote_remote_install_dir("~/.local/bin"), "\"$HOME\"/.local/bin");
        assert_eq!(quote_remote_install_dir("~"), "\"$HOME\"");
    }

    #[test]
    fn quote_install_dir_absolute_is_quoted() {
        assert_eq!(quote_remote_install_dir("/opt/gritty/bin"), "/opt/gritty/bin");
    }

    #[test]
    fn quote_install_dir_with_space_is_safe() {
        // A space must not split the GRITTY_INSTALL_DIR assignment.
        let q = quote_remote_install_dir("/opt/gritty tools/bin");
        assert!(!q.contains("tools/bin sh"), "unquoted space: {q}");
        assert_eq!(q, "'/opt/gritty tools/bin'");
        // Tilde form with a space: $HOME stays live, the rest is quoted.
        assert_eq!(quote_remote_install_dir("~/my tools"), "\"$HOME\"/'my tools'");
    }

    #[test]
    fn quote_install_dir_neutralizes_metacharacters() {
        // Command substitution in the path must be inert -- single-quoted,
        // so the remote shell treats `$(...)` as literal characters.
        assert_eq!(quote_remote_install_dir("/opt/$(touch pwned)"), "'/opt/$(touch pwned)'");
    }

    #[test]
    fn build_tunnel_recreate_args_without_options() {
        assert_eq!(
            build_tunnel_recreate_args("dev", "user@dev.example.com", &[]),
            vec!["tunnel-create", "--name", "dev", "user@dev.example.com"]
        );
    }

    #[test]
    fn build_tunnel_recreate_args_replays_each_option() {
        let opts = vec!["ProxyJump=bastion".to_string(), "Port=2222".to_string()];
        assert_eq!(
            build_tunnel_recreate_args("dev", "dev", &opts),
            vec![
                "tunnel-create",
                "--name",
                "dev",
                "-o",
                "ProxyJump=bastion",
                "-o",
                "Port=2222",
                "dev",
            ]
        );
    }

    #[test]
    fn parse_destination_host_only() {
        let d = Destination::parse("myhost").unwrap();
        assert_eq!(d.user, None);
        assert_eq!(d.host, "myhost");
        assert_eq!(d.port, None);
    }

    #[test]
    fn parse_destination_host_port() {
        let d = Destination::parse("host:2222").unwrap();
        assert_eq!(d.user, None);
        assert_eq!(d.host, "host");
        assert_eq!(d.port, Some(2222));
    }

    #[test]
    fn parse_destination_user_host_port() {
        let d = Destination::parse("user@host:2222").unwrap();
        assert_eq!(d.user.as_deref(), Some("user"));
        assert_eq!(d.host, "host");
        assert_eq!(d.port, Some(2222));
    }

    #[test]
    fn parse_destination_invalid_empty() {
        assert!(Destination::parse("").is_err());
    }

    #[test]
    fn parse_destination_invalid_at_only() {
        assert!(Destination::parse("@host").is_err());
    }

    #[test]
    fn parse_destination_invalid_colon_only() {
        assert!(Destination::parse(":2222").is_err());
    }

    #[test]
    fn parse_destination_ipv6_bracketed() {
        let d = Destination::parse("[::1]").unwrap();
        assert_eq!(d.user, None);
        assert_eq!(d.host, "::1");
        assert_eq!(d.port, None);
    }

    #[test]
    fn parse_destination_ipv6_bracketed_port() {
        let d = Destination::parse("[::1]:2222").unwrap();
        assert_eq!(d.user, None);
        assert_eq!(d.host, "::1");
        assert_eq!(d.port, Some(2222));
    }

    #[test]
    fn parse_destination_ipv6_user_bracketed_port() {
        let d = Destination::parse("user@[fe80::1]:22").unwrap();
        assert_eq!(d.user.as_deref(), Some("user"));
        assert_eq!(d.host, "fe80::1");
        assert_eq!(d.port, Some(22));
    }

    #[test]
    fn parse_destination_bare_ipv6() {
        let d = Destination::parse("::1").unwrap();
        assert_eq!(d.user, None);
        assert_eq!(d.host, "::1");
        assert_eq!(d.port, None);
    }

    #[test]
    fn parse_destination_bare_ipv6_with_scope() {
        let d = Destination::parse("fe80::1").unwrap();
        assert_eq!(d.user, None);
        assert_eq!(d.host, "fe80::1");
        assert_eq!(d.port, None);
    }

    #[test]
    fn parse_destination_ipv6_unclosed_bracket() {
        assert!(Destination::parse("[::1").is_err());
    }

    #[test]
    fn tunnel_command_default_opts() {
        let dest = Destination::parse("user@host").unwrap();
        let cmd = tunnel_command(
            &dest,
            Path::new("/tmp/local.sock"),
            "/run/user/1000/gritty/ctl.sock",
            &[],
            false,
            false,
            30,
        );
        let args: Vec<_> =
            cmd.as_std().get_args().map(|a| a.to_string_lossy().to_string()).collect();
        // From base_ssh_args
        assert!(args.contains(&"ConnectTimeout=30".to_string()));
        assert!(args.contains(&"BatchMode=yes".to_string()));
        // From TUNNEL_SSH_OPTS
        assert!(args.contains(&"ServerAliveInterval=3".to_string()));
        assert!(args.contains(&"StreamLocalBindUnlink=yes".to_string()));
        assert!(args.contains(&"ExitOnForwardFailure=yes".to_string()));
        assert!(!args.contains(&"ControlPath=none".to_string()));
        assert!(args.contains(&"ForwardAgent=no".to_string()));
        assert!(args.contains(&"ForwardX11=no".to_string()));
        // Tunnel flags and forward. Mux (non-isolated) mode keeps the remote
        // sleep so the mux client's lifetime tracks the forward.
        assert!(!args.contains(&"-N".to_string()));
        assert!(args.contains(&"-T".to_string()));
        assert!(args.contains(&"/tmp/local.sock:/run/user/1000/gritty/ctl.sock".to_string()));
        assert!(args.contains(&"user@host".to_string()));
        assert!(args.contains(&"exec sleep 2147483647".to_string()));
    }

    #[test]
    fn tunnel_command_extra_opts() {
        let dest = Destination::parse("host:2222").unwrap();
        let cmd = tunnel_command(
            &dest,
            Path::new("/tmp/local.sock"),
            "/tmp/remote.sock",
            &["ProxyJump=bastion".to_string()],
            false,
            false,
            30,
        );
        let args: Vec<_> =
            cmd.as_std().get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert!(args.contains(&"ProxyJump=bastion".to_string()));
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"2222".to_string()));
    }

    #[test]
    fn tunnel_command_isolate_control_path() {
        let dest = Destination::parse("host").unwrap();
        let cmd = tunnel_command(
            &dest,
            Path::new("/tmp/local.sock"),
            "/tmp/remote.sock",
            &[],
            false,
            true,
            30,
        );
        let args: Vec<_> =
            cmd.as_std().get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert!(args.contains(&"ControlPath=none".to_string()));
        // Isolated (default) path uses -N -- no remote sleep to leak across
        // half-open drops.
        assert!(args.contains(&"-N".to_string()));
        assert!(!args.iter().any(|a| a.contains("sleep")));
    }

    #[test]
    fn local_socket_path_format() {
        // With hostname-based naming, connect uses just the host part
        let path = local_socket_path("devbox");
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "connect-devbox.sock");

        let path = local_socket_path("example.com");
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "connect-example.com.sock");

        // Custom name override
        let path = local_socket_path("myproject");
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "connect-myproject.sock");
    }

    #[test]
    fn connect_pid_path_format() {
        let path = connect_pid_path("devbox");
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "connect-devbox.pid");

        let path = connect_pid_path("example.com");
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "connect-example.com.pid");
    }

    #[test]
    fn ssh_dest_with_user() {
        let d = Destination::parse("alice@example.com").unwrap();
        assert_eq!(d.ssh_dest(), "alice@example.com");
    }

    #[test]
    fn ssh_dest_without_user() {
        let d = Destination::parse("example.com").unwrap();
        assert_eq!(d.ssh_dest(), "example.com");
    }

    #[test]
    fn port_args_with_port() {
        let d = Destination::parse("host:9999").unwrap();
        assert_eq!(d.port_args(), vec!["-p", "9999"]);
    }

    #[test]
    fn port_args_without_port() {
        let d = Destination::parse("host").unwrap();
        assert!(d.port_args().is_empty());
    }

    #[test]
    fn shell_quote_simple() {
        // Safe strings pass through unquoted
        assert_eq!(shell_quote("hello"), "hello");
        assert_eq!(shell_quote("-N"), "-N");
        // shlex quotes some chars the old impl didn't (=, @, :, $), which is correct
        let q = shell_quote("ServerAliveInterval=3");
        assert!(q.contains("ServerAliveInterval") && q.contains("3"));
        let q = shell_quote("user@host");
        assert!(q.contains("user") && q.contains("host"));
    }

    #[test]
    fn shell_quote_needs_quoting() {
        let q = shell_quote("hello world");
        assert!(q.starts_with('\'') || q.starts_with('"'));
        assert!(q.contains("hello world"));
        assert_eq!(shell_quote(""), "''");
        let q = shell_quote("it's");
        assert!(q.contains("it") && q.contains("s"));
    }

    #[test]
    fn shell_quote_remote_cmd() {
        // The wrapped remote command contains spaces, quotes, semicolons —
        // must be single-quoted so $HOME expands on the remote side.
        let cmd = format!("PATH=\"{REMOTE_PATH_PREFIX}\"; gritty socket-path");
        let quoted = shell_quote(&cmd);
        assert!(quoted.starts_with('\''));
        assert!(quoted.ends_with('\''));
    }

    #[test]
    fn format_command_tunnel() {
        let dest = Destination::parse("user@host").unwrap();
        let cmd = tunnel_command(
            &dest,
            Path::new("/tmp/local.sock"),
            "$REMOTE_SOCK",
            &[],
            true,
            false,
            30,
        );
        let formatted = format_command(&cmd);
        assert!(formatted.contains("ServerAliveInterval=3"));
        assert!(!formatted.contains("ControlPath=none"));
        assert!(formatted.contains("ForwardAgent=no"));
        assert!(formatted.contains("-T"));
        assert!(formatted.contains("sleep 2147483647"));
        // Forward arg references $REMOTE_SOCK unquoted (no spaces, $ is safe)
        assert!(formatted.contains("/tmp/local.sock:$REMOTE_SOCK"));
        assert!(formatted.contains("user@host"));
    }

    #[test]
    fn format_command_remote_exec() {
        let dest = Destination::parse("user@host:2222").unwrap();
        let cmd = remote_exec_command(&dest, "gritty socket-path", &[], true, 30);
        let formatted = format_command(&cmd);
        assert!(formatted.starts_with("ssh "));
        assert!(formatted.contains("-p 2222"));
        assert!(formatted.contains("ConnectTimeout=30"));
        assert!(formatted.contains("user@host"));
        // The wrapped command should be single-quoted (contains spaces)
        assert!(formatted.contains(&format!("PATH=\"{REMOTE_PATH_PREFIX}\"")));
    }

    #[test]
    fn format_command_remote_exec_with_extra_opts() {
        let dest = Destination::parse("user@host").unwrap();
        let cmd = remote_exec_command(
            &dest,
            REMOTE_ENSURE_CMD,
            &["ProxyJump=bastion".to_string()],
            true,
            30,
        );
        let formatted = format_command(&cmd);
        assert!(formatted.contains("ProxyJump=bastion"));
        assert!(formatted.contains("gritty socket-path"));
        assert!(formatted.contains("gritty server"));
    }

    #[test]
    fn base_ssh_args_foreground() {
        let dest = Destination::parse("user@host:2222").unwrap();
        let args = base_ssh_args(&dest, &["ProxyJump=bastion".into()], true, 30);
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"2222".to_string()));
        assert!(args.contains(&"ProxyJump=bastion".to_string()));
        assert!(args.contains(&"ConnectTimeout=30".to_string()));
        assert!(!args.contains(&"BatchMode=yes".to_string()));
    }

    #[test]
    fn preflight_failure_quotes_ssh_and_matches_the_remedy_to_it() {
        let cmd = "ssh -o 'ProxyJump=bastion' devbox";

        let m = preflight_failure(
            "devbox",
            "ssh: Could not resolve hostname devbox: nodename nor servname provided, or not known\n",
            cmd,
        );
        assert!(
            m.starts_with("ssh to devbox failed: ssh: Could not resolve hostname devbox"),
            "{m}"
        );
        assert!(
            m.contains("check the connection by hand: ssh -o 'ProxyJump=bastion' devbox"),
            "{m}"
        );

        let m = preflight_failure("devbox", "Host key verification failed.\r\n", cmd);
        assert!(m.contains("failed: Host key verification failed."), "{m}");
        assert!(m.contains("accept the host key once, then retry: ssh -o"), "{m}");

        // ssh prints a banner first; the last line is the diagnosis.
        let m = preflight_failure(
            "u@devbox",
            "Welcome banner\n\nu@devbox: Permission denied (publickey).\n",
            cmd,
        );
        assert!(m.contains("failed: u@devbox: Permission denied (publickey)."), "{m}");
        assert!(m.contains("without a password"), "{m}");
        assert!(!m.contains("Welcome banner"), "{m}");

        let m = preflight_failure("devbox", "", cmd);
        assert!(m.contains("ssh exited without a diagnostic"), "{m}");
        // The old text blamed prompts and pointed at --foreground regardless
        // of the cause; neither survives.
        assert!(!m.contains("--foreground") && !m.contains("non-interactively"), "{m}");
    }

    #[test]
    fn base_ssh_args_background() {
        let dest = Destination::parse("host").unwrap();
        let args = base_ssh_args(&dest, &[], false, 30);
        assert!(args.contains(&"ConnectTimeout=30".to_string()));
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(!args.contains(&"-p".to_string()));
    }

    #[test]
    fn base_ssh_args_zero_timeout() {
        let dest = Destination::parse("host").unwrap();
        let args = base_ssh_args(&dest, &[], false, 0);
        assert!(!args.iter().any(|a| a.starts_with("ConnectTimeout")));
        assert!(args.contains(&"BatchMode=yes".to_string()));
    }

    #[test]
    fn socket_wait_deadline_values() {
        assert_eq!(socket_wait_deadline(0), Duration::from_secs(60));
        assert_eq!(socket_wait_deadline(30), Duration::from_secs(40));
        assert_eq!(socket_wait_deadline(3), Duration::from_secs(15));
    }

    // -----------------------------------------------------------------------
    // Lockfile and tunnel lifecycle tests
    // -----------------------------------------------------------------------

    #[test]
    fn connect_lock_path_format() {
        let path = connect_lock_path("devbox");
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "connect-devbox.lock");
    }

    #[test]
    fn connect_dest_path_format() {
        let path = connect_dest_path("devbox");
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "connect-devbox.dest");
    }

    #[test]
    fn acquire_and_probe_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("test.lock");

        // Lock not held initially (file doesn't exist)
        assert!(!is_lock_held(&lock_path));

        // Acquire the lock
        let _fd = try_acquire_lock(&lock_path).unwrap();

        // Now it should be held
        assert!(is_lock_held(&lock_path));

        // Drop the lock
        drop(_fd);

        // Should be free again
        assert!(!is_lock_held(&lock_path));
    }

    #[test]
    fn probe_stale_no_files() {
        // No files at all → stale
        let status = probe_tunnel_status("nonexistent-test-tunnel-xyz");
        assert_eq!(status, TunnelStatus::Stale);
    }

    #[test]
    fn cleanup_stale_files_removes_all() {
        let _dir = tempfile::tempdir().unwrap();
        // We can't easily override socket_dir(), so test that cleanup_stale_files
        // at least doesn't panic on nonexistent files
        cleanup_stale_files("nonexistent-cleanup-test-xyz");
        // No panic = success
    }

    #[test]
    fn lock_identity_detects_replaced_inode() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("test.lock");

        // Supervisor A acquires the lock.
        let a = try_acquire_lock(&lock_path).unwrap();
        let a_id = LockIdentity::of_held(&a).unwrap();
        assert!(a_id.matches_path(&lock_path), "A should own the path it just created");
        assert!(lock_still_owned(Some(a_id), &lock_path));

        // Someone unlinks the lock path out from under A (the root-cause
        // scenario: external rm, /tmp sweeper, or a pre-fix racy cleanup).
        std::fs::remove_file(&lock_path).unwrap();
        assert!(!a_id.matches_path(&lock_path), "A's inode is gone; it no longer owns the path");
        assert!(!lock_still_owned(Some(a_id), &lock_path));

        // Supervisor B acquires a *fresh* inode at the same path.
        let b = try_acquire_lock(&lock_path).unwrap();
        let b_id = LockIdentity::of_held(&b).unwrap();
        assert_ne!(a_id, b_id, "fresh O_CREAT must produce a different inode");
        assert!(!a_id.matches_path(&lock_path), "A still does not own the path");
        assert!(b_id.matches_path(&lock_path), "B is the real owner");

        // The critical invariant: A dropping must not disturb B's lock file.
        // ConnectGuard::drop gates `remove_file` on `matches_path`, so A's
        // drop is a no-op here and B's lock file survives.
        assert!(is_lock_held(&lock_path), "B's flock is observable via the path");
        drop(a);
        assert!(is_lock_held(&lock_path), "B's flock must survive A releasing its ghost lock");
        drop(b);
        assert!(!is_lock_held(&lock_path));
    }

    #[test]
    fn lock_still_owned_treats_unknown_as_owned() {
        // A failed startup fstat must not cause the supervisor to self-destruct.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("never-created.lock");
        assert!(lock_still_owned(None, &missing));
    }

    /// Age a file into /tmp-sweeper territory.
    fn age_file(path: &Path) {
        let old = std::time::SystemTime::now() - Duration::from_secs(7 * 24 * 60 * 60);
        let old_times = std::fs::FileTimes::new().set_accessed(old).set_modified(old);
        std::fs::OpenOptions::new().write(true).open(path).unwrap().set_times(old_times).unwrap();
        let before = std::fs::metadata(path).unwrap().modified().unwrap();
        assert!(before <= old + Duration::from_secs(1));
    }

    fn mtime_age(path: &Path) -> Duration {
        let mtime = std::fs::metadata(path).unwrap().modified().unwrap();
        std::time::SystemTime::now().duration_since(mtime).unwrap_or_default()
    }

    #[test]
    fn refresh_mtimes_bumps_timestamps_without_disturbing_flock() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("test.lock");

        let held = try_acquire_lock(&lock_path).unwrap();
        assert!(is_lock_held(&lock_path));
        age_file(&lock_path);

        refresh_mtimes(std::slice::from_ref(&lock_path));

        let age = mtime_age(&lock_path);
        assert!(age < Duration::from_secs(60), "mtime should be ~now, got age {age:?}");
        // Second open+close for the touch must not have released the flock.
        assert!(is_lock_held(&lock_path), "refresh must not disturb the held flock");
        drop(held);
    }

    #[test]
    fn refresh_mtimes_touches_every_present_file_and_skips_missing() {
        let dir = tempfile::tempdir().unwrap();
        let present: Vec<PathBuf> =
            ["a.pid", "b.info", "c.dest"].iter().map(|n| dir.path().join(n)).collect();
        for p in &present {
            std::fs::write(p, "x").unwrap();
            age_file(p);
        }
        let mut paths = present.clone();
        paths.insert(1, dir.path().join("absent.ssh-opts"));

        refresh_mtimes(&paths);

        for p in &present {
            let age = mtime_age(p);
            assert!(age < Duration::from_secs(60), "{}: age {age:?}", p.display());
            assert_eq!(std::fs::read_to_string(p).unwrap(), "x", "touch must not truncate");
        }
        assert!(!dir.path().join("absent.ssh-opts").exists(), "touch must not create files");
    }

    #[test]
    fn mismatch_message_distinguishes_refusing_from_ignoring() {
        assert_eq!(mismatch_message(23, 23, false), None);
        assert_eq!(mismatch_message(23, 23, true), None);
        let refused = mismatch_message(22, 23, false).unwrap();
        assert!(refused.contains("v22") && refused.contains("v23"), "{refused}");
        assert!(refused.contains("--ignore-version-mismatch"), "{refused}");
        let ignored = mismatch_message(22, 23, true).unwrap();
        assert!(ignored.contains("anyway"), "{ignored}");
        assert!(!ignored.contains("pass --ignore"), "must not suggest the flag in use: {ignored}");
    }

    #[test]
    fn respawn_is_immediate_when_the_socket_file_is_gone_else_after_strikes() {
        // Missing file: definitive, regardless of the strike count.
        assert!(respawn_now(false, 0));
        // App-layer failures accumulate strikes first.
        assert!(!respawn_now(true, 0));
        assert!(!respawn_now(true, PROBE_FAILURES_BEFORE_RESPAWN - 1));
        assert!(respawn_now(true, PROBE_FAILURES_BEFORE_RESPAWN));
    }

    #[test]
    fn sweeper_exposed_sidecars_covers_every_write_once_file() {
        let exts: Vec<String> = sweeper_exposed_sidecars("devbox")
            .iter()
            .map(|p| {
                let name = p.file_name().unwrap().to_str().unwrap();
                assert!(name.starts_with("connect-devbox."), "{name}");
                name["connect-devbox.".len()..].to_string()
            })
            .collect();
        for ext in ["lock", "pid", "info", "dest", "ssh-opts", "remote-sock", "log", "out"] {
            assert!(exts.iter().any(|e| e == ext), "missing .{ext} in {exts:?}");
        }
        // The socket is recreated on every respawn (and sweepers skip
        // sockets); the kick file is a transient client nudge. Neither
        // belongs in the keep-fresh set.
        assert!(!exts.iter().any(|e| e == "sock" || e == "kick"), "{exts:?}");
    }

    #[test]
    fn bail_guard_removes_leaked_lock_file() {
        // A tunnel-create that bails before ConnectGuard exists must not leave
        // its lock file behind as a ghost lock.
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("connect-leak.lock");
        let fd = try_acquire_lock(&lock_path).unwrap();
        let identity = LockIdentity::of_held(&fd);
        {
            let _bail = LockFileBailGuard {
                name: "t".into(),
                lock_path: lock_path.clone(),
                identity,
                armed: true,
            };
            // Simulate the early `?` return: the bail guard drops first (while
            // the flock is still held), then the Flock.
        }
        assert!(!lock_path.exists(), "armed bail guard must remove the leaked lock file");
        drop(fd);
    }

    #[test]
    fn bail_guard_disarmed_leaves_lock_file() {
        // Once ConnectGuard takes over, the bail guard must be inert.
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("connect-ok.lock");
        let fd = try_acquire_lock(&lock_path).unwrap();
        let identity = LockIdentity::of_held(&fd);
        {
            let mut bail = LockFileBailGuard {
                name: "t".into(),
                lock_path: lock_path.clone(),
                identity,
                armed: true,
            };
            bail.disarm();
        }
        assert!(lock_path.exists(), "disarmed bail guard must leave the lock file alone");
        drop(fd);
    }

    #[test]
    fn bail_guard_spares_a_racers_fresh_lock() {
        // If the lock file was replaced by another supervisor's inode before we
        // bail, the bail guard must not yank the racer's fresh lock.
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("connect-race.lock");

        let ours = try_acquire_lock(&lock_path).unwrap();
        let our_id = LockIdentity::of_held(&ours);

        // A racer replaces the path with a brand-new inode.
        std::fs::remove_file(&lock_path).unwrap();
        let theirs = try_acquire_lock(&lock_path).unwrap();

        {
            let _bail = LockFileBailGuard {
                name: "t".into(),
                lock_path: lock_path.clone(),
                identity: our_id,
                armed: true,
            };
        }
        assert!(
            is_lock_held(&lock_path),
            "bail guard must not remove a lock file it no longer owns"
        );
        drop(theirs);
        drop(ours);
    }

    #[test]
    fn cleanup_if_unheld_skips_live_lock() {
        // Use the real socket_dir() so the connect_*_path helpers line up;
        // pick a name that can't collide with a real tunnel.
        let name = "test-cleanup-live-xyz";
        let lock_path = connect_lock_path(name);
        let pid_path = connect_pid_path(name);
        let _ = std::fs::create_dir_all(lock_path.parent().unwrap());
        std::fs::write(&pid_path, "1").unwrap();
        let lock = try_acquire_lock(&lock_path).unwrap();

        // A live supervisor holds the flock -- cleanup must refuse.
        assert!(!cleanup_if_unheld(name));
        assert!(lock_path.exists(), "live lock file must not be removed");
        assert!(pid_path.exists(), "sidecar files of a live supervisor must not be removed");

        // Once the lock is released, cleanup proceeds.
        drop(lock);
        assert!(cleanup_if_unheld(name));
        assert!(!lock_path.exists());
        assert!(!pid_path.exists());
    }

    #[test]
    fn enumerate_tunnels_empty_dir() {
        // If socket dir doesn't have any lock files, should return empty
        // This tests the function doesn't crash on various filesystem states
        let names = enumerate_tunnels();
        // We can't control what's in socket_dir during tests, but at minimum
        // the function should not panic
        let _ = names;
    }

    #[test]
    fn connection_socket_path_matches_local() {
        let public_path = connection_socket_path("myhost");
        let internal_path = local_socket_path("myhost");
        assert_eq!(public_path, internal_path);
    }

    // -----------------------------------------------------------------------
    // tunnel_monitor tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn tunnel_monitor_non_transient_exit() {
        let child = Command::new("sh").arg("-c").arg("exit 1").spawn().unwrap();
        let dest = Destination::parse("fake-host-test").unwrap();
        let stop = tokio_util::sync::CancellationToken::new();

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            tunnel_monitor(
                child,
                dest,
                PathBuf::from("/tmp/nonexistent.sock"),
                String::new(),
                vec![],
                false,
                true,
                false,
                30,
                PathBuf::from("/tmp/nonexistent.lock"),
                None,
                PathBuf::from("/tmp/nonexistent.kick"),
                vec![],
                stop,
            ),
        )
        .await;

        assert!(result.is_ok(), "monitor should return quickly on non-transient exit");
    }

    #[tokio::test]
    async fn tunnel_monitor_cancellation() {
        let child = Command::new("sleep").arg("60").spawn().unwrap();
        let dest = Destination::parse("fake-host-test").unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        let stop_clone = stop.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop_clone.cancel();
        });

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            tunnel_monitor(
                child,
                dest,
                PathBuf::from("/tmp/nonexistent.sock"),
                String::new(),
                vec![],
                false,
                true,
                false,
                30,
                PathBuf::from("/tmp/nonexistent.lock"),
                None,
                PathBuf::from("/tmp/nonexistent.kick"),
                vec![],
                stop,
            ),
        )
        .await;

        assert!(result.is_ok(), "monitor should return after cancellation");
    }

    #[tokio::test]
    async fn tunnel_monitor_transient_exit_checks_cancellation() {
        // Child exits with 255 (transient). Monitor sleeps 1s then checks cancellation.
        let child = Command::new("sh").arg("-c").arg("exit 255").spawn().unwrap();
        let dest = Destination::parse("fake-host-test").unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        let stop_clone = stop.clone();

        // Cancel during the 1s sleep between exit and respawn attempt
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            stop_clone.cancel();
        });

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            tunnel_monitor(
                child,
                dest,
                PathBuf::from("/tmp/nonexistent.sock"),
                String::new(),
                vec![],
                false,
                true,
                false,
                30,
                PathBuf::from("/tmp/nonexistent.lock"),
                None,
                PathBuf::from("/tmp/nonexistent.kick"),
                vec![],
                stop,
            ),
        )
        .await;

        assert!(result.is_ok(), "monitor should return after cancellation during sleep");
    }

    // -----------------------------------------------------------------------
    // wait_for_socket tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn wait_for_socket_succeeds_after_delay() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("delayed.sock");
        let sock_path_clone = sock_path.clone();

        // Bind the socket after 500ms
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _listener = tokio::net::UnixListener::bind(&sock_path_clone).unwrap();
            // Keep listener alive
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let result = wait_for_socket(&sock_path, Duration::from_secs(5)).await;
        assert!(result.is_ok(), "should successfully connect");
    }

    #[tokio::test]
    async fn wait_for_socket_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("never.sock");
        let err = wait_for_socket(&sock_path, Duration::from_secs(1)).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("timed out after 1s"), "msg: {msg}");
        assert!(msg.contains("not found") || msg.contains("No such file"), "msg: {msg}");
    }

    // -----------------------------------------------------------------------
    // classify_exit / respawn_sleep / double_backoff (pure helpers)
    // -----------------------------------------------------------------------

    /// Build an `ExitStatus` with a given exit code (Unix wait status
    /// encoding: exit code in bits 8..=15).
    fn status_with_code(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    /// Build an `ExitStatus` that reports death-by-signal (signal in
    /// bits 0..=6 of the wait status).
    fn status_killed_by_signal(signal: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(signal)
    }

    #[test]
    fn classify_exit_ssh_255_is_transient() {
        assert_eq!(classify_exit(status_with_code(255)), ExitClass::Transient);
    }

    #[test]
    fn classify_exit_local_signal_kill_is_transient() {
        // code() == None -- typical of our own child.kill() after probe fail
        assert_eq!(classify_exit(status_killed_by_signal(9)), ExitClass::Transient);
        assert_eq!(classify_exit(status_killed_by_signal(15)), ExitClass::Transient);
    }

    #[test]
    fn classify_exit_remote_signal_range_is_transient() {
        // ssh reports remote signal death as 128 + signum
        for code in 128..=159 {
            assert_eq!(
                classify_exit(status_with_code(code)),
                ExitClass::Transient,
                "code {code} should be transient"
            );
        }
    }

    #[test]
    fn classify_exit_auth_config_codes_are_nontransient() {
        // Genuine failures we don't want to retry-hammer
        for code in [1, 2, 5, 127, 160, 254] {
            assert_eq!(
                classify_exit(status_with_code(code)),
                ExitClass::NonTransient,
                "code {code} should be non-transient"
            );
        }
    }

    #[test]
    fn respawn_sleep_resets_after_healthy_child() {
        // Child lived 45s > HEALTHY_CHILD_THRESHOLD (30s): sleep resets to MIN
        let sleep = respawn_sleep(Duration::from_secs(16), Duration::from_secs(45));
        assert_eq!(sleep, MIN_RESPAWN_BACKOFF);
    }

    #[test]
    fn respawn_sleep_keeps_growing_after_unhealthy_child() {
        let sleep = respawn_sleep(Duration::from_secs(8), Duration::from_secs(5));
        assert_eq!(sleep, Duration::from_secs(8));
    }

    #[test]
    fn respawn_sleep_threshold_is_inclusive() {
        // exactly HEALTHY_CHILD_THRESHOLD: counts as healthy
        let sleep = respawn_sleep(Duration::from_secs(16), HEALTHY_CHILD_THRESHOLD);
        assert_eq!(sleep, MIN_RESPAWN_BACKOFF);
        // just under threshold: unhealthy, keeps current backoff
        let sleep = respawn_sleep(
            Duration::from_secs(16),
            HEALTHY_CHILD_THRESHOLD - Duration::from_millis(1),
        );
        assert_eq!(sleep, Duration::from_secs(16));
    }

    #[test]
    fn double_backoff_doubles_and_caps() {
        assert_eq!(double_backoff(MIN_RESPAWN_BACKOFF), Duration::from_secs(2));
        assert_eq!(double_backoff(Duration::from_secs(8)), Duration::from_secs(16));
        assert_eq!(double_backoff(MAX_RESPAWN_BACKOFF), MAX_RESPAWN_BACKOFF);
    }

    #[test]
    fn double_backoff_climbs_from_zero() {
        // The we_killed path sleeps for ZERO; the backoff must still advance
        // to a full MIN step, not collapse to zero (the divergence that the
        // discarded next_backoff second return would have reintroduced).
        assert_eq!(double_backoff(Duration::ZERO), Duration::from_secs(2));
    }

    #[test]
    fn suspend_jump_requires_wall_ahead_of_monotonic() {
        let mono = Duration::from_secs(10);
        // Clocks agree (or wall behind, post-NTP-step): no jump.
        assert!(!suspend_jump(mono, mono));
        assert!(!suspend_jump(mono, Duration::from_secs(8)));
        // Gap at exactly the threshold: not yet a jump (must exceed).
        assert!(!suspend_jump(mono, mono + SUSPEND_JUMP_THRESHOLD));
        // Gap past the threshold: the process was frozen.
        assert!(suspend_jump(mono, mono + SUSPEND_JUMP_THRESHOLD + Duration::from_millis(1)));
        // A lid-close spanning a child's whole run: hours of wall, seconds of mono.
        assert!(suspend_jump(Duration::from_secs(11), Duration::from_secs(4 * 3600)));
    }

    #[test]
    fn kick_path_survives_dotted_tunnel_names() {
        // Tunnel names may contain dots; the sidecar extension is whatever
        // follows the last one.
        let kick = connect_kick_path("fate.x.pattern.net");
        assert_eq!(kick.file_name().unwrap().to_str().unwrap(), "connect-fate.x.pattern.net.kick");
    }

    // -----------------------------------------------------------------------
    // backoff_wait
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn backoff_wait_serves_full_sleep() {
        let dir = tempfile::tempdir().unwrap();
        let kick = dir.path().join("connect-t.kick");
        let stop = tokio_util::sync::CancellationToken::new();
        let net = crate::net_watch::NetWatcher::spawn();
        let outcome = backoff_wait(Duration::from_millis(100), &stop, &net, &kick).await;
        assert_eq!(outcome, WaitOutcome::Elapsed);
    }

    #[tokio::test]
    async fn backoff_wait_consumes_kick_and_returns_early() {
        let dir = tempfile::tempdir().unwrap();
        let kick = dir.path().join("connect-t.kick");
        std::fs::write(&kick, b"").unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        let net = crate::net_watch::NetWatcher::spawn();
        // Kick is noticed on the SUSPEND_POLL tick (2s), well inside a 30s sleep.
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            backoff_wait(Duration::from_secs(30), &stop, &net, &kick),
        )
        .await
        .expect("kick should cut the wait short");
        assert_eq!(outcome, WaitOutcome::Kicked);
        assert!(!kick.exists(), "kick file must be consumed");
    }

    #[tokio::test]
    async fn backoff_wait_returns_on_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let kick = dir.path().join("connect-t.kick");
        let stop = tokio_util::sync::CancellationToken::new();
        let net = crate::net_watch::NetWatcher::spawn();
        let stop_clone = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop_clone.cancel();
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            backoff_wait(Duration::from_secs(30), &stop, &net, &kick),
        )
        .await
        .expect("cancellation should end the wait");
        assert_eq!(outcome, WaitOutcome::Cancelled);
    }

    #[tokio::test]
    async fn backoff_wait_recognizes_the_end_of_an_outage_that_began_earlier() {
        let dir = tempfile::tempdir().unwrap();
        let kick = dir.path().join("connect-t.kick");
        let stop = tokio_util::sync::CancellationToken::new();
        let net = crate::net_watch::NetWatcher::spawn();
        // The monitor loop consumes the report that the path went down.
        net.report(2);
        net.changed().await;
        // The path comes back.
        net.report(1);
        let outcome = backoff_wait(Duration::from_secs(5), &stop, &net, &kick).await;
        assert_eq!(outcome, WaitOutcome::NetRecovered);
    }

    #[tokio::test]
    async fn backoff_wait_ignores_path_changes_without_an_outage() {
        let dir = tempfile::tempdir().unwrap();
        let kick = dir.path().join("connect-t.kick");
        let stop = tokio_util::sync::CancellationToken::new();
        let net = crate::net_watch::NetWatcher::spawn();
        net.report(1);
        let outcome = backoff_wait(Duration::from_millis(100), &stop, &net, &kick).await;
        assert_eq!(outcome, WaitOutcome::Elapsed);
    }

    // --- quick retries of an unreachable host -----------------------------

    #[test]
    fn classify_ssh_stderr_separates_unreachable_from_the_rest() {
        for unreachable in [
            "ssh: connect to host devbox port 22: Network is unreachable",
            "ssh: connect to host devbox port 22: Operation timed out\r\n",
            "ssh: Could not resolve hostname devbox: nodename nor servname provided, or not known",
            "ssh: connect to host jump port 22: No route to host\r\n\
             Connection closed by UNKNOWN port 65535",
        ] {
            assert_eq!(classify_ssh_stderr(unreachable), SshFailure::Unreachable, "{unreachable}");
        }
        for other in [
            "",
            "u@devbox: Permission denied (publickey).",
            "sign_and_send_pubkey: signing failed for ED25519: agent refused operation",
            "Received disconnect from 10.0.0.1 port 22:2: Too many authentication failures",
            "Connection closed by 10.0.0.1 port 22",
        ] {
            assert_eq!(classify_ssh_stderr(other), SshFailure::Other, "{other}");
        }
    }

    fn monitor_state_at_max_backoff() -> MonitorState {
        MonitorState {
            remote_sock: String::new(),
            backoff: MAX_RESPAWN_BACKOFF,
            last_healthy: None,
            net_probe_at: None,
            we_killed: false,
            network_retry_until: None,
        }
    }

    #[test]
    fn a_wake_or_a_recovered_path_retries_fast_but_keeps_the_climb() {
        let climbing = RespawnWait::Climbing(MAX_RESPAWN_BACKOFF);
        for outcome in [WaitOutcome::Wake, WaitOutcome::NetRecovered] {
            let mut ms = monitor_state_at_max_backoff();
            ms.finish_wait(climbing, outcome);
            let quick = ms.wait_after(SshFailure::Unreachable, ms.backoff);
            assert_eq!(quick, RespawnWait::NetworkRetry);
            ms.finish_wait(quick, WaitOutcome::Elapsed);
            // The network is up, but the agent of a locked screen won't sign.
            assert_eq!(ms.wait_after(SshFailure::Other, ms.backoff), climbing);
        }
    }

    #[test]
    fn an_unreachable_host_climbs_outside_the_retry_window() {
        let mut ms = monitor_state_at_max_backoff();
        let climbing = RespawnWait::Climbing(MAX_RESPAWN_BACKOFF);
        assert_eq!(ms.wait_after(SshFailure::Unreachable, ms.backoff), climbing);
        ms.network_retry_until = Some(Instant::now());
        assert_eq!(ms.wait_after(SshFailure::Unreachable, ms.backoff), climbing);
    }

    // --- ensure_remote_ready output parsing -------------------------------

    #[test]
    fn parse_ensure_remote_two_lines() {
        let (sock, ver) = parse_ensure_remote_output("/run/user/1000/gritty/ctl.sock\n20").unwrap();
        assert_eq!(sock, "/run/user/1000/gritty/ctl.sock");
        assert_eq!(ver, Some(20));
    }

    #[test]
    fn parse_ensure_remote_socket_only() {
        // Older remotes that don't emit a version line.
        let (sock, ver) = parse_ensure_remote_output("/tmp/gritty/ctl.sock").unwrap();
        assert_eq!(sock, "/tmp/gritty/ctl.sock");
        assert_eq!(ver, None);
    }

    #[test]
    fn parse_ensure_remote_garbage_version_ignored() {
        let (sock, ver) = parse_ensure_remote_output("/tmp/ctl.sock\nnot-a-number").unwrap();
        assert_eq!(sock, "/tmp/ctl.sock");
        assert_eq!(ver, None);
    }

    #[test]
    fn parse_ensure_remote_empty_fails() {
        let err = parse_ensure_remote_output("").unwrap_err();
        assert!(err.to_string().contains("empty socket path"), "{err}");
    }

    #[test]
    fn parse_ensure_remote_err_line_surfaces_reason() {
        let out = "/run/user/1000/gritty/ctl.sock\n20\nERR:error: protocol version mismatch: local=20 remote=19; run `gritty restart`";
        let err = parse_ensure_remote_output(out).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("protocol version mismatch"), "{msg}");
        assert!(msg.contains("gritty restart"), "{msg}");
        assert!(msg.contains("remote daemon is unusable"), "{msg}");
    }

    #[test]
    fn parse_ensure_remote_err_line_with_no_reason() {
        let err = parse_ensure_remote_output("/tmp/ctl.sock\n20\nERR:").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("remote daemon is unusable"), "{msg}");
        // Don't emit a dangling colon when the reason is empty.
        assert!(!msg.contains(": \n"), "{msg}");
    }

    #[test]
    fn parse_ensure_remote_trailing_non_err_line_ignored() {
        // A spurious third line without the ERR: prefix should not be treated
        // as an error -- it's probably a shell profile leaking into stdout.
        let (sock, ver) = parse_ensure_remote_output("/tmp/ctl.sock\n20\nsome noise").unwrap();
        assert_eq!(sock, "/tmp/ctl.sock");
        assert_eq!(ver, Some(20));
    }

    #[test]
    fn parse_ensure_remote_err_first_line_fails() {
        // remote_exec trims the whole stdout, so when `gritty socket-path`
        // fails on the remote the two leading empty echo lines collapse and
        // the ERR: line floats to the top. This must never parse as a socket
        // path -- it once did, and the supervisor looped on
        // `ssh -L ...:ERR:` ("Bad local forwarding specification").
        let err = parse_ensure_remote_output("ERR:socket-path exploded").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("socket-path exploded"), "{msg}");
    }

    #[test]
    fn parse_ensure_remote_bare_err_fails() {
        let err = parse_ensure_remote_output("ERR:").unwrap_err();
        assert!(err.to_string().contains("remote daemon is unusable"), "{err}");
    }

    #[test]
    fn parse_ensure_remote_relative_sock_fails() {
        // Shell-profile noise on stdout must not become an ssh -L target.
        let err = parse_ensure_remote_output("Welcome to zsh!\n20").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid socket path"), "{msg}");
        assert!(msg.contains("Welcome to zsh!"), "{msg}");
    }

    // --- ssh .out forward-error extraction ---------------------------------

    #[test]
    fn forward_error_line_finds_most_recent() {
        let out = "debug1: something\n\
                   channel 2: open failed: connect failed: No such file or directory\n\
                   debug1: more noise\n\
                   channel 3: open failed: connect failed: Connection refused\n";
        assert_eq!(
            last_forward_error_line(out).unwrap(),
            "channel 3: open failed: connect failed: Connection refused"
        );
    }

    #[test]
    fn forward_error_line_matches_bad_forward_spec() {
        let out = "Bad local forwarding specification '/x/connect-h.sock:ERR:'\n";
        assert!(last_forward_error_line(out).unwrap().starts_with("Bad local forwarding"));
    }

    #[test]
    fn forward_error_line_none_when_clean() {
        assert_eq!(last_forward_error_line("debug1: all good\n"), None);
        assert_eq!(last_forward_error_line(""), None);
    }

    #[test]
    fn tunnel_name_from_ctl_path() {
        use std::path::Path;
        assert_eq!(ctl_socket_tunnel_name(Path::new("/run/g/connect-devbox.sock")), Some("devbox"));
        assert_eq!(ctl_socket_tunnel_name(Path::new("/run/g/ctl.sock")), None);
    }

    #[test]
    fn version_gate_accepts_matching_version() {
        assert!(
            check_remote_protocol_version(crate::protocol::PROTOCOL_VERSION, false, &None).is_ok()
        );
    }

    #[test]
    fn version_gate_rejects_mismatch() {
        let rv = crate::protocol::PROTOCOL_VERSION.wrapping_add(1);
        let err = check_remote_protocol_version(rv, false, &None).unwrap_err().to_string();
        assert!(err.contains(&rv.to_string()), "message names remote version: {err}");
        assert!(
            err.contains(&crate::protocol::PROTOCOL_VERSION.to_string()),
            "message names local version: {err}"
        );
        assert!(err.contains("--ignore-version-mismatch"), "message is actionable: {err}");
    }

    #[test]
    fn version_gate_ignore_flag_passes_and_sends_the_warning_to_the_parent() {
        let rv = crate::protocol::PROTOCOL_VERSION.wrapping_add(1);
        let (read_end, write_end) = nix::unistd::pipe().unwrap();
        let ready_fd = Some(write_end);
        // With the escape hatch set, a mismatch must not bail...
        assert!(check_remote_protocol_version(rv, true, &ready_fd).is_ok());
        drop(ready_fd);
        // ...and the daemonize parent must be handed the warning (the child's
        // own stderr is the .out file by then). EOF after it = no verdict yet.
        let mut warnings = Vec::new();
        let outcome =
            crate::read_ready_pipe(std::fs::File::from(read_end), |w| warnings.push(w.to_string()));
        assert_eq!(outcome, crate::ReadyOutcome::Crashed);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&format!("v{rv}")), "{warnings:?}");
    }

    #[test]
    fn merge_ssh_options_cli_precedes_configured() {
        let cli = vec!["ProxyJump=bastion".to_string()];
        let configured = vec!["IdentityFile=~/.ssh/id_ed25519".to_string()];
        assert_eq!(
            merge_ssh_options(&cli, &configured),
            vec!["ProxyJump=bastion".to_string(), "IdentityFile=~/.ssh/id_ed25519".to_string(),]
        );
    }

    #[test]
    fn merge_ssh_options_handles_empty_sides() {
        assert_eq!(merge_ssh_options(&[], &[]), Vec::<String>::new());
        assert_eq!(merge_ssh_options(&["A=1".to_string()], &[]), vec!["A=1".to_string()]);
        assert_eq!(merge_ssh_options(&[], &["B=2".to_string()]), vec!["B=2".to_string()]);
    }

    #[test]
    fn destination_from_sidecar_prefers_trimmed_contents() {
        assert_eq!(
            destination_from_sidecar(Some("user@host:2222\n".to_string()), None, "alias"),
            "user@host:2222"
        );
        // A live sidecar wins over the config-implied destination: it may
        // carry a more specific user@host:port from an explicit tunnel-create.
        assert_eq!(
            destination_from_sidecar(
                Some("user@host:2222\n".to_string()),
                Some("host.example.com"),
                "alias"
            ),
            "user@host:2222"
        );
    }

    #[test]
    fn destination_from_sidecar_falls_back_to_config_then_name() {
        assert_eq!(
            destination_from_sidecar(None, Some("host.example.com"), "alias"),
            "host.example.com"
        );
        assert_eq!(
            destination_from_sidecar(Some("   \n".to_string()), Some("host.example.com"), "alias"),
            "host.example.com"
        );
        assert_eq!(destination_from_sidecar(None, None, "alias"), "alias");
        assert_eq!(destination_from_sidecar(Some("   \n".to_string()), None, "alias"), "alias");
    }
}
