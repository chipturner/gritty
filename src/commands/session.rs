use std::path::{Path, PathBuf};
use tracing::Instrument;

use gritty::ui;

use super::AutoStart;
use super::util::{
    DaemonProbe, discover_daemon_probes, format_timestamp, host_from_ctl_path, server_request,
};

/// Every session-table column, in [`session_status_cols`] order. This is the
/// `--full` layout; the default table keeps only [`COMPACT_COLUMNS`].
const SESSION_TABLE_HEADERS: [&str; 11] =
    ["ID", "Name", "Cmd", "CWD", "Client", "PTY", "PID", "Created", "Idle", "Linger", "Status"];

/// Indices into [`SESSION_TABLE_HEADERS`] shown by default: what you need to
/// pick or reap a session. ID (names are the addressing handle), PTY, PID and
/// the absolute Created timestamp are diagnostics -- with them the table ran
/// ~130 columns wide on a real host -- and live behind `ls --full` / `--json`.
/// So do Client and Linger, because Status already says who holds a session
/// when its name does not, and when a detached one expires.
const COMPACT_COLUMNS: [usize; 5] = [1, 2, 3, 8, 10];

fn table_headers(full: bool) -> Vec<&'static str> {
    select_columns(SESSION_TABLE_HEADERS, full)
}

/// One rendered table row for `s` in the requested layout.
fn table_row(
    s: &gritty::protocol::SessionEntry,
    now: u64,
    client_name: &str,
    full: bool,
) -> Vec<String> {
    select_columns(session_status_cols(s, now, client_name), full)
}

fn select_columns<T>(all: impl IntoIterator<Item = T>, full: bool) -> Vec<T> {
    all.into_iter()
        .enumerate()
        .filter(|(i, _)| full || COMPACT_COLUMNS.contains(i))
        .map(|(_, col)| col)
        .collect()
}

fn client_config(
    name: &str,
    session_id: u32,
    ctl_path: &Path,
    settings: &gritty::config::SessionSettings,
    server_id: u64,
) -> gritty::client::ClientConfig {
    gritty::client::ClientConfig {
        session: name.to_string(),
        session_id,
        ctl_path: ctl_path.to_path_buf(),
        env_vars: vec![],
        no_escape: settings.no_escape,
        forward_agent: settings.forward_agent,
        agent_idle_timeout: settings.agent_idle_timeout,
        forward_open: settings.forward_open,
        oauth_redirect: settings.oauth_redirect,
        oauth_timeout: settings.oauth_timeout,
        heartbeat_interval: settings.heartbeat_interval,
        heartbeat_timeout: settings.heartbeat_timeout,
        client_name: settings.client_name.clone(),
        expected_server_id: server_id,
        device_id: gritty::get_or_create_device_id(),
    }
}

/// Boolean options for [`connect_session`], grouped into one struct because
/// seven adjacent bare `bool` parameters are silently transposable at the call
/// site (mirrors the existing `SessionSettings` grouping pattern).
pub(crate) struct ConnectFlags {
    pub(crate) detach: bool,
    pub(crate) no_create: bool,
    pub(crate) force: bool,
    pub(crate) pick: bool,
    pub(crate) no_pick: bool,
    pub(crate) new_session: bool,
    pub(crate) wait: bool,
    /// Resolved linger duration (seconds; 0 = never) to send in
    /// `NewSession`. Computed in main from `--linger` / config and the
    /// named-vs-unnamed heuristic.
    pub(crate) linger_secs: u64,
    /// True iff `linger_secs` came from the `--linger` CLI flag (not
    /// just config). When attaching to an *existing* session, an
    /// explicit flag is applied via `SetLinger` so it isn't silently
    /// dropped; a config-derived value is not (config governs creation,
    /// not every attach).
    pub(crate) linger_from_cli: bool,
}

pub(crate) async fn connect_session(
    session: Option<String>,
    command: Option<String>,
    flags: ConnectFlags,
    settings: gritty::config::SessionSettings,
    ctl_path: PathBuf,
    auto_start_mode: AutoStart,
) -> anyhow::Result<()> {
    use futures_util::{SinkExt, StreamExt};
    use gritty::protocol::{Frame, FrameCodec};
    use tokio_util::codec::Framed;

    let ConnectFlags {
        detach,
        no_create,
        force,
        pick,
        no_pick,
        new_session,
        wait,
        linger_secs,
        linger_from_cli,
    } = flags;

    // Attaching puts stdin into raw mode, which a pipe or /dev/null can't do.
    // Refuse before talking to the daemon: failing later (at raw-mode time)
    // used to leave behind the session this scripted invocation just created.
    if !detach && !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        anyhow::bail!(
            "stdin is not a terminal, so there is nothing to attach\n  \
             use `connect -d` to create a session without attaching"
        );
    }

    // Resolve the session name. An explicit name or the interactive picker
    // can be resolved up front; -n/--new must wait until connect_or_start has
    // proven the socket reachable.
    // Unnamed `-d` means "make me a background session": it takes the next
    // free slot like -n. (Auto-attach/picker semantics -- find something to
    // attach to -- have nothing to offer a command that never attaches.)
    // `--no-pick` still pins it to slot 0 for scripts that want exactly that.
    let (preliminary_name, picker_force) = match &session {
        Some(name) => (Some(name.clone()), false),
        None if new_session || (detach && !no_pick) => (None, false),
        None => {
            let (n, _picked, pf) =
                pick_session(pick, no_pick, &ctl_path, &settings.client_name).await;
            (Some(n), pf)
        }
    };
    let force = force || picker_force;
    let command_given = command.is_some();
    let session_command = command.unwrap_or_default();

    let (stream, _auto_started) =
        super::util::connect_or_start(&ctl_path, &auto_start_mode, wait).await?;

    // -n/--new: resolve the auto-name only now. Resolving it before
    // connect_or_start collapses to `<client>/0` whenever the local tunnel
    // socket is down (e.g. after a laptop reboot), and the attach-first path
    // would then silently attach to a pre-existing remote `0` instead
    // of creating a fresh integer-slot session -- violating the --new contract.
    // `-` is resolved here rather than left to the daemon so every line that
    // names the session (`attached X`, `-d`'s `X exists`, `~#`) shows the
    // real name instead of a literal `-`. It can only ever refer to an
    // existing session, so it also implies --no-create (the referent could
    // die between the lookup and the attach).
    let from_dash = preliminary_name.as_deref() == Some("-");
    let no_create = no_create || from_dash;
    let name = match preliminary_name {
        Some(_) if from_dash => resolve_last_attached(&ctl_path).await?,
        Some(n) => n,
        None => auto_new_session_name(&ctl_path, &settings.client_name).await,
    };
    // Everything a human reads uses the same form as `ls`: own prefix
    // elided, foreign prefixes kept. The wire `name` goes on the wire and
    // into log spans. Typing the elided form re-prefixes to the same wire
    // name, so suggested commands built from it stay copy-pasteable.
    let shown = gritty::naming::display_session_name(&name, &settings.client_name).to_string();

    // Carry current terminal size so the server can resize the PTY before
    // replaying scrollback/ring buffer on reconnect. Zero for probe-only.
    let (attach_cols, attach_rows) =
        if detach { (0, 0) } else { gritty::client::get_terminal_size() };

    // Attach first. The first attempt rides the connection connect_or_start
    // already opened; a take-over confirmed at the prompt retries with
    // `force` on a fresh one (the daemon closes the connection with the
    // AlreadyAttached error).
    let mut force = force;
    let mut pending_stream = Some(stream);
    let mut holder: Option<String> = None;
    let (mut framed, server_id, response) = loop {
        let stream = match pending_stream.take() {
            Some(s) => s,
            None => super::util::connect_or_start(&ctl_path, &auto_start_mode, wait).await?.0,
        };
        let mut framed = Framed::new(stream, FrameCodec);
        let info = gritty::handshake(&mut framed, gritty::get_or_create_device_id())
            .await
            .map_err(|e| super::util::tunnel_handshake_context(e, &ctl_path))?;
        gritty::require_matched_version(&info)?;
        framed
            .send(Frame::Attach {
                session: name.clone(),
                client_name: settings.client_name.clone(),
                force,
                no_replay: detach,
                cols: attach_cols,
                rows: attach_rows,
                attach_token: 0,
                // Explicit connect: no prior stream position. attach_token == 0
                // already signals "fresh viewer" to the server, so it replays
                // scrollback context rather than an incremental resume.
                rendered_offset: 0,
                line_dirty: false,
            })
            .await?;
        let response = Frame::expect_from(framed.next().await)?;
        if matches!(
            response,
            Frame::Error { code: gritty::protocol::ErrorCode::AlreadyAttached, .. }
        ) && !force
        {
            holder = holder_of(&ctl_path, &name).await;
            if confirm_takeover(&shown, holder.as_deref()).await {
                force = true;
                continue;
            }
        }
        break (framed, info.server_id, response);
    };

    // `-c` only applies when a session is created; on an existing one it
    // would otherwise vanish without a trace.
    let warn_command_ignored = || {
        if command_given {
            ui::warn(&format!(
                "session {shown} already exists -- -c ignored (its command is not run)"
            ));
        }
    };

    match response {
        Frame::Ok if detach => {
            // Probe succeeded (connect -d): existence confirmed, not attaching.
            // A no-op, so it reads as status rather than as an accomplishment.
            ui::status(&format!("session {shown} exists (not attaching, -d)"));
            warn_command_ignored();
            return Ok(());
        }
        Frame::AttachAck { token: _, session_id } => {
            warn_command_ignored();
            // The session already existed, so `linger_secs` was never sent
            // in a NewSession. If the user passed `--linger` explicitly,
            // apply it now so the flag isn't silently dropped.
            if linger_from_cli {
                framed.send(Frame::SetLinger { session: String::new(), linger_secs }).await?;
            }
            ui::success(&format!("attached {shown}"));
            let client_span = tracing::info_span!("client", session = %name, session_id);
            let code = gritty::client::run(
                framed,
                client_config(&shown, session_id, &ctl_path, &settings, server_id),
            )
            .instrument(client_span)
            .await?;
            std::process::exit(code);
        }
        Frame::Error { code: gritty::protocol::ErrorCode::NoSuchSession, .. } => {
            if no_create {
                anyhow::bail!("no such session: {shown}");
            }
            // Fall through to create
        }
        Frame::Error { code: gritty::protocol::ErrorCode::AlreadyAttached, .. } => {
            // Declined at the prompt, or no terminal to ask on.
            let host = host_from_ctl_path(&ctl_path);
            ui::error(&attached_elsewhere(&shown, holder.as_deref()));
            ui::detail(&format!("gritty connect {host}:{shown} --force   to take over"));
            std::process::exit(1);
        }
        Frame::Error { message, .. } => anyhow::bail!("{message}"),
        other => anyhow::bail!("unexpected response from server: {other:?}"),
    }

    // Create new session -- need a fresh connection since the previous one
    // was consumed by the failed attach
    let (stream, _) = super::util::connect_or_start(&ctl_path, &auto_start_mode, wait).await?;
    let mut framed = Framed::new(stream, FrameCodec);
    let info = gritty::handshake(&mut framed, gritty::get_or_create_device_id())
        .await
        .map_err(|e| super::util::tunnel_handshake_context(e, &ctl_path))?;
    gritty::require_matched_version(&info)?;
    let server_id = info.server_id;
    // Get terminal size for initial PTY dimensions
    let (cols, rows) = crossterm::terminal::size().unwrap_or((0, 0));
    framed
        .send(Frame::NewSession {
            name: name.clone(),
            command: session_command,
            cwd: String::new(),
            cols,
            rows,
            client_name: settings.client_name.clone(),
            linger_secs,
        })
        .await?;

    match Frame::expect_from(framed.next().await)? {
        Frame::SessionCreated { id } => {
            ui::success(&format!("session {shown}"));

            // Daemon emits SessionCreated immediately followed by AttachAck.
            // The token echoes the device_id (client ignores it -- ownership
            // is tracked by the persistent device_id, not an ephemeral token).
            match Frame::expect_from(framed.next().await)? {
                Frame::AttachAck { .. } => {}
                other => anyhow::bail!("unexpected response from server: {other:?}"),
            }

            // Send Env immediately so the server's 2s deferred-spawn deadline
            // is satisfied before -d returns or alert_detached_sessions runs
            // its own multi-RTT round-trip.
            framed.send(Frame::Env { vars: gritty::collect_env_vars() }).await?;

            if detach {
                // Drop our connection, then don't return until the daemon has
                // registered the detach. Otherwise `-d` exits a few
                // milliseconds before the session task notices our EOF, and
                // whatever the script runs next (`connect`, `prune`, `ls`)
                // sees the session as attached.
                drop(framed);
                wait_until_detached(&ctl_path, id).await;
                return Ok(());
            }

            // Alert about other detached sessions
            alert_detached_sessions(&name, &ctl_path, &settings.client_name).await;

            let client_span = tracing::info_span!("client", session = %name, session_id = id);
            let code = gritty::client::run(
                framed,
                client_config(&shown, id, &ctl_path, &settings, server_id),
            )
            .instrument(client_span)
            .await?;
            std::process::exit(code);
        }
        Frame::Error { message, .. } => anyhow::bail!("{message}"),
        other => anyhow::bail!("unexpected response from server: {other:?}"),
    }
}

/// Resolve the `-` target to the wire name of the host's last-attached
/// session, using the same `is_last_attached` flag the daemon itself would
/// consult for a `-` attach.
async fn resolve_last_attached(ctl_path: &Path) -> anyhow::Result<String> {
    Ok(session_wire_name(&super::util::resolve_session(ctl_path, "-").await?))
}

/// Who currently holds a session, per the daemon's listing (the client name
/// recorded at its last attach); `None` when unknown.
async fn holder_of(ctl_path: &Path, wire_name: &str) -> Option<String> {
    super::util::resolve_session(ctl_path, wire_name)
        .await
        .ok()
        .map(|e| e.client_name)
        .filter(|c| !c.is_empty())
}

fn attached_elsewhere(shown: &str, holder: Option<&str>) -> String {
    match holder {
        Some(holder) => format!("session {shown} is already attached by {holder}"),
        None => format!("session {shown} is already attached elsewhere"),
    }
}

/// On AlreadyAttached, ask whether to take the session over -- but only when
/// there is a terminal to ask on; scripts get the error and the `--force`
/// hint. Anything but an explicit yes declines.
async fn confirm_takeover(shown: &str, holder: Option<&str>) -> bool {
    use std::io::IsTerminal;

    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return false;
    }
    eprint!("{} -- take it over? [y/N] ", attached_elsewhere(shown, holder));
    let answer = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map(|_| line)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default();
    is_yes(&answer)
}

fn is_yes(answer: &str) -> bool {
    matches!(answer.trim(), "y" | "Y" | "yes" | "YES" | "Yes")
}

