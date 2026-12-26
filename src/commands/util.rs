use std::path::{Path, PathBuf};

use super::AutoStart;
use gritty::ui;

/// Split a `host[:session]` target string on the first `:`, with no alias
/// resolution. Only for strings whose host part is already canonical (e.g.
/// rebuilt by `resolve_target_session`); everything else goes through
/// [`parse_target`].
///
/// An empty host (`:work`, or an empty string) means `local`, matching the
/// omitted-target rule -- and closing the hole where the empty string flowed
/// on to become a tunnel named `` (`connect-.sock`, `connect-.log`).
pub(crate) fn split_target(s: &str) -> (String, Option<String>) {
    let (host, session) = match s.split_once(':') {
        Some((host, session)) => (host, Some(session).filter(|s| !s.is_empty())),
        None => (s, None),
    };
    let host = if host.is_empty() { "local" } else { host };
    (host.to_string(), session.map(str::to_string))
}

/// Parse a `host[:session]` target string: split on the first `:` and
/// canonicalize the host through `[host.*]` aliases
/// ([`gritty::config::ConfigFile::canonical_host`]) -- the single chokepoint
/// that makes `gritty connect FOO.BAR.COM:x` and `gritty connect FOO:x`
/// address the same tunnel.
pub(crate) fn parse_target(
    config: &gritty::config::ConfigFile,
    s: &str,
) -> (String, Option<String>) {
    let (host, session) = split_target(s);
    (config.canonical_host(&host), session)
}

/// Parse an optional `host[:session]` target into `(host, session)`,
/// defaulting the host to `local` when no target is given.
///
/// Shared by the commands that take an optional target (connect / tail) so
/// the omitted-host-means-local rule is written once. Commands where an
/// omitted host means "every known host" (ls / refresh) must not use this.
pub(crate) fn split_optional_target(
    config: &gritty::config::ConfigFile,
    target: Option<&str>,
) -> (String, Option<String>) {
    match target {
        Some(t) => parse_target(config, t),
        None => ("local".to_string(), None),
    }
}

/// Canonicalize an optional host-only target (prune / kill-server),
/// defaulting to `local` when omitted.
pub(crate) fn parse_host_or_local(
    config: &gritty::config::ConfigFile,
    target: Option<&str>,
) -> String {
    target.map_or_else(|| "local".to_string(), |t| parse_target(config, t).0)
}

pub(crate) fn resolve_ctl_path(
    ctl_socket: Option<PathBuf>,
    host: Option<&str>,
) -> anyhow::Result<PathBuf> {
    if let Some(p) = ctl_socket {
        return Ok(p);
    }
    match host {
        Some("local") => Ok(gritty::daemon::control_socket_path()),
        Some(h) => Ok(gritty::daemon::socket_dir().join(format!("connect-{h}.sock"))),
        None => anyhow::bail!(
            "specify a host (e.g. `local`, or a tunnel name) or use --ctl-socket <path>"
        ),
    }
}

/// Which kind of thing a control socket path stands for, from its shape.
#[derive(Debug, PartialEq, Eq)]
enum SocketRole<'a> {
    /// The default local `ctl.sock`.
    Local,
    /// A tunnel's forward socket; `supervised` = its supervisor holds the lock
    /// (ssh is down but being respawned).
    Tunnel { name: &'a str, supervised: bool },
    /// A `--ctl-socket` override or anything else we can't characterize.
    Other,
}

fn socket_role(ctl_path: &Path) -> SocketRole<'_> {
    if let Some(name) = gritty::connect::ctl_socket_tunnel_name(ctl_path) {
        let supervised = gritty::connect::ctl_socket_lock_path(ctl_path)
            .as_deref()
            .is_some_and(gritty::connect::is_lock_held);
        return SocketRole::Tunnel { name, supervised };
    }
    if ctl_path == gritty::daemon::control_socket_path() {
        return SocketRole::Local;
    }
    SocketRole::Other
}

/// The error for a control socket nothing answers on, phrased as what is
/// down in the user's terms and how to bring it up. Only `connect` starts
/// things; every other command lands here when its host is down.
pub(crate) fn no_server_message(ctl_path: &Path) -> String {
    no_server_message_for(socket_role(ctl_path), ctl_path)
}

fn no_server_message_for(role: SocketRole<'_>, ctl_path: &Path) -> String {
    let path = ctl_path.display();
    match role {
        SocketRole::Local => format!(
            "no local server running (could not connect to {path}) -- `gritty connect` starts \
             one, or `gritty server`"
        ),
        SocketRole::Tunnel { name, supervised: false } => format!(
            "tunnel {name} is not running (could not connect to {path}) -- `gritty connect \
             {name}` brings it up"
        ),
        SocketRole::Tunnel { name, supervised: true } => format!(
            "tunnel {name} is reconnecting (could not connect to {path}) -- retry in a moment; \
             `gritty tunnels` shows its state"
        ),
        SocketRole::Other => format!("no server running (could not connect to {path})"),
    }
}

/// A control connection whose version handshake is complete, kept open so the
/// caller can keep streaming on it (unlike the one-shot [`server_request`]).
pub(crate) type HandshakedConn =
    tokio_util::codec::Framed<tokio::net::UnixStream, gritty::protocol::FrameCodec>;

/// Connect to a daemon control socket and complete the version handshake,
/// returning the live `Framed` plus the [`gritty::HandshakeInfo`] (callers
/// such as `tail` need `server_id` for reconnect detection). A failed connect
/// maps to [`no_server_message`]. `check_version` mirrors the
/// [`server_request`] / [`server_request_any_version`] split.
pub(crate) async fn connect_handshaked(
    ctl_path: &Path,
    check_version: bool,
) -> anyhow::Result<(HandshakedConn, gritty::HandshakeInfo)> {
    use gritty::protocol::FrameCodec;
    use tokio_util::codec::Framed;

    let stream = gritty::security::connect_verified(ctl_path)
        .await
        .map_err(|_| anyhow::anyhow!("{}", no_server_message(ctl_path)))?;
    let mut framed = Framed::new(stream, FrameCodec);
    let info = gritty::handshake(&mut framed, gritty::get_or_create_device_id())
        .await
        .map_err(|e| tunnel_handshake_context(e, ctl_path))?;
    if check_version {
        gritty::require_matched_version(&info)?;
    }
    Ok((framed, info))
}

/// Add tunnel-aware context to a fresh-connect handshake failure.
///
/// `daemon closed connection` on a first connect through a tunnel socket
/// means ssh accepted the local connection but couldn't open the remote side
/// (remote daemon down, or the forward targets a stale socket path). ssh logs
/// the real diagnostic -- `channel N: open failed: ...` -- to the tunnel's
/// `.out` file and hands the client a bare EOF, so surface that trail here.
/// Non-tunnel paths and other error shapes pass through untouched.
///
/// The original message stays first: the client reconnect loop classifies
/// handshake errors by prefix (`client::is_terminal_handshake_err`).
pub(crate) fn tunnel_handshake_context(err: anyhow::Error, ctl_path: &Path) -> anyhow::Error {
    let msg = err.to_string();
    let eofish =
        msg.starts_with("daemon closed connection") || msg.starts_with("daemon protocol error");
    let Some(name) = gritty::connect::ctl_socket_tunnel_name(ctl_path).filter(|_| eofish) else {
        return err;
    };
    anyhow::anyhow!(
        "{}",
        tunnel_handshake_hint(
            &msg,
            name,
            &gritty::connect::connect_out_path(name),
            gritty::connect::last_forward_error(name).as_deref(),
        )
    )
}

/// Pure formatter for [`tunnel_handshake_context`], separated for testing.
fn tunnel_handshake_hint(
    msg: &str,
    name: &str,
    out_path: &Path,
    forward_err: Option<&str>,
) -> String {
    let mut hint = format!(
        "{msg}\n  \
         the '{name}' tunnel is up, but the remote daemon looks unreachable \
         (not running, or its socket path is stale)"
    );
    if let Some(line) = forward_err {
        hint.push_str(&format!("\n  ssh reported: {line}"));
    }
    hint.push_str(&format!(
        "\n  ssh output: {}\n  \
         hint: `gritty restart {name}` restarts the remote daemon and respawns the tunnel",
        out_path.display()
    ));
    hint
}

async fn server_request_inner(
    ctl_path: &Path,
    frame: gritty::protocol::Frame,
    check_version: bool,
) -> anyhow::Result<gritty::protocol::Frame> {
    use futures_util::{SinkExt, StreamExt};
    use gritty::protocol::Frame;

    let (mut framed, _info) = connect_handshaked(ctl_path, check_version).await?;
    framed.send(frame).await?;
    Frame::expect_from(framed.next().await)
}

/// Send a control frame to the server and return the response. Bails with an
/// actionable error if the peer's `PROTOCOL_VERSION` differs from ours --
/// every normal command wants matched versions. Use [`server_request_any_version`]
/// for the `kill-server` recovery path.
pub(crate) async fn server_request(
    ctl_path: &Path,
    frame: gritty::protocol::Frame,
) -> anyhow::Result<gritty::protocol::Frame> {
    server_request_inner(ctl_path, frame, true).await
}

/// Like `server_request`, but tolerates a protocol-version mismatch -- used
/// by `kill-server` and `restart` so a user upgrading one side can still
/// tear down the old daemon without falling back to SSH.
pub(crate) async fn server_request_any_version(
    ctl_path: &Path,
    frame: gritty::protocol::Frame,
) -> anyhow::Result<gritty::protocol::Frame> {
    server_request_inner(ctl_path, frame, false).await
}

/// Build the `auto_start` argument list for launching `gritty server`,
/// threading a `--ctl-socket` override through so the respawn lands on the same
/// socket the user asked for (not the default path).
pub(crate) fn server_auto_start_args(ctl_socket: Option<&str>) -> Vec<&str> {
    match ctl_socket {
        Some(s) => vec!["--ctl-socket", s, "server"],
        None => vec!["server"],
    }
}

/// Whether the CLI was invoked with `-v/--verbose`. Recorded once in `main` so
/// `auto_start` can propagate verbosity to daemons it self-spawns.
static VERBOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Record the `-v/--verbose` flag for later propagation by `auto_start`.
pub(crate) fn set_verbose(verbose: bool) {
    VERBOSE.store(verbose, std::sync::atomic::Ordering::Relaxed);
}

/// Run the current binary with the given args. Both `gritty server` and
/// `gritty tunnel-create <host>` self-daemonize and return after the socket is ready.
///
/// `--verbose` is forwarded to the spawned daemon when the current process was
/// started verbose, so `gritty -v connect/restart/refresh` produces debug logs
/// in the daemon it launches -- the place those failures actually originate.
pub(crate) fn auto_start(args: &[&str]) -> anyhow::Result<()> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("gritty"));
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(args);
    if VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
        cmd.arg("--verbose");
    }
    let status = cmd.status()?;
    if !status.success() {
        return Err(auto_start_failure(args, status));
    }
    Ok(())
}

/// `ExitStatus` already renders as `exit status: N` / `signal: N (SIGX)`,
/// so it goes in the parentheses bare -- prefixing it with "exit" produced
/// `(exit exit status: 1)`.
fn auto_start_failure(args: &[&str], status: std::process::ExitStatus) -> anyhow::Error {
    anyhow::anyhow!("failed to start `gritty {}` ({status})", args.join(" "))
}

/// Try to connect to the control socket, auto-starting the daemon or tunnel
/// if nothing answers. Returns `(stream, auto_started)`.
///
/// A failed auto-start is final: the child has already printed why (its
/// stderr is ours), so after one immediate connect -- which is what a
/// concurrent `gritty connect` that won the start race would leave
/// connectable -- we fail with what did not start, rather than sitting out a
/// retry loop and then reporting a generic "did not become ready" that
/// buries the real error. `--wait` still waits: that is what it asks for.
pub(crate) async fn connect_or_start(
    ctl_path: &Path,
    auto_start_mode: &AutoStart,
    wait: bool,
) -> anyhow::Result<(tokio::net::UnixStream, bool)> {
    if let Ok(s) = gritty::security::connect_verified(ctl_path).await {
        return Ok((s, false));
    }
    let (what, start_result) = match auto_start_mode {
        AutoStart::Server => {
            ui::status("starting server...");
            ("server".to_string(), auto_start(&["server"]))
        }
        AutoStart::Tunnel { name: host, config_dest } => {
            // The connection name alone is not a valid SSH destination when
            // the user originally passed `user@host`, `host:port`, or
            // `--name <alias>`. Recover the original destination from the
            // `.dest` sidecar, falling back to the config-implied destination
            // (first `[host.<name>] aliases` entry), then the name itself.
            let destination = gritty::connect::resolve_destination(host, config_dest.as_deref());
            // The tunnel may be down only because its supervisor is waiting
            // out a backoff, which `tunnel-create` would then wait out too.
            gritty::connect::kick_all_tunnels();
            ui::status(&format!("starting tunnel {host}..."));
            // Replay any persisted CLI -o options so a reboot/respawn doesn't
            // silently lose a ProxyJump/IdentityFile/Port.
            let recreate = gritty::connect::tunnel_recreate_args(host, &destination);
            let recreate: Vec<&str> = recreate.iter().map(String::as_str).collect();
            (format!("tunnel {host}"), auto_start(&recreate))
        }
        AutoStart::None if wait => (String::new(), Ok(())),
        AutoStart::None => anyhow::bail!("{}", no_server_message(ctl_path)),
    };
    let auto_started = !matches!(auto_start_mode, AutoStart::None);

    if let Err(e) = start_result
        && !wait
    {
        return match gritty::security::connect_verified(ctl_path).await {
            // A racing invocation started it; ours losing is fine.
            Ok(s) => Ok((s, auto_started)),
            Err(_) => Err(e.context(format!("{what} did not start"))),
        };
    }

    // Started (or --wait): the starter returns once the socket is bound, so
    // this normally succeeds first time; the bounded loop absorbs the
    // hand-off. --wait polls indefinitely.
    let max_retries = if wait { u32::MAX } else { 10 };
    for _ in 0..max_retries {
        if let Ok(s) = gritty::security::connect_verified(ctl_path).await {
            return Ok((s, auto_started));
        }
        if wait {
            ui::status("waiting for server...");
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    anyhow::bail!("{what} started but its socket never became connectable ({})", ctl_path.display())
}

/// Compact duration: "12s", "5m", "3h", "2d".
pub(crate) fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// Idle column value: compact time since `last_activity`, or "-" when the
/// timestamp is unknown (0 -- e.g. an older server that doesn't track it).
pub(crate) fn format_idle(now: u64, last_activity: u64) -> String {
    if last_activity == 0 {
        return "-".to_string();
    }
    format_duration(now.saturating_sub(last_activity))
}

/// Re-export of [`gritty::parse_duration`] kept under `commands::util` so
/// existing call sites and tests don't move.
pub(crate) use gritty::parse_duration;

/// Compact duration in its two largest units: "3d 23h", "1h 5m", "42s". For
/// linger limits and countdowns, where [`format_duration`] shows 3d 23h as "3d".
pub(crate) fn format_duration_two_units(secs: u64) -> String {
    let (unit_secs, next_unit_secs) = match secs {
        86400.. => (86400, 3600),
        3600.. => (3600, 60),
        _ => return format_duration(secs),
    };
    let remainder = secs % unit_secs;
    if remainder < next_unit_secs {
        return format_duration(secs);
    }
    format!("{} {}", format_duration(secs), format_duration(remainder))
}

/// Seconds until the daemon reaps `s`, or `None` while nothing is counting
/// down (a client is attached, or the session never auto-reaps). Uses the
/// reaper's own baseline
/// ([`gritty::server::SessionMetadata::linger_baseline`]) so `ls` and the
/// actual reap agree.
pub(crate) fn linger_remaining(s: &gritty::protocol::SessionEntry, now: u64) -> Option<u64> {
    if s.attached || s.linger_secs == 0 {
        return None;
    }
    let baseline = gritty::server::SessionMetadata::linger_baseline(s.last_heartbeat, s.created_at);
    let elapsed = now.saturating_sub(baseline);
    Some(s.linger_secs.saturating_sub(elapsed))
}

pub(crate) fn format_timestamp(epoch_secs: u64) -> String {
    let Ok(ts) = jiff::Timestamp::from_second(epoch_secs as i64) else {
        return "-".to_string();
    };
    ts.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M:%S").to_string()
}

/// Parse a port spec: "PORT" or "LISTEN_PORT:TARGET_PORT".
///
/// Port 0 is rejected: gritty has no way to report the OS-assigned ephemeral
/// port back to the user (unlike `ssh -L 0:` which prints it), so a `0` forward
/// would be live on an undiscoverable port.
pub(crate) fn parse_port_spec(spec: &str) -> anyhow::Result<(u16, u16)> {
    fn port(field: &str, value: &str) -> anyhow::Result<u16> {
        let p: u16 = value.parse().map_err(|_| anyhow::anyhow!("invalid {field}: {value}"))?;
        if p == 0 {
            anyhow::bail!("{field} must not be 0 (ephemeral ports are not supported)");
        }
        Ok(p)
    }
    if let Some((a, b)) = spec.split_once(':') {
        Ok((port("listen port", a)?, port("target port", b)?))
    } else {
        let p = port("port", spec)?;
        Ok((p, p))
    }
}

/// The display-friendly host a ctl socket path belongs to: `connect-<host>.sock`
/// is that tunnel, anything else (`ctl.sock`, a `--ctl-socket` override) is
/// `local`.
pub(crate) fn host_from_ctl_path(ctl_path: &Path) -> String {
    ctl_path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|stem| stem.strip_prefix("connect-"))
        .unwrap_or("local")
        .to_string()
}

/// The one rule for turning a typed session target into a session, shared by
/// every command (`connect`, `tail`, `lf`/`rf`): a wire *name* matches
/// exactly, and `-` means the session the daemon flags as last-attached --
/// the same rule the daemon applies to a `-` attach, so no command guesses
/// differently (an older heartbeat-based fallback here let `tail -` pick a
/// session `connect -` would refuse). Daemon ids are not targets.
pub(crate) fn find_session<'a>(
    sessions: &'a [gritty::protocol::SessionEntry],
    target: &str,
) -> Option<&'a gritty::protocol::SessionEntry> {
    if target == "-" {
        sessions.iter().find(|e| e.is_last_attached)
    } else {
        sessions.iter().find(|e| e.name == target)
    }
}

/// [`find_session`] against a live daemon, with the standard errors.
pub(crate) async fn resolve_session(
    ctl_path: &Path,
    target: &str,
) -> anyhow::Result<gritty::protocol::SessionEntry> {
    use gritty::protocol::Frame;

    let Frame::SessionInfo { sessions } = server_request(ctl_path, Frame::ListSessions).await?
    else {
        anyhow::bail!("unexpected response to ListSessions");
    };
    find_session(&sessions, target).cloned().ok_or_else(|| {
        if target == "-" {
            anyhow::anyhow!("no previously-attached session on {}", host_from_ctl_path(ctl_path))
        } else {
            anyhow::anyhow!("no such session: {target}")
        }
    })
}