/// Block until the daemon lists session `id` as detached (or it is gone).
/// The state itself is the signal; the deadline is only a safety cap so a
/// wedged daemon can't hang a script -- in that case `-d` degrades to the old
/// fire-and-forget behavior.
async fn wait_until_detached(ctl_path: &Path, id: u32) {
    use gritty::protocol::Frame;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match server_request(ctl_path, Frame::ListSessions).await {
            Ok(Frame::SessionInfo { sessions })
                if !sessions.iter().any(|s| s.id == id && s.attached) =>
            {
                return;
            }
            Ok(_) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            _ => return,
        }
    }
}

/// Resolve `-n`/`--new` to the next auto-named session slot: the first free
/// integer slot in this client's namespace (`<client>/0`, `<client>/1`, ...).
/// Falls back to `<client>/0` if the server can't be reached -- the connect
/// flow auto-starts the daemon and will re-attempt anyway.
async fn auto_new_session_name(ctl_path: &Path, client_name: &str) -> String {
    use gritty::protocol::Frame;

    let sessions = match server_request(ctl_path, Frame::ListSessions).await {
        Ok(Frame::SessionInfo { sessions }) => sessions,
        _ => return gritty::naming::resolve_session_name("0", client_name),
    };
    suggest_name(&build_rows(&sessions, client_name), client_name)
}

async fn pick_session(
    pick: bool,
    no_pick: bool,
    ctl_path: &Path,
    client_name: &str,
) -> (String, bool, bool) {
    use gritty::protocol::Frame;

    let default_wire = gritty::naming::resolve_session_name("0", client_name);

    if no_pick {
        return (default_wire, false, false);
    }

    let sessions = match server_request(ctl_path, Frame::ListSessions).await {
        Ok(Frame::SessionInfo { sessions }) => sessions,
        _ => return (default_wire, false, false),
    };

    let host = host_from_ctl_path(ctl_path);

    if pick {
        return pick_or_list(&host, &sessions, ctl_path, client_name).await;
    }

    match auto_attach_target(&sessions, client_name) {
        Some(name) => (name, false, false),
        None => pick_or_list(&host, &sessions, ctl_path, client_name).await,
    }
}

/// Decide the auto-attach target for `gritty connect host` (no session name).
/// Returns `Some(wire_name)` when the choice is unambiguous, `None` when the
/// caller should fall through to the picker.
///
/// Only sessions in `<client_name>/*` count -- foreign-namespace sessions
/// (other clients' or legacy unprefixed names) are ignored entirely. That
/// means a stale `default` left by an older gritty doesn't block creating
/// `<client>/0`, and a teammate's `pat/work` doesn't get silently adopted.
/// Reach those explicitly with the literal slash-bearing form
/// (`gritty c host:other/name`).
fn auto_attach_target(
    sessions: &[gritty::protocol::SessionEntry],
    client_name: &str,
) -> Option<String> {
    let prefix = format!("{client_name}/");
    let mine: Vec<&gritty::protocol::SessionEntry> =
        sessions.iter().filter(|s| s.name.starts_with(&prefix)).collect();

    if mine.is_empty() {
        return Some(gritty::naming::resolve_session_name("0", client_name));
    }

    let detached: Vec<&gritty::protocol::SessionEntry> =
        mine.iter().filter(|s| !s.attached).copied().collect();

    if detached.len() == 1 {
        return Some(session_wire_name(detached[0]));
    }

    None
}

/// The wire name of a session: its `name` field, or the numeric id as a string
/// for an unnamed session. Always passed back to the server verbatim, never
/// elided.
fn session_wire_name(s: &gritty::protocol::SessionEntry) -> String {
    if s.name.is_empty() { s.id.to_string() } else { s.name.clone() }
}

/// Suggest a wire name for a new session in this client's namespace. Returns
/// the lowest-numbered free slot `<client>/N` starting at 0. Non-integer
/// names (e.g. user-given labels, legacy `default` / `session-N`) do not
/// occupy integer slots, so they are ignored by the scan.
fn suggest_name(rows: &[Row], client_name: &str) -> String {
    for n in 0u32.. {
        let candidate = gritty::naming::resolve_session_name(&n.to_string(), client_name);
        if !rows.iter().any(|r| r.name == candidate) {
            return candidate;
        }
    }
    unreachable!()
}

/// The non-interactive stand-in for the picker: a headline plus one
/// copy-pasteable `gritty connect` per session, in `ls`'s display form (typing
/// the elided name re-prefixes to the same session; foreign names are shown,
/// and typed, in full). The headline reflects why a choice is needed: every
/// candidate is attached (needs `--force`), or there are several to choose
/// from.
fn session_list_lines(
    host: &str,
    sessions: &[gritty::protocol::SessionEntry],
    client_name: &str,
) -> (String, Vec<String>) {
    let headline = if sessions.iter().all(|s| s.attached) {
        format!("every session on {host} is already attached -- pick one to take over:")
    } else {
        format!("multiple sessions on {host} -- specify one:")
    };
    let lines = sessions
        .iter()
        .map(|s| {
            let wire = session_wire_name(s);
            let shown = gritty::naming::display_session_name(&wire, client_name);
            if s.attached {
                format!("  gritty connect {host}:{shown} --force     (attached)")
            } else {
                format!("  gritty connect {host}:{shown}")
            }
        })
        .collect();
    (headline, lines)
}

fn print_session_list(host: &str, sessions: &[gritty::protocol::SessionEntry], client_name: &str) {
    let (headline, lines) = session_list_lines(host, sessions, client_name);
    ui::error(&headline);
    for line in lines {
        anstream::eprintln!("{line}");
    }
}

/// Show picker (TUI if stderr is a TTY, static list otherwise).
/// Returns `(name, true)` for interactive pick, or exits on abort/non-TTY.
async fn pick_or_list(
    host: &str,
    sessions: &[gritty::protocol::SessionEntry],
    ctl_path: &Path,
    client_name: &str,
) -> (String, bool, bool) {
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        match tui_pick_session(host, sessions, ctl_path, client_name).await {
            Some((name, force)) => (name, true, force),
            None => std::process::exit(1),
        }
    } else {
        print_session_list(host, sessions, client_name);
        std::process::exit(1);
    }
}

struct Row {
    id: u32, // server session id -- stable across list refreshes
    /// Wire name: what every action (attach, rename, kill) sends.
    name: String,
    /// What the user sees and edits: `name` with the own-client prefix
    /// elided, exactly as `ls` shows it (foreign names stay in full).
    display: String,
    attached: bool,
    idle: String,
    cmd: String,
    cwd: String,
    client: String,
    hotkey: Option<char>, // '1'-'9' for first 9 rows
}

fn build_rows(sessions: &[gritty::protocol::SessionEntry], client_name: &str) -> Vec<Row> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Sort own-namespace sessions first so the picker (and its `1`-`9` hotkeys)
    // surface your own sessions ahead of foreign/legacy ones. Stable so the
    // server's id-order survives within each group.
    let prefix = format!("{client_name}/");
    let mut ordered: Vec<&gritty::protocol::SessionEntry> = sessions.iter().collect();
    ordered.sort_by_key(|s| !s.name.starts_with(&prefix));
    ordered
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let name = session_wire_name(s);
            let display = gritty::naming::display_session_name(&name, client_name).to_string();
            Row {
                id: s.id,
                name,
                display,
                attached: s.attached,
                idle: super::util::format_idle(now, s.last_activity),
                cmd: s.foreground_cmd.clone(),
                cwd: shorten_home(&s.cwd),
                client: s.client_name.clone(),
                hotkey: if i < 9 { Some((b'1' + i as u8) as char) } else { None },
            }
        })
        .collect()
}

/// The aligned, unstyled body of a picker: `(header, one line per row)`, in
/// the same columns `ls` shows (Name, Idle, Cmd, Client, CWD, plus an
/// `(attached)` column only when some row needs it) and through the same
/// column engine, so wide characters line up. Callers prepend their own
/// gutter (pointer, mark, hotkey) and style whole lines. Empty when there are
/// no rows.
fn picker_lines(rows: &[Row]) -> (String, Vec<String>) {
    let tagged = rows.iter().any(|r| r.attached);
    let mut headers = vec!["Name"];
    if tagged {
        headers.push("");
    }
    headers.extend(["Idle", "Cmd", "Client", "CWD"]);
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let mut c = vec![r.display.clone()];
            if tagged {
                c.push(if r.attached { "(attached)" } else { "" }.to_string());
            }
            c.extend([r.idle.clone(), r.cmd.clone(), r.client.clone(), r.cwd.clone()]);
            c
        })
        .collect();
    let mut lines = gritty::table::format_table(&headers, &cells);
    if lines.is_empty() {
        return (String::new(), Vec::new());
    }
    let header = lines.remove(0);
    (header, lines)
}

/// Style one picker body line: the cursor row in bold green, attached rows
/// (which plain Enter would refuse) dimmed, everything else plain.
fn style_picker_line(line: &str, at_cursor: bool, attached: bool) -> String {
    match (at_cursor, attached) {
        (true, _) => format!("\x1b[32;1m{line}\x1b[0m"),
        (false, true) => format!("\x1b[2m{line}\x1b[0m"),
        (false, false) => line.to_string(),
    }
}

fn hotkey_label(row: &Row) -> String {
    row.hotkey.map_or_else(|| "  ".to_string(), |c| format!("{c})"))
}

const PICKER_POINTER: &str = "\x1b[32;1m\u{25b8}\x1b[0m";

/// Where the picker's cursor starts: the first *displayed* row that can be
/// attached as-is (own sessions sort first, so that's the user's own first
/// detached one), else the "new session" row at `rows.len()` -- Enter on an
/// attached row is refused without force, so it makes a poor default.
/// Must be computed over the displayed rows, not the server's list: the two
/// orders differ whenever a foreign session has a lower id.
fn initial_cursor(rows: &[Row]) -> usize {
    rows.iter().position(|r| !r.attached).unwrap_or(rows.len())
}