/// Resolve a session target (name or `-`) to its daemon id, for the frames
/// that address sessions by id (`Tail`, forward sockets).
pub(crate) async fn resolve_session_id(ctl_path: &Path, target: &str) -> anyhow::Result<u32> {
    Ok(resolve_session(ctl_path, target).await?.id)
}

/// The one usage line for `lf`/`rf` errors -- single authoring point so the
/// zero-arg and bad-port-spec paths cannot drift apart.
fn forward_usage(alias: &str) -> String {
    format!("usage: gritty {alias} [host[:session]] <PORT|LISTEN:TARGET>")
}

/// Split the `lf`/`rf` positionals: with both args, `(Some(target), port)`;
/// with one arg it is the port spec and the target is discovered.
pub(crate) fn forward_args(
    alias: &str,
    target: Option<String>,
    port: Option<String>,
) -> anyhow::Result<(Option<String>, String)> {
    match (target, port) {
        (Some(t), Some(p)) => Ok((Some(t), p)),
        (Some(p), None) => Ok((None, p)),
        _ => anyhow::bail!("{}", forward_usage(alias)),
    }
}

/// Appended to "no client attached" errors when running inside a gritty
/// session, where these commands can never work: the forward socket lives on
/// the machine running `gritty connect`.
pub(crate) fn in_session_hint(in_session: bool) -> &'static str {
    if in_session {
        "\nhint: you're inside a gritty session -- run port forwards from the machine running `gritty connect`, not from inside the session"
    } else {
        ""
    }
}

fn inside_session() -> bool {
    std::env::var_os("GRITTY_SESSION").is_some()
}

/// Hint for listen-port collisions: teach the LISTEN:TARGET form. Keyed on
/// the fwd-socket error strings authored in `client.rs` (plus a generic
/// "in use" so messages from other binary versions still match).
pub(crate) fn busy_port_hint(msg: &str, listen_port: u16, target_port: u16) -> Option<String> {
    let bind_failure = msg.contains(gritty::client::FWD_ERR_SERVER_BIND)
        || msg.contains(gritty::client::FWD_ERR_BIND_PREFIX)
        || msg.to_ascii_lowercase().contains("in use");
    if !bind_failure {
        return None;
    }
    let alt = if listen_port == u16::MAX { listen_port - 1 } else { listen_port + 1 };
    Some(format!(
        "\nhint: the listen port may be busy -- pick a free one with LISTEN:TARGET, e.g. `{alt}:{target_port}`"
    ))
}

/// A live forward socket in the socket dir: an attached `gritty connect`
/// client on this machine that can carry a port forward.
pub(crate) struct ForwardCandidate {
    pub(crate) path: PathBuf,
    pub(crate) host: String,
    pub(crate) session_id: u32,
}

/// Label for one candidate given its host's session list (if the daemon
/// answered): the typeable `host:session-name` -- own client prefix elided,
/// so it round-trips as a CLI target -- or, when the name can't be learned,
/// the deliberately untypeable `host (session #id)`. A bare `host:id` would
/// look like a target but resolve as a *name* (`host:3` means the session
/// called `3`), which is exactly the confusion this avoids.
fn candidate_label(
    c: &ForwardCandidate,
    sessions: Option<&[gritty::protocol::SessionEntry]>,
    client_name: &str,
) -> String {
    match sessions.and_then(|s| s.iter().find(|e| e.id == c.session_id)) {
        Some(entry) => {
            format!("{}:{}", c.host, gritty::naming::display_session_name(&entry.name, client_name))
        }
        None => format!("{} (session #{})", c.host, c.session_id),
    }
}

/// Best-effort typeable labels for candidates (see [`candidate_label`]),
/// asking each distinct host's daemon once. Shared by `lf`/`rf`'s
/// disambiguation and `doctor`'s client listing.
pub(crate) async fn forward_candidate_labels(
    config: &gritty::config::ConfigFile,
    candidates: &[ForwardCandidate],
) -> Vec<String> {
    use gritty::protocol::{Frame, SessionEntry};
    use std::collections::HashMap;

    let mut by_host: HashMap<&str, Option<Vec<SessionEntry>>> = HashMap::new();
    for c in candidates {
        if by_host.contains_key(c.host.as_str()) {
            continue;
        }
        let sessions = match resolve_ctl_path(None, Some(&c.host)) {
            Ok(ctl) => match server_request(&ctl, Frame::ListSessions).await {
                Ok(Frame::SessionInfo { sessions }) => Some(sessions),
                _ => None,
            },
            Err(_) => None,
        };
        by_host.insert(&c.host, sessions);
    }
    candidates
        .iter()
        .map(|c| {
            let client_name = config.resolve_session(Some(&c.host)).client_name;
            let sessions = by_host.get(c.host.as_str()).and_then(|s| s.as_deref());
            candidate_label(c, sessions, &client_name)
        })
        .collect()
}

/// List the live forward sockets in `dir`, sorted by path. Liveness is probed
/// by connecting (the attached client treats connect-then-EOF as a no-op);
/// stale sockets left by crashed clients are skipped.
pub(crate) fn live_forward_sockets(dir: &Path) -> Vec<ForwardCandidate> {
    let mut live = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some((host, session_id)) =
                name.to_str().and_then(gritty::client::parse_forward_socket_name)
            else {
                continue;
            };
            let path = entry.path();
            if std::os::unix::net::UnixStream::connect(&path).is_err() {
                continue; // stale socket from a crashed client
            }
            live.push(ForwardCandidate { host: host.to_string(), session_id, path });
        }
    }
    live.sort_by(|a, b| a.path.cmp(&b.path));
    live
}

/// A digit-shaped connection name collides with the one-arg port form
/// (`gritty rf 3000` where `3000` is a tunnel). Error rather than guess when
/// the lone arg also names a known tunnel or host alias.
fn ambiguous_host_guard(
    config: &gritty::config::ConfigFile,
    socket_dir: &Path,
    arg: &str,
    alias: &str,
) -> anyhow::Result<()> {
    let is_alias = config.canonical_host(arg) != arg;
    let is_tunnel = socket_dir.join(format!("connect-{arg}.sock")).exists();
    if is_alias || is_tunnel {
        anyhow::bail!(
            "'{arg}' is also a connection name -- pass an explicit port: gritty {alias} {arg} <port>"
        );
    }
    Ok(())
}

/// Implements `gritty lf`/`rf`. With a target, resolves the session name to
/// its numeric id via the daemon; without one, discovers the single attached
/// session by its forward socket. Then connects to fwd-{host}-{id}.sock,
/// sends the request, and blocks.
pub(crate) async fn port_forward_command(
    config: &gritty::config::ConfigFile,
    ctl_socket: Option<PathBuf>,
    target: Option<String>,
    port: Option<String>,
    direction: u8,
) -> anyhow::Result<()> {
    let alias = if direction == 0 { "lf" } else { "rf" };
    let (target, port) = forward_args(alias, target, port)?;
    let (listen_port, target_port) =
        parse_port_spec(&port).map_err(|e| anyhow::anyhow!("{e} ({})", forward_usage(alias)))?;

    let (fwd_path, label) = match target {
        Some(t) => {
            let (host, session) = parse_target(config, &t);
            let client_name = config.resolve_session(Some(&host)).client_name;
            let session = gritty::naming::resolve_session_name(
                session.as_deref().unwrap_or("0"),
                &client_name,
            );
            let ctl_path = resolve_ctl_path(ctl_socket, Some(&host))?;
            let session_id = resolve_session_id(&ctl_path, &session).await?;
            let display = gritty::naming::display_session_name(&session, &client_name);
            (
                gritty::client::forward_socket_path(&ctl_path, session_id),
                format!("{host}:{display}"),
            )
        }
        None => {
            let dir = match &ctl_socket {
                Some(p) => p
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
                    .unwrap_or(Path::new("."))
                    .to_path_buf(),
                None => gritty::daemon::socket_dir(),
            };
            ambiguous_host_guard(config, &dir, &port, alias)?;
            let mut live = live_forward_sockets(&dir);
            if live.is_empty() {
                anyhow::bail!(
                    "no attached session found (port forwards need an attached `gritty connect` client){}",
                    in_session_hint(inside_session())
                );
            }
            let mut labels = forward_candidate_labels(config, &live).await;
            match live.len() {
                1 => (live.swap_remove(0).path, labels.swap_remove(0)),
                _ => {
                    // Example must be typeable; fall back to a placeholder if
                    // the first label is an id-only form.
                    let example = labels.iter().find(|l| l.contains(':')).map(String::as_str);
                    anyhow::bail!(
                        "multiple attached sessions: {} -- specify a target, e.g. `gritty {alias} {} {port}`",
                        labels.join(", "),
                        example.unwrap_or("<host:session>")
                    )
                }
            }
        }
    };
    run_forward(&fwd_path, &label, direction, listen_port, target_port).await
}

/// Why one attempt to place a forward request failed.
enum EstablishError {
    /// Could not reach the forward socket -- no attached client process right
    /// now (it exited, or the session is gone).
    Connect,
    /// The request flowed end to end and the client/server refused it
    /// (e.g. the listen port is busy).
    Rejected(String),
    /// The connection died mid-request (client disconnected while we waited).
    Io,
}

/// One shot: connect to the forward socket, send the request header, wait for
/// the accept/reject byte. The response read blocks while the attached client
/// is mid-reconnect (the connect lands in its listener backlog), so a
/// successful return means the forward is genuinely live.
async fn establish_forward(
    fwd_path: &Path,
    direction: u8,
    listen_port: u16,
    target_port: u16,
) -> Result<tokio::net::UnixStream, EstablishError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream =
        tokio::net::UnixStream::connect(fwd_path).await.map_err(|_| EstablishError::Connect)?;

    // Write: [direction][listen_port BE][target_port BE]
    let mut header = [0u8; 5];
    header[0] = direction;
    header[1..3].copy_from_slice(&listen_port.to_be_bytes());
    header[3..5].copy_from_slice(&target_port.to_be_bytes());
    stream.write_all(&header).await.map_err(|_| EstablishError::Io)?;

    // Read response: 0x01 = success, 0x02 + message = error
    let mut resp = [0u8; 1];
    stream.read_exact(&mut resp).await.map_err(|_| EstablishError::Io)?;
    match resp[0] {
        0x01 => Ok(stream),
        0x02 => {
            let mut msg = Vec::new();
            let _ = stream.read_to_end(&mut msg).await;
            Err(EstablishError::Rejected(String::from_utf8_lossy(&msg).into_owned()))
        }
        other => Err(EstablishError::Rejected(format!("unexpected response: 0x{other:02x}"))),
    }
}

/// First sleep between re-establish attempts; doubled per failure up to
/// [`FORWARD_RETRY_MAX`]. Everything is local (the forward socket lives in
/// the client process), so short is fine.
const FORWARD_RETRY_INITIAL: std::time::Duration = std::time::Duration::from_millis(500);
const FORWARD_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// Send the forward request over an attached client's forward socket and hold
/// it until Ctrl-C. A teardown (client disconnect, detach, takeover) does not
/// end the forward: the request is re-placed with backoff as soon as a client
/// is attached again, mirroring the session's own auto-reconnect. A rejection
/// on the *first* attempt (port busy, bad target) is a hard error; later ones
/// are printed and retried, since they can be transient across a reconnect.
async fn run_forward(
    fwd_path: &Path,
    label: &str,
    direction: u8,
    listen_port: u16,
    target_port: u16,
) -> anyhow::Result<()> {
    use tokio::io::AsyncReadExt;

    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    let dir_str = if direction == 0 { "local" } else { "remote" };
    let port_str = if listen_port == target_port {
        format!("{listen_port}")
    } else {
        format!("{listen_port}:{target_port}")
    };

    let mut first = true;
    let mut delay = FORWARD_RETRY_INITIAL;
    // The last status line printed while down, deduplicated so a long outage
    // doesn't scroll rejection/waiting spam.
    let mut last_status: Option<String> = None;

    loop {
        let attempt = tokio::select! {
            _ = sigint.recv() => return Ok(()),
            _ = sigterm.recv() => return Ok(()),
            r = establish_forward(fwd_path, direction, listen_port, target_port) => r,
        };
        match attempt {
            Ok(mut stream) => {
                let verb = if first { "active" } else { "re-established" };
                ui::success(&format!("{dir_str}-forward {port_str} {verb} ({label})"));
                first = false;
                delay = FORWARD_RETRY_INITIAL;
                last_status = None;

                // Hold until SIGINT/SIGTERM or stream EOF (teardown).
                let mut buf = [0u8; 1];
                tokio::select! {
                    _ = sigint.recv() => return Ok(()),
                    _ = sigterm.recv() => return Ok(()),
                    _ = stream.read(&mut buf) => {}
                }
                ui::status(&format!(
                    "{dir_str}-forward {port_str} torn down (client disconnected?) \
                     -- re-establishing, ^C to stop"
                ));
            }
            Err(EstablishError::Rejected(msg)) if first => {
                let hint = busy_port_hint(&msg, listen_port, target_port).unwrap_or_default();
                anyhow::bail!("{msg}{hint}");
            }
            Err(EstablishError::Connect) if first => {
                anyhow::bail!(
                    "no client attached to {label} (could not connect to {}){}",
                    fwd_path.display(),
                    in_session_hint(inside_session())
                );
            }
            Err(e) => {
                let status = match e {
                    EstablishError::Rejected(msg) => format!("re-establish refused: {msg}"),
                    _ => "waiting for an attached client".to_string(),
                };
                if last_status.as_deref() != Some(&status) {
                    ui::status(&format!("{status} -- retrying, ^C to stop"));
                    last_status = Some(status);
                }
                tokio::select! {
                    _ = sigint.recv() => return Ok(()),
                    _ = sigterm.recv() => return Ok(()),
                    _ = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(FORWARD_RETRY_MAX);
            }
        }
    }
}

/// One daemon endpoint discovered by [`discover_daemon_probes`].
pub(crate) struct DaemonProbe {
    pub(crate) host: String,
    pub(crate) socket: PathBuf,
    /// `(destination, status)` when this endpoint is reached through an SSH
    /// tunnel; `None` for the local daemon and orphaned socket files.
    pub(crate) tunnel: Option<(String, String)>,
}

fn local_probe(socket: PathBuf) -> DaemonProbe {
    DaemonProbe { host: "local".to_string(), socket, tunnel: None }
}

fn tunnel_probe(info: gritty::connect::TunnelInfo) -> DaemonProbe {
    DaemonProbe {
        socket: gritty::connect::connection_socket_path(&info.name),
        host: info.name,
        tunnel: Some((info.destination, info.status)),
    }
}

/// Enumerate all reachable daemon sockets: local first, then tunnels and bare
/// `connect-*.sock` files sorted by name, so successive listings (and the
/// dashboard sections built from them) come out in a stable order rather than
/// `read_dir` order.
pub(crate) fn discover_daemon_probes() -> Vec<DaemonProbe> {
    let mut probes = Vec::new();
    let local = gritty::daemon::control_socket_path();
    if local.exists() {
        probes.push(local_probe(local));
    }
    let mut seen = std::collections::HashSet::new();
    let mut remote = Vec::new();
    for info in gritty::connect::get_tunnel_info() {
        if seen.insert(info.name.clone()) {
            remote.push(tunnel_probe(info));
        }
    }
    if let Ok(entries) = std::fs::read_dir(gritty::daemon::socket_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_prefix("connect-").and_then(|s| s.strip_suffix(".sock"))
                && seen.insert(stem.to_string())
            {
                remote.push(DaemonProbe {
                    host: stem.to_string(),
                    socket: entry.path(),
                    tunnel: None,
                });
            }
        }
    }
    remote.sort_by(|a, b| a.host.cmp(&b.host));
    probes.extend(remote);
    probes
}

/// The probe for one explicitly named host (`ls <host>`), or for a
/// `--ctl-socket` override (labelled by [`host_from_ctl_path`]). Unlike
/// discovery this never skips a missing socket: the user named the host, so
/// its unreachability is the answer.
pub(crate) fn probe_for_host(host: &str, ctl_socket: Option<PathBuf>) -> DaemonProbe {
    if let Some(socket) = ctl_socket {
        return DaemonProbe { host: host_from_ctl_path(&socket), socket, tunnel: None };
    }
    if host == "local" {
        return local_probe(gritty::daemon::control_socket_path());
    }
    match gritty::connect::get_tunnel_info().into_iter().find(|t| t.name == host) {
        Some(info) => tunnel_probe(info),
        None => DaemonProbe {
            host: host.to_string(),
            socket: gritty::connect::connection_socket_path(host),
            tunnel: None,
        },
    }
}

/// Connect to the per-session svc socket (`$GRITTY_SOCK`). The variable is
/// exported by every session regardless of forwarding flags, so its absence
/// means exactly one thing: this shell is not inside a gritty session.
fn connect_svc_socket() -> std::os::unix::net::UnixStream {
    let sock_path = match std::env::var("GRITTY_SOCK") {
        Ok(p) => p,
        Err(_) => {
            ui::error("GRITTY_SOCK not set (are you inside a gritty session?)");
            std::process::exit(1);
        }
    };
    match std::os::unix::net::UnixStream::connect(&sock_path) {
        Ok(s) => s,
        Err(e) => {
            ui::error(&format!("could not connect to service socket ({sock_path}): {e}"));
            std::process::exit(1);
        }
    }
}

/// Read stdin and send to client clipboard via svc socket.
pub(crate) fn clipboard_copy() {
    use std::io::{Read, Write};

    // Connect before consuming stdin: run outside a session by hand, `gritty
    // copy` otherwise sits waiting for ^D and only then says it can't work.
    // The svc acceptor has no idle timeout, so holding the connection while
    // stdin is read is fine.
    let mut stream = connect_svc_socket();
    let mut data = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut data) {
        ui::error(&format!("reading stdin: {e}"));
        std::process::exit(1);
    }
    if let Some(msg) = clipboard_too_large(data.len()) {
        ui::error(&msg);
        std::process::exit(1);
    }
    if let Err(e) = stream
        .write_all(&[gritty::protocol::SvcRequest::Clipboard.to_byte()])
        .and_then(|_| stream.write_all(&[0x01]))
        .and_then(|_| stream.write_all(&data))
        // Half-close so the server's read_to_end sees EOF and can reply.
        .and_then(|_| stream.shutdown(std::net::Shutdown::Write))
    {
        ui::error(&format!("clipboard copy failed: {e}"));
        std::process::exit(1);
    }
    // Read the 1-byte delivery reply (protocol::CLIPBOARD_REPLY_*). An older
    // server sends nothing and closes -- read_exact then errors and we degrade
    // to a soft warning, matching `gritty open`.
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let mut resp = [0u8; 1];
    match stream.read_exact(&mut resp) {
        Ok(()) if resp[0] == gritty::protocol::CLIPBOARD_REPLY_DELIVERED => {}
        Ok(()) if resp[0] == gritty::protocol::CLIPBOARD_REPLY_TOO_LARGE => {
            // Only reachable against a server with a smaller limit than ours;
            // the local check above catches the normal case with exact numbers.
            ui::error("clipboard not set -- the server refused the payload as too large");
            std::process::exit(1);
        }
        Ok(()) => {
            ui::error("clipboard not set -- no client is attached, or it lacks clipboard support");
            std::process::exit(1);
        }
        Err(_) => {
            ui::warn("could not confirm clipboard was set (server may be older)");
        }
    }
}