/// Render a session's cwd home-relative. The daemon that reported it serves
/// exactly one uid, so a path under *any* home-directory layout (`/home/u`,
/// `/Users/u`, `/root`, macOS's `/var/root`) is that user's home; the local
/// `$HOME` is deliberately not consulted, since for remote hosts it differs.
fn shorten_home(path: &str) -> String {
    let home_len = if let Some(rest) =
        path.strip_prefix("/home/").or_else(|| path.strip_prefix("/Users/"))
    {
        // The user segment must be non-empty: `/home` alone is not a home.
        match rest.split('/').next() {
            Some(user) if !user.is_empty() => path.len() - rest.len() + user.len(),
            _ => return path.to_string(),
        }
    } else if let Some(root) = ["/var/root", "/root"].into_iter().find(|r| path.starts_with(r)) {
        root.len()
    } else {
        return path.to_string();
    };
    match &path[home_len..] {
        rest if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// Restores the terminal on drop: cursor visible, raw mode off. Shared by the
/// connect picker and the prune mark-picker so an early return or panic never
/// leaves the terminal raw.
struct PickerTermGuard;
impl Drop for PickerTermGuard {
    fn drop(&mut self) {
        use std::io::Write;
        let _ = write!(std::io::stderr(), "\x1b[?25h");
        let _ = std::io::stderr().flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Erase the last `n` rendered picker lines and leave the cursor at the top,
/// ready to redraw (or hand the area back to the shell).
fn erase_picker_lines(stderr: &mut std::io::Stderr, n: usize) {
    use std::io::Write;
    if n == 0 {
        return;
    }
    let _ = write!(stderr, "\x1b[{n}A");
    for _ in 0..n {
        let _ = write!(stderr, "\x1b[2K\r\n");
    }
    let _ = write!(stderr, "\x1b[{n}A");
}

/// Interactive session picker. Returns selected session name (wire form), or
/// None on abort. `client_name` is the ambient prefix used to elide own-namespace
/// names in display and to namespace newly-suggested names.
async fn tui_pick_session(
    host: &str,
    sessions: &[gritty::protocol::SessionEntry],
    ctl_path: &Path,
    client_name: &str,
) -> Option<(String, bool)> {
    use crossterm::{
        event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
        terminal,
    };
    use std::io::Write;

    let mut stderr = std::io::stderr();

    let mut rows = build_rows(sessions, client_name);
    let mut cursor = initial_cursor(&rows);

    enum Mode {
        Pick,
        Input { buf: String, cursor_pos: usize, rename_of: Option<String> },
        ConfirmKill,
    }

    let mut mode = Mode::Pick;
    // Last server error from an in-picker rename/kill, shown until the next
    // attempt. Without it a rejected rename/kill is a silent no-op.
    let mut status: Option<String> = None;
    let mut prev_total_lines: usize = 0;

    // Enter raw mode
    let _ = terminal::enable_raw_mode();
    let _ = write!(stderr, "\x1b[?25l"); // hide cursor
    let _term_guard = PickerTermGuard;

    fn prev_char_boundary(s: &str, mut pos: usize) -> usize {
        while pos > 0 {
            pos -= 1;
            if s.is_char_boundary(pos) {
                break;
            }
        }
        pos
    }
    fn next_char_boundary(s: &str, pos: usize) -> usize {
        s[pos..].chars().next().map_or(pos, |c| pos + c.len_utf8())
    }

    let render = |stderr: &mut std::io::Stderr,
                  rows: &[Row],
                  cursor: usize,
                  mode: &Mode,
                  status: Option<&str>,
                  prev_total_lines: usize| {
        let (header, lines) = picker_lines(rows);
        // title + column header (only with rows) + rows + new-session/input
        // row + hint, plus an optional status line.
        let total_lines =
            1 + usize::from(!rows.is_empty()) + rows.len() + 1 + 1 + usize::from(status.is_some());

        erase_picker_lines(stderr, prev_total_lines);

        let picking = matches!(mode, Mode::Pick | Mode::ConfirmKill);
        // The text cursor is only meaningful while editing a name.
        let _ = write!(stderr, "{}", if picking { "\x1b[?25l" } else { "\x1b[?25h" });

        let _ = write!(stderr, "\x1b[36;1mPick a session on {host}:\x1b[0m\r\n");
        if !rows.is_empty() {
            // Gutter matches the rows' `▸ 1) ` prefix so the header aligns.
            let _ = write!(stderr, "     \x1b[2m{header}\x1b[0m\r\n");
        }
        for (i, (row, line)) in rows.iter().zip(&lines).enumerate() {
            let at_cursor = picking && i == cursor;
            let pointer = if at_cursor { PICKER_POINTER } else { " " };
            let _ = write!(
                stderr,
                "{pointer} \x1b[2m{}\x1b[0m {}\r\n",
                hotkey_label(row),
                style_picker_line(line, at_cursor, row.attached)
            );
        }
        // The new-session row doubles as the input line while naming/renaming.
        let suggested_wire = suggest_name(rows, client_name);
        let suggested = gritty::naming::display_session_name(&suggested_wire, client_name);
        match mode {
            Mode::Pick | Mode::ConfirmKill => {
                if cursor == rows.len() {
                    let _ = write!(
                        stderr,
                        "{PICKER_POINTER} \x1b[2mn)\x1b[0m \x1b[32;1mnew session \x1b[2m({suggested})\x1b[0m\r\n"
                    );
                } else {
                    let _ = write!(stderr, "  \x1b[2mn) new session ({suggested})\x1b[0m\r\n");
                }
            }
            Mode::Input { buf, cursor_pos, rename_of } => {
                let prefix = if rename_of.is_some() { "r)" } else { "c)" };
                let (before, after) = buf.split_at(*cursor_pos);
                let cursor_ch = after.chars().next().unwrap_or(' ');
                let rest = if after.is_empty() { "" } else { &after[cursor_ch.len_utf8()..] };
                let _ = write!(
                    stderr,
                    "{PICKER_POINTER} \x1b[2m{prefix}\x1b[0m \x1b[32;1m{before}\x1b[7m{cursor_ch}\x1b[27m{rest}\x1b[0m\r\n"
                );
            }
        }
        let hints = match mode {
            Mode::Pick if rows.is_empty() => {
                "enter/n new session  c new (named)  q quit".to_string()
            }
            Mode::Pick => {
                "\u{2191}\u{2193} move  enter/1-9 attach  f take over  n new  c new (named)  \
                 r rename  x kill  q quit"
                    .to_string()
            }
            Mode::Input { rename_of: Some(_), .. } => "enter rename  esc back".to_string(),
            Mode::Input { .. } => "enter create  esc back".to_string(),
            Mode::ConfirmKill => format!("kill {}? y/n", rows[cursor].display),
        };
        let _ = write!(stderr, "\x1b[2m  {hints}\x1b[0m\r\n");
        if let Some(msg) = status {
            let _ = write!(stderr, "\x1b[31m  {msg}\x1b[0m\r\n");
        }
        let _ = stderr.flush();
        total_lines
    };

    // Initial render
    prev_total_lines =
        render(&mut stderr, &rows, cursor, &mode, status.as_deref(), prev_total_lines);

    let result = loop {
        // Poll-based loop so we can yield to the async runtime
        if !event::poll(std::time::Duration::from_millis(100)).unwrap_or(false) {
            tokio::task::yield_now().await;
            continue;
        }
        let Ok(ev) = event::read() else {
            break None;
        };
        match &mut mode {
            Mode::Pick => match ev {
                Event::Key(KeyEvent {
                    code: KeyCode::Up | KeyCode::Char('k'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    cursor = cursor.saturating_sub(1);
                }
                Event::Key(KeyEvent {
                    code: KeyCode::Down | KeyCode::Char('j'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    if cursor < rows.len() {
                        cursor += 1;
                    }
                }
                Event::Key(KeyEvent { code: KeyCode::Enter, .. }) => {
                    if cursor < rows.len() {
                        break Some((rows[cursor].name.clone(), false));
                    }
                    // On the "new session" row: create immediately with suggested name
                    break Some((suggest_name(&rows, client_name), false));
                }
                // Hotkeys 1-9
                Event::Key(KeyEvent {
                    code: KeyCode::Char(ch @ '1'..='9'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    let idx = (ch as u8 - b'1') as usize;
                    if idx < rows.len() {
                        break Some((rows[idx].name.clone(), false));
                    }
                }
                // 'n' -> create new session immediately with the suggested name
                Event::Key(KeyEvent {
                    code: KeyCode::Char('n'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    break Some((suggest_name(&rows, client_name), false));
                }
                // 'c' -> new session input, prompting to edit the name
                Event::Key(KeyEvent {
                    code: KeyCode::Char('c'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    // Pre-fill the input with the suggested name in display
                    // form (e.g. `0` instead of `mylaptop/0`) so the user
                    // edits the part they care about; the prefix is
                    // re-applied via resolve_session_name on submit.
                    let suggested = suggest_name(&rows, client_name);
                    let name =
                        gritty::naming::display_session_name(&suggested, client_name).to_string();
                    let len = name.len();
                    cursor = rows.len();
                    status = None;
                    mode = Mode::Input { buf: name, cursor_pos: len, rename_of: None };
                }
                // 'x' or Delete -> kill selected session
                Event::Key(KeyEvent {
                    code: KeyCode::Char('x') | KeyCode::Delete,
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    if cursor < rows.len() {
                        status = None;
                        mode = Mode::ConfirmKill;
                    }
                }
                // 'r' -> rename selected session
                Event::Key(KeyEvent {
                    code: KeyCode::Char('r'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    if cursor < rows.len() {
                        // Pre-fill the display form (as `c` does); submit
                        // re-prefixes it, so editing `work` -> `play` renames
                        // within the namespace and a foreign `pat/work` stays
                        // literal.
                        let shown = rows[cursor].display.clone();
                        let len = shown.len();
                        status = None;
                        mode = Mode::Input {
                            buf: shown,
                            cursor_pos: len,
                            rename_of: Some(rows[cursor].name.clone()),
                        };
                    }
                }
                // 'f' -> force-attach (take over) selected session
                Event::Key(KeyEvent {
                    code: KeyCode::Char('f'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    if cursor < rows.len() {
                        break Some((rows[cursor].name.clone(), true));
                    }
                }
                Event::Key(KeyEvent {
                    code: KeyCode::Esc | KeyCode::Char('q'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    break None;
                }
                Event::Key(KeyEvent {
                    code: KeyCode::Char('c') | KeyCode::Char('g'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                }) => {
                    break None;
                }
                _ => continue,
            },
            Mode::ConfirmKill => match ev {
                Event::Key(KeyEvent { code: KeyCode::Char('y'), .. }) => {
                    let kill_name = rows[cursor].name.clone();
                    let ctl = ctl_path.to_path_buf();
                    match server_request(
                        &ctl,
                        gritty::protocol::Frame::KillSession { session: kill_name },
                    )
                    .await
                    {
                        Ok(gritty::protocol::Frame::Ok) => status = None,
                        Ok(gritty::protocol::Frame::Error { message, .. }) => {
                            status = Some(format!("kill failed: {message}"));
                        }
                        other => {
                            status = Some(format!("kill failed: unexpected response {other:?}"));
                        }
                    }
                    // Refresh the list. Killing the last session leaves the
                    // picker open on the new-session row -- the user asked
                    // to kill something, not to be dropped into a fresh
                    // shell; Enter/n creates one, q leaves.
                    if let Ok(gritty::protocol::Frame::SessionInfo { sessions: fresh }) =
                        server_request(&ctl, gritty::protocol::Frame::ListSessions).await
                    {
                        rows = build_rows(&fresh, client_name);
                        // Stay on a real row while any remain (== the new-session
                        // row, index 0, once none do).
                        cursor = cursor.min(rows.len().saturating_sub(1));
                    }
                    mode = Mode::Pick;
                }
                _ => {
                    mode = Mode::Pick;
                }
            },
            Mode::Input { buf, cursor_pos, rename_of } => match ev {
                Event::Key(KeyEvent { code: KeyCode::Enter, .. }) => {
                    let user_input = buf.trim().to_string();
                    // Re-prefix the user's input with our namespace -- the
                    // input was pre-filled with the elided display form.
                    let new_wire = gritty::naming::resolve_session_name(&user_input, client_name);
                    // clone, don't take: on a rejected rename we stay in Input
                    // mode, and `rename_of` must still say this is a rename.
                    if let Some(old_name) = rename_of.clone() {
                        // Rename mode
                        if user_input.is_empty() || new_wire == old_name {
                            mode = Mode::Pick;
                        } else {
                            let ctl = ctl_path.to_path_buf();
                            match server_request(
                                &ctl,
                                gritty::protocol::Frame::RenameSession {
                                    session: old_name,
                                    new_name: new_wire,
                                },
                            )
                            .await
                            {
                                Ok(gritty::protocol::Frame::Ok) => {
                                    status = None;
                                    // Refresh
                                    if let Ok(gritty::protocol::Frame::SessionInfo {
                                        sessions: fresh,
                                    }) =
                                        server_request(&ctl, gritty::protocol::Frame::ListSessions)
                                            .await
                                    {
                                        rows = build_rows(&fresh, client_name);
                                        cursor = cursor.min(rows.len().saturating_sub(1));
                                    }
                                    mode = Mode::Pick;
                                }
                                // Rejected (name collision, invalid name): keep
                                // the user in rename mode with the message.
                                Ok(gritty::protocol::Frame::Error { message, .. }) => {
                                    status = Some(format!("rename failed: {message}"));
                                }
                                other => {
                                    status = Some(format!(
                                        "rename failed: unexpected response {other:?}"
                                    ));
                                }
                            }
                        }
                    } else if user_input.is_empty() {
                        mode = Mode::Pick;
                        cursor = rows.len();
                    } else {
                        break Some((new_wire, false));
                    }
                }
                Event::Key(KeyEvent { code: KeyCode::Esc, .. }) => {
                    let back_to_new = rename_of.is_none();
                    status = None;
                    mode = Mode::Pick;
                    if back_to_new {
                        cursor = rows.len();
                    }
                }
                Event::Key(KeyEvent {
                    code: KeyCode::Char('c') | KeyCode::Char('g'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                }) => {
                    let back_to_new = rename_of.is_none();
                    status = None;
                    mode = Mode::Pick;
                    if back_to_new {
                        cursor = rows.len();
                    }
                }
                // Readline: Ctrl+A -> beginning
                Event::Key(KeyEvent {
                    code: KeyCode::Char('a'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                })
                | Event::Key(KeyEvent { code: KeyCode::Home, .. }) => {
                    *cursor_pos = 0;
                }
                // Readline: Ctrl+E -> end
                Event::Key(KeyEvent {
                    code: KeyCode::Char('e'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                })
                | Event::Key(KeyEvent { code: KeyCode::End, .. }) => {
                    *cursor_pos = buf.len();
                }
                // Readline: Ctrl+U -> kill line
                Event::Key(KeyEvent {
                    code: KeyCode::Char('u'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                }) => {
                    buf.drain(..*cursor_pos);
                    *cursor_pos = 0;
                }
                // Readline: Ctrl+W -> kill word backward
                Event::Key(KeyEvent {
                    code: KeyCode::Char('w'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                }) => {
                    let before = &buf[..*cursor_pos];
                    let trimmed = before.trim_end();
                    let word_start = trimmed.rfind(' ').map_or(0, |i| i + 1);
                    buf.drain(word_start..*cursor_pos);
                    *cursor_pos = word_start;
                }
                // Backspace
                Event::Key(KeyEvent { code: KeyCode::Backspace, .. }) => {
                    if *cursor_pos > 0 {
                        let prev = prev_char_boundary(buf, *cursor_pos);
                        buf.remove(prev);
                        *cursor_pos = prev;
                    }
                }
                // Delete
                Event::Key(KeyEvent { code: KeyCode::Delete, .. }) => {
                    if *cursor_pos < buf.len() {
                        buf.remove(*cursor_pos);
                    }
                }
                // Left arrow / Ctrl+B
                Event::Key(KeyEvent { code: KeyCode::Left, .. })
                | Event::Key(KeyEvent {
                    code: KeyCode::Char('b'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                }) => {
                    *cursor_pos = prev_char_boundary(buf, *cursor_pos);
                }
                // Right arrow / Ctrl+F
                Event::Key(KeyEvent { code: KeyCode::Right, .. })
                | Event::Key(KeyEvent {
                    code: KeyCode::Char('f'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                }) => {
                    *cursor_pos = next_char_boundary(buf, *cursor_pos);
                }
                // Typing
                Event::Key(KeyEvent {
                    code: KeyCode::Char(ch),
                    modifiers: KeyModifiers::NONE | KeyModifiers::SHIFT,
                    ..
                }) => {
                    buf.insert(*cursor_pos, ch);
                    *cursor_pos += ch.len_utf8();
                }
                _ => continue,
            },
        }
        prev_total_lines =
            render(&mut stderr, &rows, cursor, &mode, status.as_deref(), prev_total_lines);
    };

    // Cleanup: erase picker lines (terminal restore handled by PickerTermGuard)
    erase_picker_lines(&mut stderr, prev_total_lines);
    let _ = stderr.flush();

    result
}

/// After creating a new session, show a hint if there are other detached
/// sessions the user might have forgotten about. Names are shown with our
/// own client prefix elided.
async fn alert_detached_sessions(current_name: &str, ctl_path: &Path, client_name: &str) {
    use gritty::protocol::Frame;

    let ctl_path_buf = ctl_path.to_path_buf();
    let Ok(resp) = server_request(&ctl_path_buf, Frame::ListSessions).await else {
        return;
    };
    let Frame::SessionInfo { sessions } = resp else {
        return;
    };
    let detached: Vec<_> =
        sessions.iter().filter(|s| !s.attached && session_wire_name(s) != current_name).collect();
    if detached.is_empty() {
        return;
    }
    let names: Vec<_> = detached
        .iter()
        .map(|s| {
            let wire = session_wire_name(s);
            gritty::naming::display_session_name(&wire, client_name).to_string()
        })
        .collect();
    ui::status(&format!("detached sessions: {}", names.join(", ")));
}

pub(crate) async fn tail_session(
    target: String,
    ctl_path: PathBuf,
    client_name: &str,
) -> anyhow::Result<i32> {
    use futures_util::{SinkExt, StreamExt};
    use gritty::protocol::Frame;

    // Resolve the target before opening the tail stream: reconnect reuses the
    // numeric id (the typed target may be `-`, or a name that gets renamed
    // while we're tailing), and the status line names the session the way
    // `ls` does rather than echoing `-`.
    let entry = super::util::resolve_session(&ctl_path, &target).await?;
    let session_id = entry.id;
    let shown =
        gritty::naming::display_session_name(&session_wire_name(&entry), client_name).to_string();

    let (mut framed, info) = super::util::connect_handshaked(&ctl_path, true).await?;
    let server_id = info.server_id;
    framed.send(Frame::Tail { session: session_id.to_string() }).await?;

    match Frame::expect_from(framed.next().await)? {
        Frame::Ok => {
            ui::status(&format!("tailing {shown} (read-only)"));
            gritty::client::tail(
                session_id,
                framed,
                &ctl_path,
                server_id,
                gritty::get_or_create_device_id(),
            )
            .await
        }
        Frame::Error { message, .. } => anyhow::bail!("{message}"),
        other => anyhow::bail!("unexpected response from server: {other:?}"),
    }
}

pub(crate) async fn rename_session(
    target: String,
    new_name: String,
    ctl_path: PathBuf,
    client_name: &str,
) -> anyhow::Result<()> {
    use gritty::protocol::Frame;

    // `-` is resolved here (as connect/tail do) so the confirmation names
    // the session that was actually renamed.
    let target = if target == "-" {
        session_wire_name(&super::util::resolve_session(&ctl_path, "-").await?)
    } else {
        target
    };
    match server_request(
        &ctl_path,
        Frame::RenameSession { session: target.clone(), new_name: new_name.clone() },
    )
    .await?
    {
        Frame::Ok => {
            let display =
                |wire: &str| gritty::naming::display_session_name(wire, client_name).to_string();
            ui::success(&format!("renamed {} -> {}", display(&target), display(&new_name)));
            Ok(())
        }
        Frame::Error { message, .. } => anyhow::bail!("{message}"),
        other => anyhow::bail!("unexpected response from server: {other:?}"),
    }
}

/// How a single `kill-session` argument resolves: a session to kill on a
/// host, or a bare host name (no session part).
#[derive(Debug, PartialEq, Eq)]
enum KillTarget {
    Session { host: String, session: String },
    HostOnly(String),
}

/// Parse one `kill-session` argument. `host:session` splits as usual; a bare
/// word (no `:`) is a host when it names a known one (`local`, an existing
/// tunnel, or a configured alias), otherwise it's a session on `local` -- so
/// reaping after a bare `gritty ls` is just `gritty kill-session 3 5 work`.
fn parse_kill_target(
    config: &gritty::config::ConfigFile,
    target: &str,
    known_tunnels: &[String],
) -> KillTarget {
    if target.contains(':') {
        let (host, session) = super::util::parse_target(config, target);
        return match session {
            Some(session) => KillTarget::Session { host, session },
            None => KillTarget::HostOnly(host),
        };
    }
    // A bare word that resolves through an alias is unambiguously a host --
    // aliases are only ever configured for connections.
    let canonical = config.canonical_host_quiet(target);
    if canonical != target || target == "local" || known_tunnels.iter().any(|t| t == target) {
        return KillTarget::HostOnly(canonical);
    }
    KillTarget::Session { host: "local".to_string(), session: target.to_string() }
}

/// Kill one session, addressed exactly as `connect` addresses it: the input is
/// namespace-resolved (`3` -> `mylaptop/3`) and that is the only lookup. (A
/// fallback to the raw daemon id went away with `ls`'s ID column -- names are
/// the one addressing handle; `prune` and `--json` still see ids.)
async fn kill_one(user_session: &str, client_name: &str, ctl_path: &Path) -> anyhow::Result<()> {
    use gritty::protocol::Frame;

    let wire = gritty::naming::resolve_session_name(user_session, client_name);
    let shown = gritty::naming::display_session_name(&wire, client_name).to_string();
    match server_request(ctl_path, Frame::KillSession { session: wire }).await? {
        Frame::Ok => {
            ui::success(&format!("session {shown} killed"));
            Ok(())
        }
        // The daemon phrases this with the wire name; keep the display form.
        Frame::Error { code: gritty::protocol::ErrorCode::NoSuchSession, .. } => {
            anyhow::bail!("no such session: {shown}")
        }
        Frame::Error { message, .. } => anyhow::bail!("{message}"),
        other => anyhow::bail!("unexpected response from server: {other:?}"),
    }
}

/// Kill one or more sessions. Each target is parsed by [`parse_kill_target`];
/// a bare known host name lists that host's sessions instead of killing
/// anything (same as `kill-session` with no arguments). Failures don't stop
/// the remaining targets -- they're reported per target and summarized at the
/// end.
pub(crate) async fn kill_sessions(
    targets: &[String],
    ctl_socket: Option<&Path>,
    config: &gritty::config::ConfigFile,
) -> anyhow::Result<()> {
    let known_tunnels = gritty::connect::enumerate_tunnels();
    let mut failed = 0usize;
    for target in targets {
        let result = match parse_kill_target(config, target, &known_tunnels) {
            KillTarget::HostOnly(host) => {
                let ctl_path =
                    super::util::resolve_ctl_path(ctl_socket.map(Path::to_path_buf), Some(&host))?;
                let client_name = config.resolve_session(Some(&host)).client_name;
                // Always bails with the host's session listing.
                return suggest_session("kill-session", &host, &ctl_path, &client_name).await;
            }
            KillTarget::Session { host, session } => {
                let ctl_path =
                    super::util::resolve_ctl_path(ctl_socket.map(Path::to_path_buf), Some(&host))?;
                let client_name = config.resolve_session(Some(&host)).client_name;
                kill_one(&session, &client_name, &ctl_path).await
            }
        };
        match result {
            // A lone target's error stands on its own (kill_one's messages
            // name the session); attribution and a summary only earn their
            // lines when several targets are in play.
            Err(e) if targets.len() == 1 => return Err(e),
            Err(e) => {
                ui::error(&format!("{target}: {e:#}"));
                failed += 1;
            }
            Ok(()) => {}
        }
    }
    if failed > 0 {
        anyhow::bail!("failed to kill {failed} of {}", ui::count(targets.len(), "session"));
    }
    Ok(())
}

/// Select prune victims. Attached sessions are never selected -- prune exists
/// to reap sessions nobody is using, and a rebooted client by definition has
/// nothing attached. Otherwise every present filter must pass:
///
/// - `clients`: the session's creator namespace (the wire-name prefix before
///   `/`) must equal one of the given names. Legacy unprefixed names have no
///   namespace and match no client.
/// - `idle_secs`: at least this long since the last terminal activity.
///   `last_activity == 0` (an older server that doesn't track it) never
///   matches -- unknown is not the same as idle.
/// - `all`: select every detached session (the caller guarantees `all` is
///   mutually exclusive with the filters).
fn prune_selection<'a>(
    sessions: &'a [gritty::protocol::SessionEntry],
    now: u64,
    clients: &[String],
    idle_secs: Option<u64>,
    all: bool,
) -> Vec<&'a gritty::protocol::SessionEntry> {
    sessions
        .iter()
        .filter(|s| !s.attached)
        .filter(|s| {
            if all {
                return true;
            }
            if !clients.is_empty() {
                let namespace = s.name.split_once('/').map(|(ns, _)| ns);
                if !namespace.is_some_and(|ns| clients.iter().any(|c| c == ns)) {
                    return false;
                }
            }
            if let Some(min) = idle_secs
                && (s.last_activity == 0 || now.saturating_sub(s.last_activity) < min)
            {
                return false;
            }
            true
        })
        .collect()
}

/// Toggle the whole candidate set: if every id is already marked, clear them
/// all; otherwise mark them all. Marks are keyed by session ID, not row
/// index, so they stay attached to the right session.
fn toggle_all_marks(marked: &mut std::collections::HashSet<u32>, ids: &[u32]) {
    if ids.iter().all(|id| marked.contains(id)) {
        for id in ids {
            marked.remove(id);
        }
    } else {
        marked.extend(ids.iter().copied());
    }
}

/// Interactive multi-select for `prune --pick`: space marks, enter kills the
/// marked set after a y/n confirm. Returns the marked sessions (in candidate
/// order) once confirmed, or `None` on abort. All candidates are detached --
/// `prune_selection` never offers attached sessions.
async fn tui_mark_sessions(
    host: &str,
    candidates: &[gritty::protocol::SessionEntry],
    client_name: &str,
) -> Option<Vec<gritty::protocol::SessionEntry>> {
    use crossterm::{
        event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
        terminal,
    };
    use std::collections::HashSet;
    use std::io::Write;

    let mut stderr = std::io::stderr();
    let rows = build_rows(candidates, client_name);
    let ids: Vec<u32> = rows.iter().map(|r| r.id).collect();
    let mut cursor = 0usize;
    let mut marked: HashSet<u32> = HashSet::new();
    let mut confirm = false;
    let mut status: Option<String> = None;

    let _ = terminal::enable_raw_mode();
    let _ = write!(stderr, "\x1b[?25l"); // hide cursor
    let _term_guard = PickerTermGuard;

    let (header, lines) = picker_lines(&rows);
    let render = |stderr: &mut std::io::Stderr,
                  cursor: usize,
                  marked: &HashSet<u32>,
                  confirm: bool,
                  status: Option<&str>,
                  prev_total_lines: usize| {
        // title + column header + rows + hint, plus an optional status line.
        let total_lines = 2 + rows.len() + 1 + usize::from(status.is_some());

        erase_picker_lines(stderr, prev_total_lines);

        let _ = write!(stderr, "\x1b[36;1mPrune sessions on {host} -- mark and kill:\x1b[0m\r\n");
        // Gutter matches the rows' `▸ [x] 1) ` prefix so the header aligns.
        let _ = write!(stderr, "         \x1b[2m{header}\x1b[0m\r\n");
        for (i, (row, line)) in rows.iter().zip(&lines).enumerate() {
            let at_cursor = i == cursor;
            let pointer = if at_cursor { PICKER_POINTER } else { " " };
            let mark = if marked.contains(&row.id) { "\x1b[31;1m[x]\x1b[0m" } else { "[ ]" };
            let _ = write!(
                stderr,
                "{pointer} {mark} \x1b[2m{}\x1b[0m {}\r\n",
                hotkey_label(row),
                style_picker_line(line, at_cursor, row.attached)
            );
        }
        if confirm {
            let _ = write!(
                stderr,
                "\x1b[31;1m  kill {}? y/n\x1b[0m\r\n",
                ui::count(marked.len(), "session")
            );
        } else {
            let _ = write!(
                stderr,
                "\x1b[2m  \u{2191}\u{2193} move  space mark  a mark all  1-9 toggle  enter kill marked  q quit\x1b[0m\r\n"
            );
        }
        if let Some(msg) = status {
            let _ = write!(stderr, "\x1b[31m  {msg}\x1b[0m\r\n");
        }
        let _ = stderr.flush();
        total_lines
    };

    let mut prev_total_lines = render(&mut stderr, cursor, &marked, confirm, status.as_deref(), 0);

    let result = loop {
        // Poll-based loop so we can yield to the async runtime
        if !event::poll(std::time::Duration::from_millis(100)).unwrap_or(false) {
            tokio::task::yield_now().await;
            continue;
        }
        let Ok(ev) = event::read() else {
            break None;
        };
        if confirm {
            match ev {
                Event::Key(KeyEvent { code: KeyCode::Char('y'), .. }) => {
                    break Some(
                        candidates.iter().filter(|s| marked.contains(&s.id)).cloned().collect(),
                    );
                }
                _ => confirm = false,
            }
        } else {
            match ev {
                Event::Key(KeyEvent {
                    code: KeyCode::Up | KeyCode::Char('k'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    cursor = cursor.saturating_sub(1);
                }
                Event::Key(KeyEvent {
                    code: KeyCode::Down | KeyCode::Char('j'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    cursor = (cursor + 1).min(rows.len() - 1);
                }
                // Space -> toggle mark at cursor, then advance (fzf-style)
                Event::Key(KeyEvent {
                    code: KeyCode::Char(' '),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    let id = rows[cursor].id;
                    if !marked.remove(&id) {
                        marked.insert(id);
                    }
                    cursor = (cursor + 1).min(rows.len() - 1);
                    status = None;
                }
                // 'a' -> mark all / clear all
                Event::Key(KeyEvent {
                    code: KeyCode::Char('a'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    toggle_all_marks(&mut marked, &ids);
                    status = None;
                }
                // Hotkeys 1-9 toggle that row's mark
                Event::Key(KeyEvent {
                    code: KeyCode::Char(ch @ '1'..='9'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    let idx = (ch as u8 - b'1') as usize;
                    if idx < rows.len() {
                        let id = rows[idx].id;
                        if !marked.remove(&id) {
                            marked.insert(id);
                        }
                        status = None;
                    }
                }
                Event::Key(KeyEvent { code: KeyCode::Enter, .. }) => {
                    if marked.is_empty() {
                        status = Some("nothing marked -- space to mark".to_string());
                    } else {
                        status = None;
                        confirm = true;
                    }
                }
                Event::Key(KeyEvent {
                    code: KeyCode::Esc | KeyCode::Char('q'),
                    modifiers: KeyModifiers::NONE,
                    ..
                }) => {
                    break None;
                }
                Event::Key(KeyEvent {
                    code: KeyCode::Char('c') | KeyCode::Char('g'),
                    modifiers: KeyModifiers::CONTROL,
                    ..
                }) => {
                    break None;
                }
                _ => continue,
            }
        }
        prev_total_lines =
            render(&mut stderr, cursor, &marked, confirm, status.as_deref(), prev_total_lines);
    };

    // Cleanup: erase picker lines (terminal restore handled by PickerTermGuard)
    erase_picker_lines(&mut stderr, prev_total_lines);
    let _ = stderr.flush();

    result
}

/// Bulk-kill stale detached sessions. Dry-run by default: prints the
/// selection in the `ls` table format and stops; only `-y` kills. With
/// `pick`, an interactive mark-picker chooses the victims instead (and
/// confirms in-TUI, so `-y` does not apply). Victims are killed by raw
/// session ID, not name -- these are enumerated entries, not typed input, so
/// the namespace resolution in [`kill_one`] would mangle foreign-client names
/// (`oldlaptop/0` -> `thislaptop/oldlaptop/0`).
pub(crate) async fn prune_sessions(
    ctl_path: PathBuf,
    client_name: &str,
    clients: &[String],
    idle: Option<&str>,
    all: bool,
    pick: bool,
    yes: bool,
) -> anyhow::Result<()> {
    use gritty::protocol::Frame;

    let idle_secs = idle.map(super::util::parse_duration).transpose()?;

    let resp = server_request(&ctl_path, Frame::ListSessions).await?;
    let Frame::SessionInfo { sessions } = resp else {
        anyhow::bail!("unexpected response from server: {resp:?}");
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // `--pick` with no narrowing filters offers every detached session;
    // `--client`/`--idle` narrow the candidate list before the picker.
    let offer_all = all || (pick && clients.is_empty() && idle_secs.is_none());
    let candidates: Vec<gritty::protocol::SessionEntry> =
        prune_selection(&sessions, now, clients, idle_secs, offer_all)
            .into_iter()
            .cloned()
            .collect();
    if candidates.is_empty() {
        println!("nothing to prune");
        return Ok(());
    }

    let victims = if pick {
        if !std::io::IsTerminal::is_terminal(&std::io::stderr()) {
            anyhow::bail!("--pick requires a terminal; use --client/--idle/--all with -y instead");
        }
        let host = host_from_ctl_path(&ctl_path);
        match tui_mark_sessions(&host, &candidates, client_name).await {
            Some(marked) => marked,
            None => {
                ui::detail("aborted -- nothing killed");
                return Ok(());
            }
        }
    } else {
        print_session_table(&candidates, now, client_name, false, "");
        if !yes {
            ui::detail(&format!(
                "dry run -- pass -y to kill {}",
                ui::count(candidates.len(), "session")
            ));
            return Ok(());
        }
        candidates
    };

    let mut failed = 0usize;
    for s in &victims {
        let display = gritty::naming::display_session_name(&s.name, client_name);
        match server_request(&ctl_path, Frame::KillSession { session: s.id.to_string() }).await {
            Ok(Frame::Ok) => {
                ui::success(&format!("session {display} killed"));
            }
            Ok(Frame::Error { message, .. }) => {
                ui::error(&format!("{display}: {message}"));
                failed += 1;
            }
            Ok(other) => {
                ui::error(&format!("{display}: unexpected response from server: {other:?}"));
                failed += 1;
            }
            Err(e) => {
                ui::error(&format!("{display}: {e:#}"));
                failed += 1;
            }
        }
    }
    if failed > 0 {
        anyhow::bail!("failed to kill {failed} of {}", ui::count(victims.len(), "session"));
    }
    Ok(())
}

pub(crate) async fn kill_server(ctl_path: PathBuf) -> anyhow::Result<()> {
    use gritty::protocol::Frame;

    // Deliberately tolerant of protocol version mismatch: killing the server
    // is the first step of the upgrade recovery ritual, so it MUST work
    // across a mismatched handshake.
    match super::util::server_request_any_version(&ctl_path, Frame::KillServer).await? {
        Frame::Ok => {
            ui::success("server killed");
            Ok(())
        }
        Frame::Error { message, .. } => anyhow::bail!("{message}"),
        other => anyhow::bail!("unexpected response from server: {other:?}"),
    }
}

/// Orchestrate a full daemon (+ tunnel, for remote hosts) restart. The
/// canonical recovery ritual after upgrading the `gritty` binary on one or
/// both sides: old daemon gets killed across the version mismatch, tunnel
/// is torn down and respawned (which bootstraps the remote daemon with the
/// new binary), and the local server is started if we targeted `local`.
pub(crate) async fn restart(
    host: Option<String>,
    ctl_socket: Option<PathBuf>,
    config: &gritty::config::ConfigFile,
) -> anyhow::Result<()> {
    use gritty::protocol::Frame;

    let host = host.unwrap_or_else(|| "local".to_string());
    // Snapshot the override before resolve_ctl_path consumes it -- the local
    // respawn below must land on the same socket, not the default path.
    let ctl_socket_arg = ctl_socket.as_ref().map(|p| p.to_string_lossy().into_owned());
    let ctl_path = super::util::resolve_ctl_path(ctl_socket, Some(&host))?;

    // Step 1: kill-server, tolerant of both "nothing running" and
    // protocol-version mismatch. We don't want to fail the whole restart
    // just because the daemon was already gone.
    match super::util::server_request_any_version(&ctl_path, Frame::KillServer).await {
        Ok(Frame::Ok) => {
            ui::success("server killed");
        }
        Ok(Frame::Error { message, .. }) => {
            ui::status(&format!("kill-server: {message} (continuing)"));
        }
        Ok(other) => {
            ui::status(&format!("kill-server: unexpected response {other:?} (continuing)"));
        }
        Err(_) => {
            // Connect failed -- no daemon to kill, that's fine.
            ui::status("no server running");
        }
    }

    if host == "local" {
        // For local, kick off a fresh `gritty server`.
        ui::status("starting server...");
        super::util::auto_start(&super::util::server_auto_start_args(ctl_socket_arg.as_deref()))?;
        ui::success("server restarted");
    } else {
        // Remote: capture the original destination from the .dest sidecar
        // before disconnect wipes it. Using just `host` here would collapse
        // `user@server.example.com:2222` down to the friendly connection
        // name and break SSH.
        let destination =
            gritty::connect::resolve_destination(&host, config.alias_destination(&host).as_deref());
        // Recreate args come from the .dest/.ssh-opts caches, which disconnect
        // leaves in place.
        let recreate = gritty::connect::tunnel_recreate_args(&host, &destination);
        // Tear down the tunnel (the supervisor may already be exiting
        // because the ctl socket vanished when the daemon died, but
        // `disconnect` is idempotent for the "already stopped" case).
        gritty::connect::disconnect(&host).await?;
        ui::status(&format!("starting tunnel {host}..."));
        let recreate: Vec<&str> = recreate.iter().map(String::as_str).collect();
        super::util::auto_start(&recreate)?;
        ui::success(&format!("{host} restarted"));
    }
    Ok(())
}

/// Status column: who is attached, or how long ago a client was last here and
/// when the daemon will reap the session.
fn session_status(s: &gritty::protocol::SessionEntry, now: u64) -> String {
    use super::util::{format_duration, format_duration_two_units, linger_remaining};

    if s.shell_pid == 0 {
        return "starting".to_string();
    }
    let presence_age = (s.last_heartbeat > 0).then(|| now.saturating_sub(s.last_heartbeat));
    if s.attached {
        let namespace = s.name.split_once('/').map(|(namespace, _)| namespace);
        let name_shows_client = namespace == Some(s.client_name.as_str());
        let holder = if s.client_name.is_empty() || name_shows_client {
            String::new()
        } else {
            format!(" by {}", s.client_name)
        };
        let heartbeat =
            presence_age.map(|ago| format!(" (heartbeat {ago}s ago)")).unwrap_or_default();
        return format!("attached{holder}{heartbeat}");
    }
    let since = presence_age.map(|ago| format!(" {} ago", format_duration(ago)));
    let expiry = linger_remaining(s, now)
        .map(|secs| format!(", expires in {}", format_duration_two_units(secs)));
    format!("detached{}{}", since.unwrap_or_default(), expiry.unwrap_or_default())
}

/// All eleven session-table columns (ID..Status) for one row, in
/// [`SESSION_TABLE_HEADERS`] order; [`table_row`] narrows them for the default
/// layout. Single-sourced so the column order cannot drift between `ls` and the
/// session suggestions.
///
/// `ambient_client_name` elides that prefix from the displayed NAME column so
/// your own sessions read as `work` rather than `mylaptop/work`; pass an empty
/// string to skip elision.
fn session_status_cols(
    s: &gritty::protocol::SessionEntry,
    now: u64,
    ambient_client_name: &str,
) -> Vec<String> {
    use super::util::{format_duration_two_units, format_idle};

    let name = if s.name.is_empty() {
        "-".to_string()
    } else {
        gritty::naming::display_session_name(&s.name, ambient_client_name).to_string()
    };
    let (pty, pid, created, idle) = if s.shell_pid == 0 {
        let dash = || "-".to_string();
        (dash(), dash(), dash(), dash())
    } else {
        // Idle = time since terminal activity (PTY output / keystrokes), while
        // Status reports time since client presence (attach / heartbeat /
        // detach). Both matter when deciding what to reap: a detached session
        // running a build is idle by presence but not by activity.
        (
            s.pty_path.clone(),
            s.shell_pid.to_string(),
            format_timestamp(s.created_at),
            format_idle(now, s.last_activity),
        )
    };
    let linger =
        if s.linger_secs == 0 { "-".to_string() } else { format_duration_two_units(s.linger_secs) };
    vec![
        s.id.to_string(),
        name,
        s.foreground_cmd.clone(),
        shorten_home(&s.cwd),
        s.client_name.clone(),
        pty,
        pid,
        created,
        idle,
        linger,
        session_status(s, now),
    ]
}

/// Order sessions for the `ls` table and flag which belong to the ambient
/// client: own-namespace sessions first, then foreign sessions grouped by
/// namespace, legacy unprefixed names last. Within a group, numbered slots come
/// first in numeric order, then names alphabetically. "Own" uses the same rule
/// as the picker and name elision -- the wire name starts with
/// `<ambient_client_name>/`.
fn order_sessions<'a>(
    sessions: &'a [gritty::protocol::SessionEntry],
    ambient_client_name: &str,
) -> Vec<(&'a gritty::protocol::SessionEntry, bool)> {
    let prefix = format!("{ambient_client_name}/");
    let mut ordered: Vec<(&gritty::protocol::SessionEntry, bool)> = sessions
        .iter()
        .map(|s| (s, !ambient_client_name.is_empty() && s.name.starts_with(&prefix)))
        .collect();
    ordered.sort_by_key(|(s, own)| {
        let (namespace, short_name) = match s.name.split_once('/') {
            Some((namespace, short_name)) => (Some(namespace), short_name),
            None => (None, s.name.as_str()),
        };
        let slot_number = short_name.parse::<u64>().unwrap_or(u64::MAX);
        (!own, namespace.is_none(), namespace, slot_number, short_name)
    });
    ordered
}

/// Print the session table: ordered by [`order_sessions`], own-client rows in
/// bold, every line prefixed with `indent`.
///
/// The bold is emitted unconditionally and stripped by the `anstream` sink when
/// stdout is not a terminal (or `NO_COLOR` / `--color=never` says so), so
/// scripts parsing `ls` never see it. Note it wraps the *whole* line: an escape
/// inside a cell would be counted as width by `format_table`.
fn print_session_table(
    sessions: &[gritty::protocol::SessionEntry],
    now: u64,
    client_name: &str,
    full: bool,
    indent: &str,
) {
    use gritty::ui::sgr::{BOLD, RESET};

    let ordered = order_sessions(sessions, client_name);
    let rows: Vec<Vec<String>> =
        ordered.iter().map(|(s, _)| table_row(s, now, client_name, full)).collect();
    let lines = gritty::table::format_table(&table_headers(full), &rows);

    // lines[0] is the header; lines[i + 1] renders ordered[i].
    anstream::println!("{indent}{}", lines[0]);
    for (i, line) in lines[1..].iter().enumerate() {
        if ordered[i].1 {
            anstream::println!("{indent}{BOLD}{line}{RESET}");
        } else {
            anstream::println!("{indent}{line}");
        }
    }
}

/// How `ls` output should be rendered; shared by both entry points.
#[derive(Clone, Copy)]
pub(crate) struct ListFormat {
    pub(crate) json: bool,
    pub(crate) full: bool,
}

/// `gritty ls <host>`: one explicitly named daemon, rendered exactly like its
/// section of the dashboard (same header, columns, and JSON group shape --
/// including the tunnel destination/status), so the two forms never drift.
/// Naming a host that is down is an error: in text mode the message *is* the
/// output; in `--json` mode the group is still emitted, carrying the error, so
/// consumers always get JSON, and the exit status reports the failure.
pub(crate) async fn list_sessions(
    probe: DaemonProbe,
    config: &gritty::config::ConfigFile,
    format: ListFormat,
) -> anyhow::Result<()> {
    let probed = probe_host(probe).await;
    if let Err(e) = &probed.outcome
        && !format.json
    {
        anyhow::bail!("{e}");
    }
    let failed = probed.outcome.is_err();
    render_groups(&group_by_daemon(vec![probed]), config, format);
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

/// Render dashboard groups as text sections or as the `--json` array.
fn render_groups(groups: &[HostGroup], config: &gritty::config::ConfigFile, format: ListFormat) {
    use gritty::ui::sgr::{DIM, DIM_YELLOW, RESET};

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // The client_name elision applied to the NAME column uses the *resolved*
    // client_name for each group's host -- a host with a per-host
    // `client-name` override (different from `[defaults].client-name`) gets
    // its own elision.
    let client_name_for =
        |group: &HostGroup| config.resolve_session(Some(&group.members[0].0)).client_name;

    if format.json {
        let json_groups: Vec<HostGroupJson> = groups
            .iter()
            .map(|group| {
                let client_name = client_name_for(group);
                HostGroupJson {
                    hosts: group
                        .members
                        .iter()
                        .map(|(name, tunnel)| HostRefJson {
                            name,
                            destination: tunnel.as_ref().map(|(d, _)| d.as_str()),
                            tunnel_status: tunnel.as_ref().map(|(_, s)| s.as_str()),
                        })
                        .collect(),
                    error: group.result.as_ref().err().map(String::as_str),
                    sessions: group
                        .result
                        .as_ref()
                        .map(|sessions| {
                            sessions.iter().map(|s| session_json(s, now, &client_name)).collect()
                        })
                        .unwrap_or_default(),
                }
            })
            .collect();
        print_json(&json_groups);
        return;
    }

    for (i, group) in groups.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let (names, annotation) = group_header(group);
        match annotation {
            Some(a) => anstream::println!("{names}  {DIM}({a}){RESET}"),
            None => println!("{names}"),
        }
        match &group.result {
            Ok(sessions) if sessions.is_empty() => {
                anstream::println!("  {DIM}(no sessions){RESET}")
            }
            Ok(sessions) => {
                print_session_table(sessions, now, &client_name_for(group), format.full, "  ")
            }
            // Stays on stdout: in `--json` mode this same value is the group's
            // `error` field, so it occupies the table's slot for that host.
            Err(e) => anstream::println!("  {DIM_YELLOW}\u{26a0} {e}{RESET}"),
        }
    }
}

// ---- `ls --json` output contract --------------------------------------------
// Parsed by scripts (and our own container tests); extend rather than
// rename/remove fields.

#[derive(serde::Serialize)]
pub(crate) struct HostRefJson<'a> {
    name: &'a str,
    /// SSH destination for tunneled hosts; `None` for `local`.
    destination: Option<&'a str>,
    /// Tunnel supervisor status (`healthy`/`reconnecting`); `None` for `local`.
    tunnel_status: Option<&'a str>,
}

#[derive(serde::Serialize)]
pub(crate) struct HostGroupJson<'a> {
    /// All host names that resolved to this daemon (aliases merge).
    hosts: Vec<HostRefJson<'a>>,
    /// Probe failure, mutually exclusive with a non-empty `sessions`.
    error: Option<&'a str>,
    sessions: Vec<SessionJson<'a>>,
}

#[derive(serde::Serialize)]
pub(crate) struct SessionJson<'a> {
    id: u32,
    /// Wire name -- pass back to gritty commands verbatim.
    name: String,
    /// Wire name with your own client prefix elided, as `gritty ls` shows it.
    display_name: String,
    attached: bool,
    created_at: u64,
    /// Epoch seconds of last terminal activity; `None` = unknown (older server).
    last_activity: Option<u64>,
    /// Seconds since last terminal activity; `None` = unknown.
    idle_secs: Option<u64>,
    foreground_cmd: &'a str,
    cwd: &'a str,
    shell_pid: u32,
    client_name: &'a str,
    agent_forwarding_active: bool,
    is_last_attached: bool,
    /// Seconds a detached session survives before reaping; `None` = never.
    linger_secs: Option<u64>,
}

pub(crate) fn session_json<'a>(
    s: &'a gritty::protocol::SessionEntry,
    now: u64,
    client_name: &str,
) -> SessionJson<'a> {
    let wire = session_wire_name(s);
    SessionJson {
        id: s.id,
        display_name: gritty::naming::display_session_name(&wire, client_name).to_string(),
        name: wire,
        attached: s.attached,
        created_at: s.created_at,
        last_activity: (s.last_activity != 0).then_some(s.last_activity),
        idle_secs: (s.last_activity != 0).then(|| now.saturating_sub(s.last_activity)),
        foreground_cmd: &s.foreground_cmd,
        cwd: &s.cwd,
        shell_pid: s.shell_pid,
        client_name: &s.client_name,
        agent_forwarding_active: s.agent_forwarding_active,
        is_last_attached: s.is_last_attached,
        linger_secs: (s.linger_secs != 0).then_some(s.linger_secs),
    }
}

fn print_json<T: serde::Serialize>(value: &T) {
    println!("{}", serde_json::to_string_pretty(value).unwrap_or_else(|_| "[]".into()));
}

/// One probed daemon endpoint: its host name, tunnel display info (when
/// reached through an SSH tunnel), and the probe outcome -- the daemon's
/// ephemeral `server_id` plus its sessions, or an error string.
struct ProbedHost {
    host: String,
    /// `(destination, status)` from the tunnel sidecar files; `None` for the
    /// local daemon and orphaned socket files.
    tunnel: Option<(String, String)>,
    outcome: Result<(u64, Vec<gritty::protocol::SessionEntry>), String>,
}

/// Hosts that resolved to the same daemon, merged for display.
struct HostGroup {
    /// `(host_name, tunnel_info)` for each member, in discovery order.
    members: Vec<(String, Option<(String, String)>)>,
    result: Result<Vec<gritty::protocol::SessionEntry>, String>,
}

/// Group probed hosts by daemon identity: successful probes that returned the
/// same `server_id` collapse into one group (two tunnel names pointing at the
/// same remote daemon would otherwise list every session twice). Failed probes
/// never merge -- without a `server_id` there is no identity to merge on.
/// First-appearance order is preserved, so `local` (discovered first) leads.
fn group_by_daemon(probed: Vec<ProbedHost>) -> Vec<HostGroup> {
    let mut keyed: Vec<(Option<u64>, HostGroup)> = Vec::new();
    for p in probed {
        let member = (p.host, p.tunnel);
        match p.outcome {
            Ok((server_id, sessions)) => {
                if let Some((_, group)) = keyed.iter_mut().find(|(id, _)| *id == Some(server_id)) {
                    group.members.push(member);
                } else {
                    keyed.push((
                        Some(server_id),
                        HostGroup { members: vec![member], result: Ok(sessions) },
                    ));
                }
            }
            Err(e) => {
                keyed.push((None, HostGroup { members: vec![member], result: Err(e) }));
            }
        }
    }
    keyed.into_iter().map(|(_, g)| g).collect()
}

/// Build the header for one host group: the joined host names plus an optional
/// parenthetical annotation (informative destinations, a "same daemon" marker
/// for merged groups, and the tunnel status). Returns `(names, annotation)`;
/// the caller styles the annotation.
fn group_header(group: &HostGroup) -> (String, Option<String>) {
    let names: Vec<&str> = group.members.iter().map(|(h, _)| h.as_str()).collect();
    let mut parts: Vec<String> = Vec::new();

    // Destinations that add information (differ from every displayed name).
    for (_, tunnel) in &group.members {
        if let Some((dest, _)) = tunnel
            && !names.contains(&dest.as_str())
            && !parts.contains(dest)
        {
            parts.push(dest.clone());
        }
    }
    if group.members.len() > 1 {
        parts.push("same daemon".to_string());
    }
    // Tunnel status: "reconnecting" anywhere wins over "healthy" -- it is the
    // state a user needs to act on. Local-only groups have no status.
    let statuses: Vec<&str> = group
        .members
        .iter()
        .filter_map(|(_, t)| t.as_ref().map(|(_, status)| status.as_str()))
        .collect();
    if !statuses.is_empty() {
        let worst = if statuses.iter().any(|s| *s != "healthy") {
            statuses.iter().find(|s| **s != "healthy").unwrap()
        } else {
            "healthy"
        };
        parts.push(worst.to_string());
    }

    let annotation = if parts.is_empty() { None } else { Some(parts.join(", ")) };
    (names.join(", "), annotation)
}

/// Probe one daemon endpoint: handshake (capturing `server_id` for identity),
/// then `ListSessions`. Bounded by a 2s timeout so one dead tunnel cannot
/// stall the whole listing.
async fn probe_host(probe: DaemonProbe) -> ProbedHost {
    use gritty::protocol::Frame;

    let DaemonProbe { host, socket, tunnel } = probe;
    // `connect_handshaked` is what every other command uses, so a failed
    // probe reads exactly like a failed `tail`/`kill` against the same host
    // ("no server running (could not connect to ...)", the tunnel hint on a
    // handshake EOF, the refresh hint on a version mismatch) instead of a raw
    // errno. `{:#}` keeps that context chain.
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let (mut framed, info) =
            super::util::connect_handshaked(&socket, true).await.map_err(|e| format!("{e:#}"))?;
        futures_util::SinkExt::send(&mut framed, Frame::ListSessions)
            .await
            .map_err(|e| format!("send ListSessions: {e}"))?;
        match Frame::expect_from(futures_util::StreamExt::next(&mut framed).await) {
            Ok(Frame::SessionInfo { sessions }) => Ok((info.server_id, sessions)),
            Ok(Frame::Error { message, .. }) => Err(message),
            Ok(other) => Err(format!("unexpected response: {other:?}")),
            Err(e) => Err(e.to_string()),
        }
    })
    .await;
    let outcome = match result {
        Ok(inner) => inner,
        Err(_) => Err("probe timed out after 2s".to_string()),
    };
    ProbedHost { host, tunnel, outcome }
}

/// Whether a probed endpoint belongs on the dashboard. A bare socket file
/// (no live tunnel supervisor, not the local daemon) that refused the probe
/// is litter from a dead tunnel, not a connection -- a section for it would
/// dress up junk as state. The local daemon and live tunnels always show,
/// even when broken: those are real endpoints the user needs to act on.
fn is_listable(p: &ProbedHost) -> bool {
    p.host == "local" || p.tunnel.is_some() || p.outcome.is_ok()
}

/// The bare `gritty ls` connectivity dashboard: every known daemon (local +
/// all tunnels), grouped by daemon identity, one section per daemon. Outbound
/// connections are the tunnel sections; inbound connections show up in the
/// local section's Client column.
pub(crate) async fn list_all_sessions(
    config: &gritty::config::ConfigFile,
    format: ListFormat,
) -> anyhow::Result<()> {
    use gritty::ui::sgr::{DIM, RESET};

    let probed: Vec<ProbedHost> =
        futures_util::future::join_all(discover_daemon_probes().into_iter().map(probe_host)).await;
    let probed: Vec<ProbedHost> = probed.into_iter().filter(is_listable).collect();
    // An empty dashboard is a state, not a failure: nothing is running yet.
    // Scripts get an empty array; humans get the one command that changes it.
    if probed.is_empty() && !format.json {
        anstream::println!(
            "{DIM}no sessions or tunnels -- `gritty connect <host>:<name>` starts one{RESET}"
        );
        return Ok(());
    }
    render_groups(&group_by_daemon(probed), config, format);
    Ok(())
}

/// The message for a session-requiring command invoked without the session
/// part (`gritty tail devbox`): the shape to type, then the host's sessions
/// in exactly the `ls` layout (compact columns, own sessions first, names in
/// typeable form) so the reader can copy a name straight out of it.
fn suggestion_message(
    cmd: &str,
    host: &str,
    sessions: &[gritty::protocol::SessionEntry],
    client_name: &str,
    now: u64,
) -> String {
    let ordered = order_sessions(sessions, client_name);
    let rows: Vec<Vec<String>> =
        ordered.iter().map(|(s, _)| table_row(s, now, client_name, false)).collect();
    let mut msg = format!("specify a session: gritty {cmd} {host}:<name>");
    for line in gritty::table::format_table(&table_headers(false), &rows) {
        msg.push_str("\n  ");
        msg.push_str(&line);
    }
    msg
}

/// Bail with [`suggestion_message`] (or the bare shape when the host can't
/// be listed) -- for `tail`/`kill-session` invoked without a session.
pub(crate) async fn suggest_session(
    cmd: &str,
    host: &str,
    ctl_path: &Path,
    client_name: &str,
) -> anyhow::Result<()> {
    use gritty::protocol::Frame;

    match server_request(ctl_path, Frame::ListSessions).await {
        Ok(Frame::SessionInfo { sessions }) if sessions.is_empty() => {
            anyhow::bail!("no active sessions on {host}")
        }
        Ok(Frame::SessionInfo { sessions }) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            anyhow::bail!("{}", suggestion_message(cmd, host, &sessions, client_name, now))
        }
        _ => anyhow::bail!("specify a session: gritty {cmd} {host}:<name>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str) -> Row {
        Row {
            id: 0,
            name: name.to_string(),
            display: name.to_string(),
            attached: false,
            idle: String::new(),
            cmd: String::new(),
            cwd: String::new(),
            client: String::new(),
            hotkey: None,
        }
    }

    #[test]
    fn suggest_name_first_call_returns_zero() {
        assert_eq!(suggest_name(&[], "mylaptop"), "mylaptop/0");
        // A foreign session in another namespace doesn't occupy our slot 0.
        assert_eq!(suggest_name(&[row("laptop2/0")], "mylaptop"), "mylaptop/0");
        // A legacy `default` in our namespace doesn't occupy slot 0 either --
        // the integer scan ignores non-integer names.
        assert_eq!(suggest_name(&[row("mylaptop/default")], "mylaptop"), "mylaptop/0");
    }

    #[test]
    fn suggest_name_increments_past_existing_integers() {
        assert_eq!(suggest_name(&[row("mylaptop/0")], "mylaptop"), "mylaptop/1");
        assert_eq!(suggest_name(&[row("mylaptop/0"), row("mylaptop/1")], "mylaptop"), "mylaptop/2");
    }

    #[test]
    fn suggest_name_fills_first_free_slot() {
        // 1 is missing in our namespace -- pick it first, not max+1.
        assert_eq!(suggest_name(&[row("mylaptop/0"), row("mylaptop/2")], "mylaptop"), "mylaptop/1");
    }

    #[test]
    fn suggest_name_ignores_non_integer_legacy_names() {
        // `default` and `session-2` from before the change shouldn't shift
        // our scan -- we always start at 0.
        let rows = vec![row("mylaptop/default"), row("mylaptop/session-2")];
        assert_eq!(suggest_name(&rows, "mylaptop"), "mylaptop/0");
    }

    fn entry() -> gritty::protocol::SessionEntry {
        gritty::protocol::SessionEntry {
            id: 3,
            name: String::new(),
            pty_path: "/dev/pts/7".to_string(),
            shell_pid: 1234,
            created_at: 0,
            attached: false,
            last_heartbeat: 0,
            foreground_cmd: "vim".to_string(),
            cwd: "/home/x".to_string(),
            client_name: "laptop".to_string(),
            agent_forwarding_active: false,
            is_last_attached: false,
            last_activity: 0,
            linger_secs: 0,
        }
    }

    fn auto_entry(name: &str, attached: bool) -> gritty::protocol::SessionEntry {
        let mut e = entry();
        e.name = name.to_string();
        e.attached = attached;
        e
    }

    // -- `ls --json` output contract --

    /// Scripts parse these field names; renaming or removing any is a
    /// breaking change to the `--json` contract, not a refactor.
    #[test]
    fn session_json_schema_is_stable() {
        let mut e = auto_entry("mylaptop/work", true);
        e.last_activity = 950;
        e.linger_secs = 60;
        let v = serde_json::to_value(session_json(&e, 1000, "mylaptop")).unwrap();
        assert_eq!(v["id"], 3);
        assert_eq!(v["name"], "mylaptop/work");
        assert_eq!(v["display_name"], "work");
        assert_eq!(v["attached"], true);
        assert_eq!(v["idle_secs"], 50);
        assert_eq!(v["last_activity"], 950);
        assert_eq!(v["foreground_cmd"], "vim");
        assert_eq!(v["cwd"], "/home/x");
        assert_eq!(v["shell_pid"], 1234);
        assert_eq!(v["client_name"], "laptop");
        assert_eq!(v["agent_forwarding_active"], false);
        assert_eq!(v["is_last_attached"], false);
        assert_eq!(v["linger_secs"], 60);
        assert_eq!(v["created_at"], 0);
    }

    /// Sentinel zeros (unknown activity, linger=never) become null, and an
    /// unnamed session's wire name is its numeric id.
    #[test]
    fn session_json_nulls_and_unnamed() {
        let v = serde_json::to_value(session_json(&entry(), 1000, "mylaptop")).unwrap();
        assert_eq!(v["name"], "3");
        assert!(v["last_activity"].is_null());
        assert!(v["idle_secs"].is_null());
        assert!(v["linger_secs"].is_null());
    }

    #[test]
    fn host_group_json_schema_is_stable() {
        let group = HostGroupJson {
            hosts: vec![HostRefJson {
                name: "devbox",
                destination: Some("user@10.0.0.5"),
                tunnel_status: Some("healthy"),
            }],
            error: None,
            sessions: vec![],
        };
        let v = serde_json::to_value(vec![group]).unwrap();
        assert_eq!(v[0]["hosts"][0]["name"], "devbox");
        assert_eq!(v[0]["hosts"][0]["destination"], "user@10.0.0.5");
        assert_eq!(v[0]["hosts"][0]["tunnel_status"], "healthy");
        assert!(v[0]["error"].is_null());
        assert!(v[0]["sessions"].as_array().unwrap().is_empty());
    }

    // -- prune_selection (prune filter logic) --

    fn prune_entry(
        name: &str,
        attached: bool,
        last_activity: u64,
    ) -> gritty::protocol::SessionEntry {
        let mut e = auto_entry(name, attached);
        e.last_activity = last_activity;
        e
    }

    fn names(selected: &[&gritty::protocol::SessionEntry]) -> Vec<String> {
        selected.iter().map(|s| s.name.clone()).collect()
    }

    #[test]
    fn prune_never_selects_attached() {
        let sessions = vec![prune_entry("dead/0", true, 100), prune_entry("dead/1", false, 100)];
        let v = prune_selection(&sessions, 1000, &["dead".to_string()], None, false);
        assert_eq!(names(&v), ["dead/1"]);
        // Even --all skips attached sessions.
        let v = prune_selection(&sessions, 1000, &[], None, true);
        assert_eq!(names(&v), ["dead/1"]);
    }

    #[test]
    fn prune_client_matches_namespace_prefix_exactly() {
        let sessions = vec![
            prune_entry("dead/0", false, 100),
            prune_entry("deadbeef/0", false, 100), // not a prefix match
            prune_entry("alive/0", false, 100),
            prune_entry("legacy", false, 100), // unprefixed: matches no client
        ];
        let v = prune_selection(&sessions, 1000, &["dead".to_string()], None, false);
        assert_eq!(names(&v), ["dead/0"]);
    }

    #[test]
    fn prune_client_is_repeatable() {
        let sessions = vec![
            prune_entry("a/0", false, 100),
            prune_entry("b/0", false, 100),
            prune_entry("c/0", false, 100),
        ];
        let v = prune_selection(&sessions, 1000, &["a".to_string(), "c".to_string()], None, false);
        assert_eq!(names(&v), ["a/0", "c/0"]);
    }

    #[test]
    fn prune_idle_threshold() {
        let sessions = vec![
            prune_entry("a/old", false, 100),  // idle 900s
            prune_entry("a/busy", false, 950), // idle 50s
        ];
        let v = prune_selection(&sessions, 1000, &[], Some(600), false);
        assert_eq!(names(&v), ["a/old"]);
    }

    #[test]
    fn prune_idle_unknown_never_matches() {
        // last_activity == 0 means an older server that doesn't track it --
        // conservative: never treat unknown as idle.
        let sessions = vec![prune_entry("a/0", false, 0)];
        assert!(prune_selection(&sessions, 1000, &[], Some(1), false).is_empty());
        // ...but --client and --all still select it.
        let v = prune_selection(&sessions, 1000, &["a".to_string()], None, false);
        assert_eq!(names(&v), ["a/0"]);
    }

    #[test]
    fn prune_filters_and_together() {
        let sessions = vec![
            prune_entry("dead/old", false, 100),
            prune_entry("dead/fresh", false, 990),
            prune_entry("alive/old", false, 100),
        ];
        let v = prune_selection(&sessions, 1000, &["dead".to_string()], Some(600), false);
        assert_eq!(names(&v), ["dead/old"]);
    }

    #[test]
    fn prune_all_selects_every_detached() {
        let sessions = vec![
            prune_entry("a/0", false, 0),
            prune_entry("legacy", false, 100),
            prune_entry("b/0", true, 100),
        ];
        let v = prune_selection(&sessions, 1000, &[], None, true);
        assert_eq!(names(&v), ["a/0", "legacy"]);
    }

    #[test]
    fn auto_attach_no_sessions_creates_zero() {
        assert_eq!(auto_attach_target(&[], "defiant"), Some("defiant/0".to_string()));
    }

    // -- toggle_all_marks (prune --pick mark logic) --

    #[test]
    fn toggle_all_marks_marks_everything_when_none_marked() {
        let mut marked = std::collections::HashSet::new();
        toggle_all_marks(&mut marked, &[1, 2, 3]);
        assert_eq!(marked, [1, 2, 3].into());
    }

    #[test]
    fn toggle_all_marks_completes_a_partial_selection() {
        let mut marked: std::collections::HashSet<u32> = [2].into();
        toggle_all_marks(&mut marked, &[1, 2, 3]);
        assert_eq!(marked, [1, 2, 3].into());
    }

    #[test]
    fn toggle_all_marks_clears_when_all_marked() {
        let mut marked: std::collections::HashSet<u32> = [1, 2, 3].into();
        toggle_all_marks(&mut marked, &[1, 2, 3]);
        assert!(marked.is_empty());
    }

    #[test]
    fn build_rows_puts_own_namespace_first() {
        // Server returns sessions sorted by id, mixing foreign and own
        // namespaces. The picker should surface our own first so the `1`-`9`
        // hotkeys land on them.
        let sessions = vec![
            auto_entry("laptop2/work", false),
            auto_entry("defiant/a", false),
            auto_entry("default", false),
            auto_entry("defiant/b", false),
        ];
        let rows = build_rows(&sessions, "defiant");
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["defiant/a", "defiant/b", "laptop2/work", "default"]);
        // Hotkeys follow the displayed order.
        assert_eq!(rows[0].hotkey, Some('1'));
        assert_eq!(rows[1].hotkey, Some('2'));
        assert_eq!(rows[2].hotkey, Some('3'));
    }

    #[test]
    fn build_rows_display_elides_own_prefix_but_actions_keep_the_wire_name() {
        let sessions = vec![auto_entry("defiant/a", false), auto_entry("laptop2/x", false)];
        let rows = build_rows(&sessions, "defiant");
        assert_eq!((rows[0].display.as_str(), rows[0].name.as_str()), ("a", "defiant/a"));
        assert_eq!((rows[1].display.as_str(), rows[1].name.as_str()), ("laptop2/x", "laptop2/x"));
    }

    #[test]
    fn suggestion_message_uses_the_ls_table_and_typeable_names() {
        let mut own = auto_entry("defiant/work", true);
        own.cwd = "/home/x/proj".to_string();
        let sessions = vec![auto_entry("laptop2/x", false), own];
        let msg = suggestion_message("tail", "devbox", &sessions, "defiant", 100);
        let lines: Vec<&str> = msg.lines().collect();
        assert_eq!(lines[0], "specify a session: gritty tail devbox:<name>");
        // Same columns as `ls`, no ID column, own session first and elided.
        assert!(lines[1].starts_with("  Name"), "{msg}");
        assert!(
            lines[1].contains("Status") && !lines[1].contains("ID") && !lines[1].contains("Age"),
            "{msg}"
        );
        assert!(lines[2].starts_with("  work"), "{msg}");
        assert!(lines[2].contains("~/proj") && lines[2].contains("attached"), "{msg}");
        assert!(lines[3].starts_with("  laptop2/x"), "{msg}");
        assert_eq!(lines.len(), 4, "{msg}");
    }

    #[test]
    fn takeover_wording_and_answers() {
        assert_eq!(
            attached_elsewhere("work", Some("laptop2")),
            "session work is already attached by laptop2"
        );
        assert_eq!(attached_elsewhere("work", None), "session work is already attached elsewhere");
        for yes in ["y", "Y", "yes\n", " Yes "] {
            assert!(is_yes(yes), "{yes:?}");
        }
        // Enter alone, EOF, and anything unrecognized decline.
        for no in ["", "\n", "n", "N", "no", "yep", "q"] {
            assert!(!is_yes(no), "{no:?}");
        }
    }

    #[test]
    fn picker_lines_align_a_labeled_header_with_the_rows() {
        let mut long = auto_entry("defiant/a-rather-long-name", false);
        long.cwd = "/home/x/proj".to_string();
        let sessions = vec![long, auto_entry("defiant/b", false)];
        let (header, lines) = picker_lines(&build_rows(&sessions, "defiant"));
        assert_eq!(lines.len(), 2);
        // Every column header sits over its cells: the Idle header starts at
        // the same offset as the idle cell of each row.
        let idle_at = header.find("Idle").unwrap();
        for line in &lines {
            assert_eq!(&line[idle_at - 2..idle_at], "  ", "{line:?} vs {header:?}");
        }
        assert!(header.starts_with("Name"), "{header}");
        assert!(header.ends_with("CWD"), "{header}");
        assert!(lines[0].contains("~/proj"), "{}", lines[0]);
        // Nothing attached: no `(attached)` column is reserved.
        assert!(!lines[0].contains("(attached)"));
        assert_eq!(
            header.split_whitespace().collect::<Vec<_>>(),
            ["Name", "Idle", "Cmd", "Client", "CWD"]
        );
        // Without an attached column, Idle directly follows the name column.
        let name_w = lines.iter().map(|l| l.split("  ").next().unwrap().len()).max().unwrap();
        assert_eq!(idle_at, name_w + 2, "{header:?}");
    }

    #[test]
    fn picker_lines_add_the_attached_column_only_when_needed() {
        let sessions = vec![auto_entry("defiant/a", true), auto_entry("defiant/b", false)];
        let (header, lines) = picker_lines(&build_rows(&sessions, "defiant"));
        assert!(lines[0].contains("(attached)"), "{}", lines[0]);
        assert!(!lines[1].contains("(attached)"), "{}", lines[1]);
        // The (blank-headed) tag column sits between Name and Idle and holds
        // the column open on the untagged row too, so Idle aligns everywhere.
        let idle_at = header.find("Idle").unwrap();
        let tag_at = lines[0].find("(attached)").unwrap();
        assert!(tag_at < idle_at, "{:?}", lines[0]);
        assert_eq!(idle_at, tag_at + "(attached)".len() + 2, "{header:?} / {:?}", lines[0]);
        for line in &lines {
            assert_eq!(&line[idle_at - 2..idle_at], "  ", "{line:?}");
        }
        assert_eq!(lines[0].len(), lines[0].trim_end().len(), "last column is unpadded");
    }

    #[test]
    fn picker_lines_empty_when_no_rows() {
        assert_eq!(picker_lines(&[]), (String::new(), Vec::new()));
    }

    #[test]
    fn picker_line_styles() {
        assert_eq!(style_picker_line("x", true, true), "\x1b[32;1mx\x1b[0m");
        assert_eq!(style_picker_line("x", false, true), "\x1b[2mx\x1b[0m");
        assert_eq!(style_picker_line("x", false, false), "x");
    }

    #[test]
    fn session_list_lines_are_typeable_and_explain_the_choice() {
        let sessions = vec![auto_entry("defiant/a", true), auto_entry("laptop2/x", false)];
        let (headline, lines) = session_list_lines("devbox", &sessions, "defiant");
        assert_eq!(headline, "multiple sessions on devbox -- specify one:");
        assert_eq!(
            lines,
            [
                "  gritty connect devbox:a --force     (attached)",
                "  gritty connect devbox:laptop2/x",
            ]
        );

        // Only attached candidates: say so, since plain connect would fail.
        let sessions = vec![auto_entry("defiant/a", true)];
        let (headline, lines) = session_list_lines("devbox", &sessions, "defiant");
        assert!(headline.contains("already attached"), "{headline}");
        assert_eq!(lines, ["  gritty connect devbox:a --force     (attached)"]);
    }

    #[test]
    fn build_rows_preserves_server_order_within_groups() {
        // Within each group (own / foreign), the server's id-order survives.
        let sessions = vec![
            auto_entry("defiant/b", false),
            auto_entry("laptop2/x", false),
            auto_entry("defiant/a", false),
            auto_entry("laptop2/y", false),
        ];
        let rows = build_rows(&sessions, "defiant");
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["defiant/b", "defiant/a", "laptop2/x", "laptop2/y"]);
    }

    #[test]
    fn dash_resolves_through_the_shared_finder_to_a_wire_name() {
        let mut last = auto_entry("laptop/work", false);
        last.is_last_attached = true;
        let mut unnamed_last = entry();
        unnamed_last.is_last_attached = true;

        let sessions = [auto_entry("laptop/other", true), last];
        assert_eq!(
            super::super::util::find_session(&sessions, "-").map(session_wire_name),
            Some("laptop/work".to_string())
        );
        // An unnamed session's wire name is its id, like everywhere else.
        assert_eq!(
            super::super::util::find_session(&[unnamed_last], "-").map(session_wire_name),
            Some("3".to_string())
        );
    }

    #[test]
    fn initial_cursor_follows_displayed_order_not_server_order() {
        // Server order: a foreign detached session first, then our own
        // attached and detached ones. build_rows displays ours first, so the
        // cursor must land on `defiant/b` (displayed row 1) -- computing the
        // position over the server order put it on row 0 (`defiant/a`, which
        // is attached and can't be picked without force).
        let sessions = vec![
            auto_entry("laptop2/x", false),
            auto_entry("defiant/a", true),
            auto_entry("defiant/b", false),
        ];
        let rows = build_rows(&sessions, "defiant");
        assert_eq!(rows[initial_cursor(&rows)].name, "defiant/b");
    }

    #[test]
    fn initial_cursor_lands_on_new_session_row_when_everything_is_attached() {
        let sessions = vec![auto_entry("defiant/a", true), auto_entry("laptop2/x", true)];
        let rows = build_rows(&sessions, "defiant");
        assert_eq!(initial_cursor(&rows), rows.len());
    }

    #[test]
    fn auto_attach_ignores_legacy_unprefixed_name() {
        // A `default` from a pre-namespace gritty must not block us from
        // creating `defiant/0`.
        let s = vec![auto_entry("default", false)];
        assert_eq!(auto_attach_target(&s, "defiant"), Some("defiant/0".to_string()));
    }

    #[test]
    fn auto_attach_ignores_foreign_namespace() {
        let s = vec![auto_entry("laptop2/work", false)];
        assert_eq!(auto_attach_target(&s, "defiant"), Some("defiant/0".to_string()));
    }

    #[test]
    fn auto_attach_picks_lone_in_namespace_detached() {
        let s = vec![auto_entry("defiant/work", false)];
        assert_eq!(auto_attach_target(&s, "defiant"), Some("defiant/work".to_string()));
    }

    #[test]
    fn auto_attach_shows_picker_when_lone_in_namespace_attached() {
        let s = vec![auto_entry("defiant/work", true)];
        assert_eq!(auto_attach_target(&s, "defiant"), None);
    }

    #[test]
    fn auto_attach_picks_single_detached_among_in_namespace() {
        let s = vec![auto_entry("defiant/work", true), auto_entry("defiant/play", false)];
        assert_eq!(auto_attach_target(&s, "defiant"), Some("defiant/play".to_string()));
    }

    #[test]
    fn auto_attach_shows_picker_for_multiple_detached_in_namespace() {
        let s = vec![auto_entry("defiant/work", false), auto_entry("defiant/play", false)];
        assert_eq!(auto_attach_target(&s, "defiant"), None);
    }

    #[test]
    fn auto_attach_in_namespace_wins_over_foreign_detached() {
        let s = vec![
            auto_entry("defiant/work", false),
            auto_entry("laptop2/foo", false),
            auto_entry("default", false),
        ];
        assert_eq!(auto_attach_target(&s, "defiant"), Some("defiant/work".to_string()));
    }

    #[test]
    fn session_status_cols_starting_when_no_shell() {
        let mut s = entry();
        s.shell_pid = 0;
        let cols = session_status_cols(&s, 100, "");
        // id, name(-), cmd, cwd, client, pty(-), pid(-), created(-), idle(-), linger, status
        assert_eq!(cols[0], "3");
        assert_eq!(cols[1], "-"); // empty name renders as "-"
        assert_eq!(cols[5], "-"); // pty
        assert_eq!(cols[6], "-"); // pid
        assert_eq!(cols[8], "-"); // idle
        assert_eq!(cols[9], "-"); // linger (entry() has linger_secs=0)
        assert_eq!(cols[10], "starting");
    }

    #[test]
    fn session_status_cols_attached_reports_heartbeat_age() {
        let mut s = entry();
        s.attached = true;
        s.last_heartbeat = 90;
        let cols = session_status_cols(&s, 100, "");
        assert_eq!(cols[10], "attached by laptop (heartbeat 10s ago)");
        assert_eq!(cols[6], "1234"); // pid
    }

    #[test]
    fn session_status_cols_detached_and_attached_no_heartbeat() {
        let s = entry();
        assert_eq!(session_status_cols(&s, 100, "")[10], "detached");
        let mut s2 = entry();
        s2.attached = true;
        assert_eq!(session_status_cols(&s2, 100, "")[10], "attached by laptop");
    }

    #[test]
    fn session_status_cols_detached_shows_presence_age() {
        // A detached session with a known last client presence (attach /
        // heartbeat / detach time) reports how long ago that was.
        let mut s = entry();
        s.last_heartbeat = 10000 - 7200; // 2h before now
        assert_eq!(session_status_cols(&s, 10000, "")[10], "detached 2h ago");
    }

    #[test]
    fn linger_column_is_the_configured_limit_in_both_states() {
        let mut s = entry();
        s.linger_secs = 1800;
        s.last_heartbeat = 100;
        s.attached = true;
        assert_eq!(column(&table_row(&s, 700, "", true), true, "Linger"), "30m");
        s.attached = false;
        assert_eq!(column(&table_row(&s, 700, "", true), true, "Linger"), "30m");
        s.linger_secs = 5400;
        assert_eq!(column(&table_row(&s, 700, "", true), true, "Linger"), "1h 30m");
    }

    #[test]
    fn status_shows_when_a_detached_session_expires() {
        let mut s = entry();
        s.linger_secs = 4 * 86400;
        s.last_heartbeat = 1000;
        assert_eq!(session_status(&s, 1000 + 120), "detached 2m ago, expires in 3d 23h");
        // The clock only runs while no client is attached.
        s.attached = true;
        assert_eq!(session_status(&s, 1000 + 120), "attached by laptop (heartbeat 120s ago)");
    }

    #[test]
    fn status_names_the_client_only_when_the_session_name_does_not() {
        let mut s = entry();
        s.attached = true;
        s.client_name = "laptop2".to_string();
        s.name = "laptop2/work".to_string();
        assert_eq!(session_status(&s, 100), "attached");
        s.name = "mylaptop/work".to_string();
        assert_eq!(session_status(&s, 100), "attached by laptop2");
        s.last_heartbeat = 90;
        assert_eq!(session_status(&s, 100), "attached by laptop2 (heartbeat 10s ago)");
    }

    #[test]
    fn session_status_cols_idle_from_last_activity() {
        // Idle column = time since last terminal activity, compact format.
        let mut s = entry();
        s.last_activity = 100 - 60;
        assert_eq!(session_status_cols(&s, 100, "")[8], "1m");
    }

    #[test]
    fn session_status_cols_idle_unknown_is_dash() {
        // last_activity == 0 (older server) renders as "-", not a huge age.
        let s = entry();
        assert_eq!(session_status_cols(&s, 100, "")[8], "-");
    }

    #[test]
    fn session_status_cols_elides_ambient_client_prefix() {
        let mut s = entry();
        s.name = "mylaptop/work".to_string();
        let cols = session_status_cols(&s, 100, "mylaptop");
        assert_eq!(cols[1], "work"); // own prefix elided
    }

    #[test]
    fn session_status_cols_keeps_foreign_prefix() {
        let mut s = entry();
        s.name = "laptop2/work".to_string();
        let cols = session_status_cols(&s, 100, "mylaptop");
        assert_eq!(cols[1], "laptop2/work"); // foreign prefix kept
    }

    /// Look a column up by header so tests don't encode positions.
    fn column(row: &[String], full: bool, header: &str) -> String {
        let headers = table_headers(full);
        let i = headers.iter().position(|h| *h == header).unwrap_or_else(|| panic!("{header}"));
        row[i].clone()
    }

    #[test]
    fn compact_table_drops_diagnostic_columns() {
        assert_eq!(table_headers(false), ["Name", "Cmd", "CWD", "Idle", "Status"]);
        assert_eq!(
            table_headers(true),
            [
                "ID", "Name", "Cmd", "CWD", "Client", "PTY", "PID", "Created", "Idle", "Linger",
                "Status"
            ]
        );
        let mut s = entry();
        s.name = "mylaptop/work".to_string();
        s.attached = true;
        let compact = table_row(&s, 100, "mylaptop", false);
        assert_eq!(compact.len(), table_headers(false).len());
        assert_eq!(column(&compact, false, "Name"), "work");
        assert_eq!(column(&compact, false, "Status"), "attached by laptop");
        let full = table_row(&s, 100, "mylaptop", true);
        assert_eq!(full.len(), table_headers(true).len());
        assert_eq!(column(&full, true, "ID"), "3");
        assert_eq!(column(&full, true, "PID"), "1234");
        assert_eq!(column(&full, true, "Status"), "attached by laptop");
    }

    #[test]
    fn table_cwd_is_home_relative_in_both_modes() {
        let mut s = entry();
        s.cwd = "/home/x/code/gritty".to_string();
        assert_eq!(column(&table_row(&s, 100, "", false), false, "CWD"), "~/code/gritty");
        assert_eq!(column(&table_row(&s, 100, "", true), true, "CWD"), "~/code/gritty");
    }

    #[test]
    fn shorten_home_recognizes_any_home_dir_on_the_daemon_host() {
        // A daemon serves exactly one uid, so a session cwd under *a* home
        // directory is that user's home -- whichever OS layout the remote
        // uses. The local $HOME is not consulted: remote homes differ from it.
        assert_eq!(shorten_home("/home/chip"), "~");
        assert_eq!(shorten_home("/home/chip/src"), "~/src");
        assert_eq!(shorten_home("/Users/chip/src"), "~/src");
        assert_eq!(shorten_home("/root"), "~");
        assert_eq!(shorten_home("/root/src"), "~/src");
        assert_eq!(shorten_home("/var/root/x"), "~/x");
        assert_eq!(shorten_home("/homework/x"), "/homework/x");
        assert_eq!(shorten_home("/home"), "/home");
        assert_eq!(shorten_home("/tmp/x"), "/tmp/x");
        assert_eq!(shorten_home(""), "");
    }

    // -- parse_kill_target (kill-session argument resolution) --

    fn session_target(host: &str, session: &str) -> KillTarget {
        KillTarget::Session { host: host.to_string(), session: session.to_string() }
    }

    fn no_aliases() -> gritty::config::ConfigFile {
        gritty::config::ConfigFile::default()
    }

    #[test]
    fn kill_target_host_session_splits() {
        let cfg = no_aliases();
        assert_eq!(parse_kill_target(&cfg, "local:3", &[]), session_target("local", "3"));
        assert_eq!(parse_kill_target(&cfg, "remote:work", &[]), session_target("remote", "work"));
    }

    #[test]
    fn kill_target_bare_word_is_local_session() {
        let cfg = no_aliases();
        // Bare IDs and names go to `local` -- the reap-after-`ls` path.
        assert_eq!(parse_kill_target(&cfg, "3", &[]), session_target("local", "3"));
        assert_eq!(parse_kill_target(&cfg, "work", &[]), session_target("local", "work"));
    }

    #[test]
    fn kill_target_bare_known_host_stays_host() {
        let cfg = no_aliases();
        // `local` and known tunnel names keep the "list that host" behavior.
        let tunnels = vec!["devbox".to_string()];
        assert_eq!(
            parse_kill_target(&cfg, "local", &tunnels),
            KillTarget::HostOnly("local".to_string())
        );
        assert_eq!(
            parse_kill_target(&cfg, "devbox", &tunnels),
            KillTarget::HostOnly("devbox".to_string())
        );
        // Unknown bare word is still a local session even when tunnels exist.
        assert_eq!(parse_kill_target(&cfg, "work", &tunnels), session_target("local", "work"));
    }

    #[test]
    fn kill_target_bare_alias_is_host() {
        // A bare word that resolves through a configured alias is a host even
        // with no live tunnel -- aliases are only configured for connections.
        let cfg: gritty::config::ConfigFile =
            toml::from_str("[host.foo]\naliases = [\"foo.bar.com\"]\n").unwrap();
        assert_eq!(
            parse_kill_target(&cfg, "foo.bar.com", &[]),
            KillTarget::HostOnly("foo".to_string())
        );
        // And the host part of host:session resolves too.
        assert_eq!(parse_kill_target(&cfg, "foo.bar.com:3", &[]), session_target("foo", "3"));
    }

    #[test]
    fn kill_target_trailing_colon_is_host_only() {
        // `host:` (empty session) means the host itself, like parse_target.
        assert_eq!(
            parse_kill_target(&no_aliases(), "devbox:", &[]),
            KillTarget::HostOnly("devbox".to_string())
        );
    }

    #[test]
    fn kill_target_foreign_namespace_passes_through() {
        // A `/`-qualified name stays a session string; namespace resolution
        // happens later in kill_one (it's passed through literally).
        assert_eq!(
            parse_kill_target(&no_aliases(), "local:laptop2/work", &[]),
            session_target("local", "laptop2/work")
        );
    }

    // -- order_sessions (own-client highlighting and sort) --

    #[test]
    fn order_sessions_own_namespace_first_and_flagged() {
        let sessions = vec![
            auto_entry("laptop2/work", false),
            auto_entry("mylaptop/build", false),
            auto_entry("default", false),
            auto_entry("mylaptop/edit", false),
        ];
        let ordered = order_sessions(&sessions, "mylaptop");
        let names: Vec<&str> = ordered.iter().map(|(s, _)| s.name.as_str()).collect();
        assert_eq!(names, vec!["mylaptop/build", "mylaptop/edit", "laptop2/work", "default"]);
        let own_flags: Vec<bool> = ordered.iter().map(|(_, own)| *own).collect();
        assert_eq!(own_flags, vec![true, true, false, false]);
    }

    #[test]
    fn order_sessions_groups_foreign_by_namespace() {
        // Foreign sessions interleaved by the server's id-order regroup by
        // namespace, in name order.
        let sessions = vec![
            auto_entry("zeta/1", false),
            auto_entry("alpha/9", false),
            auto_entry("zeta/0", false),
            auto_entry("alpha/2", false),
        ];
        let ordered = order_sessions(&sessions, "mylaptop");
        let names: Vec<&str> = ordered.iter().map(|(s, _)| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha/2", "alpha/9", "zeta/0", "zeta/1"]);
    }

    #[test]
    fn order_sessions_sorts_numbered_slots_numerically_before_names() {
        let sessions =
            ["titan/10", "titan/build", "titan/2", "titan/0"].map(|name| auto_entry(name, false));
        let ordered = order_sessions(&sessions, "titan");
        let names: Vec<&str> = ordered.iter().map(|(s, _)| s.name.as_str()).collect();
        assert_eq!(names, ["titan/0", "titan/2", "titan/10", "titan/build"]);
    }

    #[test]
    fn order_sessions_empty_ambient_marks_nothing_own() {
        // An empty ambient client name (no elision context) must not flag
        // every session as own -- `"".starts_with("/")` style bugs.
        let sessions = vec![auto_entry("laptop2/work", false), auto_entry("default", false)];
        let ordered = order_sessions(&sessions, "");
        assert!(ordered.iter().all(|(_, own)| !own));
    }

    // -- group_by_daemon / group_header (bare `gritty ls` dashboard) --

    fn probed_ok(host: &str, dest: &str, server_id: u64) -> ProbedHost {
        ProbedHost {
            host: host.to_string(),
            tunnel: Some((dest.to_string(), "healthy".to_string())),
            outcome: Ok((server_id, vec![entry()])),
        }
    }

    fn probed_local(server_id: u64) -> ProbedHost {
        ProbedHost { host: "local".to_string(), tunnel: None, outcome: Ok((server_id, vec![])) }
    }

    fn probed_err(host: &str, dest: &str, status: &str, err: &str) -> ProbedHost {
        ProbedHost {
            host: host.to_string(),
            tunnel: Some((dest.to_string(), status.to_string())),
            outcome: Err(err.to_string()),
        }
    }

    #[test]
    fn group_by_daemon_merges_same_server_id() {
        // Two tunnel names pointing at the same remote daemon collapse into
        // one group -- the duplicate-listing fix.
        let groups = group_by_daemon(vec![
            probed_ok("fate", "fate", 42),
            probed_ok("fate.x.pattern.net", "fate.x.pattern.net", 42),
        ]);
        assert_eq!(groups.len(), 1);
        let names: Vec<&str> = groups[0].members.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(names, vec!["fate", "fate.x.pattern.net"]);
        // Sessions kept once, not concatenated twice.
        assert_eq!(groups[0].result.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn group_by_daemon_distinct_daemons_stay_separate() {
        let groups =
            group_by_daemon(vec![probed_local(1), probed_ok("devbox", "devbox.example.com", 2)]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].members[0].0, "local"); // discovery order preserved
        assert_eq!(groups[1].members[0].0, "devbox");
    }

    #[test]
    fn group_by_daemon_failed_probes_never_merge() {
        // Two failures (no server_id) must not merge with each other -- there
        // is no identity to merge on.
        let groups = group_by_daemon(vec![
            probed_err("a", "a.example.com", "reconnecting", "probe timed out after 2s"),
            probed_err("b", "b.example.com", "reconnecting", "probe timed out after 2s"),
        ]);
        assert_eq!(groups.len(), 2);
    }

    #[test]
    fn group_header_local_has_no_annotation() {
        let groups = group_by_daemon(vec![probed_local(1)]);
        assert_eq!(group_header(&groups[0]), ("local".to_string(), None));
    }

    #[test]
    fn group_header_shows_informative_destination_and_status() {
        // Tunnel name `fate` with destination `fate.x.pattern.net`: the
        // destination adds information, so it appears before the status.
        let groups = group_by_daemon(vec![probed_ok("fate", "fate.x.pattern.net", 1)]);
        let (names, annotation) = group_header(&groups[0]);
        assert_eq!(names, "fate");
        assert_eq!(annotation.as_deref(), Some("fate.x.pattern.net, healthy"));
    }

    #[test]
    fn group_header_elides_redundant_destination() {
        // Destination identical to the tunnel name adds nothing.
        let groups = group_by_daemon(vec![probed_ok("fate", "fate", 1)]);
        let (names, annotation) = group_header(&groups[0]);
        assert_eq!(names, "fate");
        assert_eq!(annotation.as_deref(), Some("healthy"));
    }

    #[test]
    fn group_header_merged_group_says_same_daemon() {
        let groups = group_by_daemon(vec![
            probed_ok("fate", "fate", 42),
            probed_ok("fate.x.pattern.net", "fate.x.pattern.net", 42),
        ]);
        let (names, annotation) = group_header(&groups[0]);
        assert_eq!(names, "fate, fate.x.pattern.net");
        assert_eq!(annotation.as_deref(), Some("same daemon, healthy"));
    }

    #[test]
    fn is_listable_drops_only_dead_orphaned_sockets() {
        // A dead orphaned socket file (no tunnel, not local, probe failed) is
        // litter, not a connection.
        let orphan_dead = ProbedHost {
            host: "old-tunnel".to_string(),
            tunnel: None,
            outcome: Err("connect: Connection refused".to_string()),
        };
        assert!(!is_listable(&orphan_dead));

        // ...but an orphaned socket that answers is a live daemon -- show it.
        let orphan_live =
            ProbedHost { host: "old-tunnel".to_string(), tunnel: None, outcome: Ok((9, vec![])) };
        assert!(is_listable(&orphan_live));

        // A broken local daemon and a broken live tunnel both stay visible.
        let local_dead = ProbedHost {
            host: "local".to_string(),
            tunnel: None,
            outcome: Err("connect: Connection refused".to_string()),
        };
        assert!(is_listable(&local_dead));
        assert!(is_listable(&probed_err("devbox", "devbox", "reconnecting", "timed out")));
    }

    #[test]
    fn group_header_reconnecting_wins_over_healthy() {
        // A failed probe whose flock says "reconnecting" surfaces that status
        // -- it is the state the user needs to act on.
        let groups =
            group_by_daemon(vec![probed_err("devbox", "devbox", "reconnecting", "timed out")]);
        let (_, annotation) = group_header(&groups[0]);
        assert_eq!(annotation.as_deref(), Some("reconnecting"));
    }
}