/// The error for a payload over [`gritty::protocol::CLIPBOARD_MAX_BYTES`],
/// or `None` when it fits. Checked client-side so the message can quote the
/// actual size and suggest the alternative that has no limit.
fn clipboard_too_large(len: usize) -> Option<String> {
    let limit = gritty::protocol::CLIPBOARD_MAX_BYTES;
    (len > limit).then(|| {
        format!(
            "clipboard payload is {} (limit {}); for something this large use `gritty send`",
            gritty::client::format_size(len as u64),
            gritty::client::format_size(limit as u64)
        )
    })
}

/// Forward a URL to the attached client to open locally.
///
/// `is_browser_shim` is true when invoked as the `gritty-open` `$BROWSER`
/// helper. In that case a client that opted out of URL forwarding (or a
/// detached session) must NOT hard-fail the calling tool (`gh`, `cargo doc
/// --open`, ...): print the URL for manual opening and exit 0. The explicit
/// `gritty open <url>` command still reports an error and exits non-zero.
pub(crate) fn open_url(url: &str, is_browser_shim: bool) {
    use std::io::{Read, Write};

    let mut stream = connect_svc_socket();
    let _ = stream.write_all(&[gritty::protocol::SvcRequest::OpenUrl.to_byte()]);
    let _ = stream.write_all(url.as_bytes());
    let _ = stream.write_all(b"\n");

    // Read response byte: 0x01 = forwarded, 0x00 = not delivered (session
    // detached, or the attached client turned URL forwarding off).
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let mut resp = [0u8; 1];
    match stream.read_exact(&mut resp) {
        Ok(()) if resp[0] == 0x00 => {
            if is_browser_shim {
                ui::warn(
                    "could not open URL in your browser (URL forwarding is off \
                           or no client is attached); open it manually:",
                );
                ui::detail(url);
                // exit 0: do not break the tool that invoked $BROWSER.
            } else {
                ui::error(
                    "URL not opened -- no client is attached, or the attached client has URL \
                     forwarding off (--no-forward-open)",
                );
                std::process::exit(1);
            }
        }
        Ok(()) => {} // 0x01 or other = success
        Err(_) => {
            // Timeout or older server -- degrade gracefully
            ui::warn("could not confirm URL was forwarded (server may be older)");
        }
    }
}

pub(crate) fn config_edit() -> anyhow::Result<()> {
    let path = gritty::config::config_path();
    if !path.exists() {
        if let Some(parent) = path.parent() {
            gritty::security::secure_create_dir_all(parent)?;
        }
        std::fs::write(&path, gritty::config::DEFAULT_CONFIG)?;
        ui::success(&format!("created {}", path.display()));
    }
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into());
    let (program, args) = parse_editor(&editor);
    let status = std::process::Command::new(&program).args(&args).arg(&path).status()?;
    if !status.success() {
        anyhow::bail!("{program} exited with {status}");
    }
    Ok(())
}

/// Split a `$VISUAL`/`$EDITOR` value into a program and its arguments so that
/// argument-bearing settings like `code --wait` or `emacsclient -nw` work --
/// `Command::new` execs the program verbatim with no word-splitting. Falls back
/// to `vi` when the value is empty or whitespace-only.
fn parse_editor(editor: &str) -> (String, Vec<String>) {
    // Unbalanced quotes (`None`) fall back to the raw string as one token --
    // no worse than the previous un-split behavior.
    let mut parts = shlex::split(editor).unwrap_or_else(|| vec![editor.to_string()]);
    parts.retain(|p| !p.is_empty());
    if parts.is_empty() {
        return ("vi".to_string(), Vec::new());
    }
    let program = parts.remove(0);
    (program, parts)
}

/// `info --json` output contract -- extend rather than rename/remove fields.
#[derive(serde::Serialize)]
struct InfoJson {
    version: &'static str,
    config_path: PathBuf,
    /// `not-found`, `invalid`, or `loaded`.
    config_state: &'static str,
    /// Parse error when `config_state` is `invalid`.
    config_error: Option<String>,
    socket_dir: PathBuf,
    ctl_socket: PathBuf,
    /// Stringified -- may exceed JSON's safe integer range as a number.
    device_id: String,
    device_id_path: PathBuf,
    /// `running`, `version-mismatch`, or `not-running`.
    server_state: &'static str,
    server_pid: Option<u32>,
    /// Session count; `None` unless `server_state` is `running`.
    sessions: Option<usize>,
    server_log: PathBuf,
    server_out: PathBuf,
    tunnels: Vec<gritty::connect::TunnelInfo>,
}

pub(crate) async fn info(ctl_socket: Option<PathBuf>, json: bool) -> anyhow::Result<()> {
    use gritty::protocol::Frame;

    let cfg_path = gritty::config::config_path();
    // Re-parse strictly: a config rejected by deny_unknown_fields must not be
    // reported as "loaded" -- `config` here is the default-fallback value.
    let (config_state, config_error, cfg_status) = match gritty::config::config_status(&cfg_path) {
        gritty::config::ConfigStatus::NotFound => ("not-found", None, "not found".to_string()),
        gritty::config::ConfigStatus::Invalid(e) => {
            let text = format!("INVALID -- ignored: {e}");
            ("invalid", Some(e.to_string()), text)
        }
        gritty::config::ConfigStatus::Valid(cfg) if cfg.host.is_empty() => {
            ("loaded", None, "loaded".to_string())
        }
        gritty::config::ConfigStatus::Valid(cfg) => {
            ("loaded", None, format!("loaded, {}", gritty::ui::count(cfg.host.len(), "host")))
        }
    };

    // A --ctl-socket override points `info` at a specific daemon; its log/pid
    // are siblings of that socket.
    let ctl_path = match &ctl_socket {
        Some(p) => canonicalize_or_raw(p.clone()),
        None => canonicalize_or_raw(gritty::daemon::socket_dir()).join("ctl.sock"),
    };
    let socket_dir =
        ctl_path.parent().map(Path::to_path_buf).unwrap_or_else(gritty::daemon::socket_dir);

    let device_id = gritty::get_or_create_device_id();
    let device_id_path = gritty::device_id_path();

    let pid_path = gritty::daemon::pid_file_path(&ctl_path);
    let pid = std::fs::read_to_string(&pid_path).ok().and_then(|s| s.trim().parse::<u32>().ok());

    // Probe with the version-tolerant request: a running-but-mismatched daemon
    // must report as running (with the mismatch), not "not running".
    let (server_state, sessions) =
        match server_request_any_version(&ctl_path, Frame::ListSessions).await {
            Ok(Frame::SessionInfo { sessions }) => ("running", Some(sessions.len())),
            Ok(Frame::Error { code: gritty::protocol::ErrorCode::VersionMismatch, .. }) => {
                ("version-mismatch", None)
            }
            _ => ("not-running", None),
        };

    let log_path = socket_dir.join("daemon.log");
    let out_path = socket_dir.join("daemon.out");
    let tunnels = gritty::connect::get_tunnel_info();

    let report = InfoJson {
        version: env!("CARGO_PKG_VERSION"),
        config_path: cfg_path,
        config_state,
        config_error,
        socket_dir,
        ctl_socket: ctl_path,
        device_id: device_id.to_string(),
        device_id_path,
        server_state,
        server_pid: pid,
        sessions,
        server_log: log_path,
        server_out: out_path,
        tunnels,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    print!("{}", render_info(&report, &cfg_status));
    Ok(())
}

/// The human form of `info`: the same facts as `--json`, laid out for a
/// glance. Paths that don't exist yet are simply omitted (a laptop that only
/// ever talks to remote hosts has no local daemon logs, and a page of
/// "(not found)" said nothing useful); the server line says *local* so its
/// "not running" doesn't read as a problem on such a machine.
fn render_info(r: &InfoJson, cfg_status: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ =
        writeln!(out, "gritty {} (protocol v{})", r.version, gritty::protocol::PROTOCOL_VERSION);
    let _ = writeln!(out);
    let _ = writeln!(out, "config:        {} ({cfg_status})", r.config_path.display());
    let _ = writeln!(out, "socket dir:    {}", r.socket_dir.display());
    let _ = writeln!(out, "device id:     {} ({})", r.device_id, r.device_id_path.display());

    let pid = r.server_pid.map(|p| format!("pid {p}, ")).unwrap_or_default();
    let server = match (r.server_state, r.sessions) {
        ("running", Some(n)) => format!("running ({pid}{})", gritty::ui::count(n, "session")),
        ("version-mismatch", _) => {
            format!("running ({pid}protocol version mismatch -- run `gritty refresh`)")
        }
        _ => "not running".to_string(),
    };
    let _ = writeln!(out, "local server:  {server}");
    for (label, path) in [
        ("server socket:", &r.ctl_socket),
        ("server log:   ", &r.server_log),
        ("server output:", &r.server_out),
    ] {
        if path.exists() {
            let _ = writeln!(out, "{label} {}", path.display());
        }
    }

    if r.tunnels.is_empty() {
        let _ = writeln!(out, "tunnels:       none");
        return out;
    }
    let _ = writeln!(out, "tunnels:");
    let rows: Vec<Vec<String>> = r
        .tunnels
        .iter()
        .map(|t| {
            let dest = if t.destination == t.name || t.destination == "-" {
                String::new()
            } else {
                t.destination.clone()
            };
            let status = match t.pid {
                Some(p) => format!("{} (pid {p})", t.status),
                None => t.status.clone(),
            };
            vec![
                t.name.clone(),
                dest,
                status,
                canonicalize_or_raw(t.log_path.clone()).display().to_string(),
            ]
        })
        .collect();
    for line in gritty::table::format_table(&["Name", "Destination", "Status", "Log"], &rows) {
        let _ = writeln!(out, "  {line}");
    }
    out
}

/// Resolve symlinks in the path (e.g. /tmp -> /private/tmp on macOS).
pub(crate) fn canonicalize_or_raw(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty config: parse_target falls through to a raw split.
    fn no_aliases() -> gritty::config::ConfigFile {
        gritty::config::ConfigFile::default()
    }

    // -- run_forward reconnect survival --

    /// A torn-down forward (EOF on the forward socket -- client disconnect,
    /// detach, takeover) must be re-requested automatically, not exit.
    #[tokio::test]
    async fn forward_reestablishes_after_teardown() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{Duration, timeout};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fwd.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();

        let fwd_path = path.clone();
        let fwd = tokio::spawn(async move { run_forward(&fwd_path, "test", 1, 9999, 8888).await });

        // First request: read the header, approve, then drop the connection
        // (what the attached client's teardown looks like from here).
        let (mut s1, _) =
            timeout(Duration::from_secs(10), listener.accept()).await.unwrap().unwrap();
        let mut hdr = [0u8; 5];
        s1.read_exact(&mut hdr).await.unwrap();
        assert_eq!(hdr, [1, 0x27, 0x0f, 0x22, 0xb8]); // rf 9999:8888
        s1.write_all(&[0x01]).await.unwrap();
        drop(s1);

        // The forward must come back on its own with the identical request.
        let (mut s2, _) =
            timeout(Duration::from_secs(10), listener.accept()).await.unwrap().unwrap();
        let mut hdr2 = [0u8; 5];
        s2.read_exact(&mut hdr2).await.unwrap();
        assert_eq!(hdr2, hdr);
        s2.write_all(&[0x01]).await.unwrap();

        assert!(!fwd.is_finished(), "run_forward must keep holding the forward");
        fwd.abort();
    }

    /// A rejection on the very first attempt (busy port, bad target) is a
    /// hard error -- retrying would just spam the same refusal.
    #[tokio::test]
    async fn forward_first_rejection_is_fatal() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{Duration, timeout};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fwd.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();

        let fwd_path = path.clone();
        let fwd = tokio::spawn(async move { run_forward(&fwd_path, "test", 0, 80, 80).await });

        let (mut s, _) =
            timeout(Duration::from_secs(10), listener.accept()).await.unwrap().unwrap();
        let mut hdr = [0u8; 5];
        s.read_exact(&mut hdr).await.unwrap();
        s.write_all(b"\x02permission denied").await.unwrap();
        drop(s);

        let result = timeout(Duration::from_secs(10), fwd).await.unwrap().unwrap();
        assert!(result.unwrap_err().to_string().contains("permission denied"));
    }

    /// A config where `foo.bar.com` aliases the connection name `foo`.
    fn foo_alias() -> gritty::config::ConfigFile {
        toml::from_str("[host.foo]\naliases = [\"foo.bar.com\"]\n").unwrap()
    }

    #[test]
    fn parse_target_host_only() {
        let (host, session) = parse_target(&no_aliases(), "local");
        assert_eq!(host, "local");
        assert_eq!(session, None);
    }

    #[test]
    fn parse_target_host_and_session() {
        let (host, session) = parse_target(&no_aliases(), "local:work");
        assert_eq!(host, "local");
        assert_eq!(session, Some("work".to_string()));
    }

    #[test]
    fn parse_target_canonicalizes_alias_host() {
        let cfg = foo_alias();
        assert_eq!(parse_target(&cfg, "foo.bar.com:work"), parse_target(&cfg, "foo:work"));
        let (host, session) = parse_target(&cfg, "foo.bar.com:work");
        assert_eq!(host, "foo");
        assert_eq!(session, Some("work".to_string()));
        // The session part is never alias-resolved.
        let (host, session) = parse_target(&cfg, "local:foo.bar.com");
        assert_eq!(host, "local");
        assert_eq!(session, Some("foo.bar.com".to_string()));
    }

    // split_target is the raw core for pre-canonicalized strings -- it must
    // never alias-resolve, or transfer targets would be remapped twice.
    #[test]
    fn split_target_does_not_alias() {
        let (host, _) = split_target("foo.bar.com:work");
        assert_eq!(host, "foo.bar.com");
    }

    /// `:name` is the omitted-host form of `host:name`. It used to yield an
    /// empty host, which auto-start turned into a tunnel literally named ``
    /// (`connect-.sock`, `connect-.log`, `tunnel-create --name  `).
    #[test]
    fn split_target_empty_host_means_local() {
        assert_eq!(split_target(":work"), ("local".to_string(), Some("work".to_string())));
        assert_eq!(split_target(":"), ("local".to_string(), None));
        assert_eq!(split_target(""), ("local".to_string(), None));
        assert_eq!(
            parse_target(&foo_alias(), ":work"),
            ("local".to_string(), Some("work".to_string()))
        );
    }

    #[test]
    fn split_optional_target_none_defaults_to_local() {
        assert_eq!(split_optional_target(&no_aliases(), None), ("local".to_string(), None));
    }

    #[test]
    fn split_optional_target_splits_present_target() {
        let cfg = no_aliases();
        assert_eq!(
            split_optional_target(&cfg, Some("local:work")),
            ("local".to_string(), Some("work".to_string()))
        );
        assert_eq!(split_optional_target(&cfg, Some("local")), ("local".to_string(), None));
    }

    #[test]
    fn split_optional_target_canonicalizes_alias() {
        assert_eq!(
            split_optional_target(&foo_alias(), Some("foo.bar.com:0")),
            ("foo".to_string(), Some("0".to_string()))
        );
    }

    #[test]
    fn parse_host_or_local_none_defaults_to_local() {
        assert_eq!(parse_host_or_local(&no_aliases(), None), "local");
    }

    #[test]
    fn parse_host_or_local_canonicalizes_alias() {
        assert_eq!(parse_host_or_local(&foo_alias(), Some("foo.bar.com")), "foo");
    }

    #[test]
    fn parse_target_remote_and_id() {
        let (host, session) = parse_target(&no_aliases(), "devbox:0");
        assert_eq!(host, "devbox");
        assert_eq!(session, Some("0".to_string()));
    }

    #[test]
    fn parse_target_colon_in_session_name() {
        let (host, session) = parse_target(&no_aliases(), "local:my:weird:name");
        assert_eq!(host, "local");
        assert_eq!(session, Some("my:weird:name".to_string()));
    }

    #[test]
    fn parse_target_empty_session() {
        let (host, session) = parse_target(&no_aliases(), "local:");
        assert_eq!(host, "local");
        assert_eq!(session, None);
    }

    #[test]
    fn resolve_ctl_path_ctl_socket_wins() {
        let p = std::path::PathBuf::from("/tmp/x.sock");
        let result = resolve_ctl_path(Some(p.clone()), Some("myhost")).unwrap();
        assert_eq!(result, p);
    }

    #[test]
    fn resolve_ctl_path_ctl_socket_no_host() {
        let p = std::path::PathBuf::from("/tmp/custom.sock");
        let result = resolve_ctl_path(Some(p.clone()), None).unwrap();
        assert_eq!(result, p);
    }

    #[test]
    fn resolve_ctl_path_host_only() {
        let result = resolve_ctl_path(None, Some("devbox")).unwrap();
        let s = result.to_string_lossy();
        assert!(s.contains("connect-devbox.sock"), "got: {s}");
    }

    #[test]
    fn resolve_ctl_path_local() {
        let result = resolve_ctl_path(None, Some("local")).unwrap();
        assert_eq!(result, gritty::daemon::control_socket_path());
    }

    #[test]
    fn resolve_ctl_path_none_none_errors() {
        assert!(resolve_ctl_path(None, None).is_err());
    }

    #[test]
    fn format_idle_compact_durations() {
        assert_eq!(format_idle(100, 70), "30s");
        assert_eq!(format_idle(1000, 700), "5m");
        assert_eq!(format_idle(10000, 1), "2h");
        assert_eq!(format_idle(200000, 1), "2d");
    }

    #[test]
    fn format_idle_unknown_is_dash() {
        // 0 = older server that doesn't report last_activity.
        assert_eq!(format_idle(100, 0), "-");
    }

    #[test]
    fn parse_duration_units() {
        // The inverse of format_duration: same units, same meanings.
        assert_eq!(parse_duration("90s").unwrap(), 90);
        assert_eq!(parse_duration("30m").unwrap(), 30 * 60);
        assert_eq!(parse_duration("12h").unwrap(), 12 * 3600);
        assert_eq!(parse_duration("7d").unwrap(), 7 * 86400);
    }

    #[test]
    fn parse_duration_bare_number_is_seconds() {
        assert_eq!(parse_duration("90").unwrap(), 90);
    }

    #[test]
    fn parse_duration_rejects_garbage() {
        for bad in ["", "d", "7w", "1.5h", "-3m", "1h30m", "99999999999999999999d"] {
            assert!(parse_duration(bad).is_err(), "accepted: {bad:?}");
        }
    }

    fn linger_entry(
        attached: bool,
        last_heartbeat: u64,
        created_at: u64,
        linger_secs: u64,
    ) -> gritty::protocol::SessionEntry {
        gritty::protocol::SessionEntry {
            id: 0,
            name: String::new(),
            pty_path: String::new(),
            shell_pid: 1,
            created_at,
            attached,
            last_heartbeat,
            foreground_cmd: String::new(),
            cwd: String::new(),
            client_name: String::new(),
            agent_forwarding_active: false,
            is_last_attached: false,
            last_activity: 0,
            linger_secs,
        }
    }

    #[test]
    fn format_duration_two_units_drops_smaller_units() {
        assert_eq!(format_duration_two_units(42), "42s");
        assert_eq!(format_duration_two_units(1800), "30m");
        assert_eq!(format_duration_two_units(4 * 86400 - 120), "3d 23h");
        assert_eq!(format_duration_two_units(86400 + 5), "1d");
    }

    #[test]
    fn linger_remaining_runs_from_last_presence_or_creation() {
        assert_eq!(linger_remaining(&linger_entry(false, 100, 50, 1800), 400), Some(1500));
        // Never attached (`connect -d`): the clock runs from creation.
        assert_eq!(linger_remaining(&linger_entry(false, 0, 1000, 1800), 1600), Some(1200));
        // Past expiry clamps to zero.
        assert_eq!(linger_remaining(&linger_entry(false, 100, 50, 1800), 9000), Some(0));
        // linger 0 = never reaped.
        assert_eq!(linger_remaining(&linger_entry(false, 100, 50, 0), 400), None);
        // Attached: the clock is not running.
        assert_eq!(linger_remaining(&linger_entry(true, 100, 50, 1800), 400), None);
    }

    #[test]
    fn format_timestamp_epoch_zero() {
        let s = format_timestamp(0);
        assert_eq!(s.len(), 19, "got: {s}");
        // Could be 1970 (UTC) or 1969 (negative UTC offset)
        assert!(s.contains("1970") || s.contains("1969"), "got: {s}");
    }

    #[test]
    fn format_timestamp_recent() {
        let s = format_timestamp(1_700_000_000);
        assert_eq!(s.len(), 19, "got: {s}");
        assert!(s.starts_with("202"), "got: {s}");
    }

    #[test]
    fn parse_port_spec_single() {
        let (l, t) = parse_port_spec("8080").unwrap();
        assert_eq!(l, 8080);
        assert_eq!(t, 8080);
    }

    #[test]
    fn parse_port_spec_pair() {
        let (l, t) = parse_port_spec("9090:3000").unwrap();
        assert_eq!(l, 9090);
        assert_eq!(t, 3000);
    }

    #[test]
    fn parse_port_spec_invalid() {
        assert!(parse_port_spec("abc").is_err());
        assert!(parse_port_spec("80:xyz").is_err());
        assert!(parse_port_spec("99999").is_err());
    }

    #[test]
    fn auto_start_failure_does_not_double_the_word_exit() {
        let status = std::process::Command::new("sh").args(["-c", "exit 3"]).status().unwrap();
        let msg = auto_start_failure(&["tunnel-create", "devbox"], status).to_string();
        assert_eq!(msg, "failed to start `gritty tunnel-create devbox` (exit status: 3)");
    }

    #[test]
    fn forward_args_both() {
        let (target, port) =
            forward_args("lf", Some("devbox:work".into()), Some("8080".into())).unwrap();
        assert_eq!(target.as_deref(), Some("devbox:work"));
        assert_eq!(port, "8080");
    }

    #[test]
    fn forward_args_single_is_port() {
        let (target, port) = forward_args("lf", Some("8080".into()), None).unwrap();
        assert_eq!(target, None);
        assert_eq!(port, "8080");
    }

    #[test]
    fn forward_args_none_errors_with_usage() {
        let err = forward_args("rf", None, None).unwrap_err().to_string();
        assert!(err.contains("usage: gritty rf"), "got: {err}");
    }

    #[test]
    fn in_session_hint_only_inside() {
        assert!(in_session_hint(false).is_empty());
        assert!(in_session_hint(true).contains("inside a gritty session"));
    }

    #[test]
    fn busy_port_hint_matches_both_producer_strings() {
        // rf path: client-side bind embeds the OS error.
        let rf =
            format!("{}Address already in use (os error 48)", gritty::client::FWD_ERR_BIND_PREFIX);
        let hint = busy_port_hint(&rf, 8080, 3000).unwrap();
        assert!(hint.contains("8081:3000"), "got: {hint}");
        // lf path: the server relays no OS error text, only the fixed string.
        let hint = busy_port_hint(gritty::client::FWD_ERR_SERVER_BIND, 5432, 5432).unwrap();
        assert!(hint.contains("5433:5432"), "got: {hint}");
        assert!(busy_port_hint("connection refused", 8080, 3000).is_none());
    }

    #[test]
    fn busy_port_hint_at_port_max_suggests_lower() {
        let hint = busy_port_hint("Address already in use", u16::MAX, 80).unwrap();
        assert!(hint.contains("65534:80"), "got: {hint}");
    }

    #[test]
    fn parse_forward_socket_name_roundtrip() {
        let p = gritty::client::forward_socket_path(Path::new("/run/g/connect-my-devbox.sock"), 12);
        let name = p.file_name().unwrap().to_str().unwrap();
        assert_eq!(gritty::client::parse_forward_socket_name(name), Some(("my-devbox", 12)));
        assert_eq!(
            gritty::client::parse_forward_socket_name("fwd-devbox-3.sock"),
            Some(("devbox", 3))
        );
        assert_eq!(gritty::client::parse_forward_socket_name("fwd-devbox-x.sock"), None);
        assert_eq!(gritty::client::parse_forward_socket_name("ctl.sock"), None);
    }

    #[test]
    fn live_forward_sockets_single_live() {
        let dir = tempfile::tempdir().unwrap();
        let _live =
            std::os::unix::net::UnixListener::bind(dir.path().join("fwd-devbox-3.sock")).unwrap();
        let live = live_forward_sockets(dir.path());
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].host, "devbox");
        assert_eq!(live[0].session_id, 3);
        assert!(live[0].path.ends_with("fwd-devbox-3.sock"));
        assert_eq!(candidate_label(&live[0], None, "laptop"), "devbox (session #3)");
    }

    fn info_fixture(dir: &Path, server_state: &'static str) -> InfoJson {
        InfoJson {
            version: "9.9.9",
            config_path: dir.join("config.toml"),
            config_state: "not-found",
            config_error: None,
            socket_dir: dir.to_path_buf(),
            ctl_socket: dir.join("ctl.sock"),
            device_id: "42".to_string(),
            device_id_path: dir.join("device_id"),
            server_state,
            server_pid: (server_state == "running").then_some(4242),
            sessions: (server_state == "running").then_some(2),
            server_log: dir.join("daemon.log"),
            server_out: dir.join("daemon.out"),
            tunnels: Vec::new(),
        }
    }

    #[test]
    fn info_text_for_a_machine_that_never_ran_a_local_daemon() {
        // The remote-only laptop case: say the *local* server isn't running
        // and don't list log files that have never existed.
        let dir = tempfile::tempdir().unwrap();
        let text = render_info(&info_fixture(dir.path(), "not-running"), "not found");
        assert!(text.contains("local server:  not running"), "{text}");
        assert!(!text.contains("daemon.log"), "{text}");
        assert!(!text.contains("server log") && !text.contains("server output"), "{text}");
        assert!(text.contains("tunnels:       none"), "{text}");
        assert!(text.starts_with("gritty 9.9.9 (protocol v"), "{text}");
    }

    #[test]
    fn info_text_shows_logs_and_tunnel_destinations_when_present() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("daemon.log"), "").unwrap();
        let mut report = info_fixture(dir.path(), "running");
        let tunnel = |name: &str, dest: &str, status: &str| gritty::connect::TunnelInfo {
            name: name.to_string(),
            destination: dest.to_string(),
            status: status.to_string(),
            pid: Some(7),
            log_path: dir.path().join(format!("connect-{name}.log")),
        };
        report.tunnels = vec![
            tunnel("fate", "chip@fate.example:2222", "healthy"),
            tunnel("coder", "coder", "reconnecting"),
        ];
        let text = render_info(&report, "loaded, 2 hosts");
        assert!(text.contains("local server:  running (pid 4242, 2 sessions)"), "{text}");
        assert!(text.contains("server log:    ") && text.contains("daemon.log"), "{text}");
        assert!(!text.contains("daemon.out"), "only files that exist: {text}");
        // Destination shown when it adds information, elided when it is the name.
        assert!(
            text.contains("fate")
                && text.contains("chip@fate.example:2222")
                && text.contains("healthy"),
            "{text}"
        );
        let coder_line = text.lines().find(|l| l.trim_start().starts_with("coder")).unwrap();
        // Name, then an empty destination cell, then status: the second
        // token is the status, not a repeat of the name.
        assert_eq!(coder_line.split_whitespace().nth(1), Some("reconnecting"), "{coder_line}");
        assert!(text.contains("pid 7"), "{text}");
    }

    #[test]
    fn no_server_message_names_what_is_down_and_how_to_start_it() {
        let p = Path::new("/run/g/connect-devbox.sock");
        let down =
            no_server_message_for(SocketRole::Tunnel { name: "devbox", supervised: false }, p);
        assert!(down.starts_with("tunnel devbox is not running"), "{down}");
        assert!(down.contains("gritty connect devbox"), "{down}");
        assert!(down.contains("/run/g/connect-devbox.sock"), "{down}");

        let respawning =
            no_server_message_for(SocketRole::Tunnel { name: "devbox", supervised: true }, p);
        assert!(respawning.starts_with("tunnel devbox is reconnecting"), "{respawning}");
        assert!(!respawning.contains("gritty connect"), "no start hint mid-respawn: {respawning}");

        let local = no_server_message_for(SocketRole::Local, Path::new("/run/g/ctl.sock"));
        assert!(local.starts_with("no local server running"), "{local}");
        assert!(local.contains("gritty server"), "{local}");

        let other = no_server_message_for(SocketRole::Other, Path::new("/x/custom.sock"));
        assert_eq!(other, "no server running (could not connect to /x/custom.sock)");
    }

    #[test]
    fn socket_role_is_derived_from_the_path_shape() {
        assert_eq!(
            socket_role(Path::new("/nonexistent-dir/connect-devbox.sock")),
            SocketRole::Tunnel { name: "devbox", supervised: false }
        );
        assert_eq!(socket_role(&gritty::daemon::control_socket_path()), SocketRole::Local);
        assert_eq!(socket_role(Path::new("/x/custom.sock")), SocketRole::Other);
    }

    #[test]
    fn clipboard_limit_message_quotes_both_sizes_and_the_alternative() {
        let limit = gritty::protocol::CLIPBOARD_MAX_BYTES;
        assert_eq!(clipboard_too_large(0), None);
        assert_eq!(clipboard_too_large(limit), None, "exactly the limit fits");
        let msg = clipboard_too_large(3 * limit).unwrap();
        assert!(msg.contains("1.50 MiB") && msg.contains("512 KiB"), "{msg}");
        assert!(msg.contains("gritty send"), "{msg}");
    }

    #[test]
    fn find_session_matches_names_exactly_and_dash_only_via_the_daemon_flag() {
        let named = |id: u32, name: &str, last: bool, heartbeat: u64| {
            let mut e = linger_entry(false, heartbeat, 0, 0);
            e.id = id;
            e.name = name.to_string();
            e.is_last_attached = last;
            e
        };
        let sessions = [named(7, "laptop/7", false, 500), named(3, "laptop/work", true, 100)];

        assert_eq!(find_session(&sessions, "laptop/work").map(|e| e.id), Some(3));
        assert_eq!(find_session(&sessions, "-").map(|e| e.id), Some(3));
        // Not a prefix/suffix match, and never a daemon id: `7` is the id of
        // the session named `laptop/7`, but bare `7` is not a name here.
        assert_eq!(find_session(&sessions, "work"), None);
        assert_eq!(find_session(&sessions, "7"), None);
        assert_eq!(find_session(&sessions, "3"), None);

        // No last-attached flag: `-` has no referent, however recently
        // something heartbeated. (This is where the old fallback guessed.)
        let unflagged = [named(7, "laptop/7", false, 500)];
        assert_eq!(find_session(&unflagged, "-"), None);
    }

    #[test]
    fn host_from_ctl_path_names_the_tunnel_or_local() {
        assert_eq!(host_from_ctl_path(Path::new("/run/g/connect-devbox.sock")), "devbox");
        assert_eq!(
            host_from_ctl_path(Path::new("/run/g/connect-fate.x.pattern.net.sock")),
            "fate.x.pattern.net"
        );
        assert_eq!(host_from_ctl_path(Path::new("/run/g/ctl.sock")), "local");
        assert_eq!(host_from_ctl_path(Path::new("/elsewhere/override.sock")), "local");
    }

    #[test]
    fn candidate_label_is_a_typeable_target_or_clearly_not_one() {
        let c = ForwardCandidate { path: PathBuf::new(), host: "devbox".into(), session_id: 3 };
        let named = |id: u32, name: &str| {
            let mut e = linger_entry(true, 0, 0, 0);
            e.id = id;
            e.name = name.to_string();
            e
        };
        let own = named(3, "laptop/work");
        let foreign = named(3, "other/shared");
        let unrelated = named(7, "laptop/3");

        // Own prefix elided: `gritty rf devbox:work 80` works as typed.
        assert_eq!(candidate_label(&c, Some(std::slice::from_ref(&own)), "laptop"), "devbox:work");
        // Foreign names keep their prefix, which is also what you'd type.
        assert_eq!(
            candidate_label(&c, Some(std::slice::from_ref(&foreign)), "laptop"),
            "devbox:other/shared"
        );
        // Id 3 unknown (only a *session named* `3` exists): never print
        // `devbox:3`, which would address that other session.
        assert_eq!(
            candidate_label(&c, Some(std::slice::from_ref(&unrelated)), "laptop"),
            "devbox (session #3)"
        );
        assert_eq!(candidate_label(&c, None, "laptop"), "devbox (session #3)");
    }

    #[test]
    fn live_forward_sockets_hyphenated_host() {
        let dir = tempfile::tempdir().unwrap();
        let _live =
            std::os::unix::net::UnixListener::bind(dir.path().join("fwd-my-devbox-12.sock"))
                .unwrap();
        let live = live_forward_sockets(dir.path());
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].host, "my-devbox");
        assert_eq!(live[0].session_id, 12);
    }

    #[test]
    fn live_forward_sockets_skips_stale_and_other_sockets() {
        let dir = tempfile::tempdir().unwrap();
        // A crashed client leaves the socket file behind with no listener.
        drop(std::os::unix::net::UnixListener::bind(dir.path().join("fwd-dead-1.sock")).unwrap());
        let _ctl = std::os::unix::net::UnixListener::bind(dir.path().join("ctl.sock")).unwrap();
        let _live =
            std::os::unix::net::UnixListener::bind(dir.path().join("fwd-devbox-2.sock")).unwrap();
        let live = live_forward_sockets(dir.path());
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].host, "devbox");
    }

    #[test]
    fn live_forward_sockets_empty_and_multiple() {
        let dir = tempfile::tempdir().unwrap();
        assert!(live_forward_sockets(dir.path()).is_empty());
        let _a =
            std::os::unix::net::UnixListener::bind(dir.path().join("fwd-devbox-2.sock")).unwrap();
        let _b =
            std::os::unix::net::UnixListener::bind(dir.path().join("fwd-fate-7.sock")).unwrap();
        let live = live_forward_sockets(dir.path());
        assert_eq!(live.len(), 2);
        // Sorted by path for stable listings.
        assert_eq!(live[0].host, "devbox");
        assert_eq!(live[1].host, "fate");
    }

    #[test]
    fn ambiguous_host_guard_flags_alias_and_tunnel() {
        let dir = tempfile::tempdir().unwrap();
        // Alias collision: `foo.bar.com` canonicalizes to `foo`.
        let err = ambiguous_host_guard(&foo_alias(), dir.path(), "foo.bar.com", "lf")
            .unwrap_err()
            .to_string();
        assert!(err.contains("also a connection name"), "got: {err}");
        // Tunnel collision: a connect-3000.sock exists.
        std::fs::write(dir.path().join("connect-3000.sock"), b"").unwrap();
        let err =
            ambiguous_host_guard(&no_aliases(), dir.path(), "3000", "rf").unwrap_err().to_string();
        assert!(err.contains("gritty rf 3000 <port>"), "got: {err}");
        // No collision: plain port passes.
        assert!(ambiguous_host_guard(&no_aliases(), dir.path(), "8080", "lf").is_ok());
    }

    #[test]
    fn server_auto_start_args_threads_ctl_socket() {
        assert_eq!(server_auto_start_args(None), vec!["server"]);
        assert_eq!(
            server_auto_start_args(Some("/tmp/x.sock")),
            vec!["--ctl-socket", "/tmp/x.sock", "server"]
        );
    }

    #[test]
    fn parse_port_spec_rejects_zero() {
        assert!(parse_port_spec("0").is_err());
        assert!(parse_port_spec("0:8080").is_err());
        assert!(parse_port_spec("8080:0").is_err());
    }

    #[test]
    fn parse_editor_plain() {
        assert_eq!(parse_editor("vi"), ("vi".into(), Vec::new()));
    }

    #[test]
    fn parse_editor_with_args() {
        assert_eq!(parse_editor("code --wait"), ("code".into(), vec!["--wait".into()]));
        assert_eq!(parse_editor("emacsclient -nw"), ("emacsclient".into(), vec!["-nw".into()]));
    }

    #[test]
    fn parse_editor_quoted_path() {
        assert_eq!(
            parse_editor("'/path with spaces/ed' -f"),
            ("/path with spaces/ed".into(), vec!["-f".into()])
        );
    }

    #[test]
    fn parse_editor_empty_falls_back_to_vi() {
        assert_eq!(parse_editor(""), ("vi".into(), Vec::new()));
        assert_eq!(parse_editor("   "), ("vi".into(), Vec::new()));
    }

    #[test]
    fn tunnel_handshake_hint_includes_evidence() {
        let hint = tunnel_handshake_hint(
            "daemon closed connection",
            "devbox",
            Path::new("/run/g/connect-devbox.out"),
            Some("channel 2: open failed: connect failed: No such file or directory"),
        );
        // Prefix preserved -- the reconnect loop classifies by starts_with.
        assert!(hint.starts_with("daemon closed connection"), "{hint}");
        assert!(hint.contains("connect-devbox.out"), "{hint}");
        assert!(hint.contains("open failed"), "{hint}");
        assert!(hint.contains("gritty restart devbox"), "{hint}");
    }

    #[test]
    fn tunnel_handshake_context_passthrough_for_local_and_other_errors() {
        // Local ctl socket: no tunnel context regardless of message.
        let e = tunnel_handshake_context(
            anyhow::anyhow!("daemon closed connection"),
            Path::new("/run/g/ctl.sock"),
        );
        assert_eq!(e.to_string(), "daemon closed connection");
        // Tunnel socket but a non-EOF error: untouched.
        let e = tunnel_handshake_context(
            anyhow::anyhow!("handshake rejected"),
            Path::new("/run/g/connect-devbox.sock"),
        );
        assert_eq!(e.to_string(), "handshake rejected");
    }
}
