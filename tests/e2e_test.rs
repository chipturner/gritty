use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use gritty::protocol::{Frame, FrameCodec};
use gritty::server::{ClientConn, SessionConfig};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::codec::Framed;

static TEST_ID: AtomicU32 = AtomicU32::new(0);

/// Shared temp directory for all e2e test sockets (isolated from /tmp).
static TEST_DIR: LazyLock<tempfile::TempDir> = LazyLock::new(|| tempfile::tempdir().unwrap());

/// Distinctive prefix of the server's reconnect replay divider: dim SGR followed
/// by the first box-drawing rule character. Used to assert presence/absence and
/// ordering without coupling tests to the full rule width.
const RECONNECT_DIVIDER: &str = "\x1b[2m\u{2500}";

fn unique_agent_socket_path() -> PathBuf {
    let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    TEST_DIR.path().join(format!("agent-{pid}-{id}.sock"))
}

fn unique_svc_socket_path() -> PathBuf {
    let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    TEST_DIR.path().join(format!("svc-{pid}-{id}.sock"))
}

/// Path for a done-flag a shell job touches when it finishes, so tests can
/// poll for completion instead of sleeping a guessed duration.
fn unique_flag_path() -> PathBuf {
    let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    TEST_DIR.path().join(format!("flag-{pid}-{id}"))
}

/// Poll `cond` until it returns true or `limit` elapses. Returns the final value.
async fn wait_until(mut cond: impl FnMut() -> bool, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cond()
}

/// The shell tests run inside the session PTY. The default (None) spawns
/// `$SHELL -l`, which sources the user's full dotfiles -- fine alone, but
/// with the whole suite starting at once the herd of login-shell inits can
/// take tens of seconds each. `exec sh` gives a POSIX shell in milliseconds
/// through the identical spawn/relay/env path (`$SHELL -c "exec sh"`), and
/// `exec` keeps shell_pid pointing at the shell the tests signal.
/// `login_shell_starts_in_home` still exercises the real `-l` path.
const FAST_SHELL: &str = "exec sh";

/// Spawn a server task connected via socketpair + channel.
/// Returns (client_tx for takeover, client-side framed, server join handle).
async fn setup_session() -> (
    mpsc::UnboundedSender<ClientConn>,
    Framed<UnixStream, FrameCodec>,
    JoinHandle<anyhow::Result<()>>,
    Arc<OnceLock<gritty::server::SessionMetadata>>,
) {
    setup_session_cmd(Some(FAST_SHELL.to_string())).await
}

/// Like `setup_session`, with an explicit session command (None = login shell).
async fn setup_session_cmd(
    command: Option<String>,
) -> (
    mpsc::UnboundedSender<ClientConn>,
    Framed<UnixStream, FrameCodec>,
    JoinHandle<anyhow::Result<()>>,
    Arc<OnceLock<gritty::server::SessionMetadata>>,
) {
    let (client_tx, client_rx) = mpsc::unbounded_channel();
    let meta = Arc::new(OnceLock::new());
    let meta_clone = Arc::clone(&meta);
    let agent_path = unique_agent_socket_path();
    let svc_path = unique_svc_socket_path();
    let handle = tokio::spawn(async move {
        gritty::server::run(
            client_rx,
            meta_clone,
            SessionConfig {
                agent_socket_path: agent_path,
                svc_socket_path: svc_path,
                command,
                ..Default::default()
            },
        )
        .await
    });

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();

    let mut framed = Framed::new(client_stream, FrameCodec);
    // Send empty Env frame so server doesn't wait for the Env timeout before spawning shell
    framed.send(Frame::Env { vars: vec![] }).await.unwrap();

    (client_tx, framed, handle, meta)
}

/// Like setup_session but also returns the service socket path.
async fn setup_session_with_svc_path() -> (
    mpsc::UnboundedSender<ClientConn>,
    Framed<UnixStream, FrameCodec>,
    JoinHandle<anyhow::Result<()>>,
    Arc<OnceLock<gritty::server::SessionMetadata>>,
    PathBuf,
) {
    setup_svc_session(0).await
}

/// Like [`setup_session_with_svc_path`], with the attached client advertising
/// `capabilities` (e.g. `CAP_CLIPBOARD`).
async fn setup_svc_session(
    capabilities: u32,
) -> (
    mpsc::UnboundedSender<ClientConn>,
    Framed<UnixStream, FrameCodec>,
    JoinHandle<anyhow::Result<()>>,
    Arc<OnceLock<gritty::server::SessionMetadata>>,
    PathBuf,
) {
    let (client_tx, client_rx) = mpsc::unbounded_channel();
    let meta = Arc::new(OnceLock::new());
    let meta_clone = Arc::clone(&meta);
    let agent_path = unique_agent_socket_path();
    let svc_path = unique_svc_socket_path();
    let svc_path_clone = svc_path.clone();
    let handle = tokio::spawn(async move {
        gritty::server::run(
            client_rx,
            meta_clone,
            SessionConfig {
                agent_socket_path: agent_path,
                svc_socket_path: svc_path,
                command: Some(FAST_SHELL.to_string()),
                ..Default::default()
            },
        )
        .await
    });

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();

    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Env { vars: vec![] }).await.unwrap();

    (client_tx, framed, handle, meta, svc_path_clone)
}

/// Spawn a server task, send an Env frame before the first Resize.
/// Returns same tuple as setup_session().
async fn setup_session_with_env(
    env_vars: Vec<(String, String)>,
) -> (
    mpsc::UnboundedSender<ClientConn>,
    Framed<UnixStream, FrameCodec>,
    JoinHandle<anyhow::Result<()>>,
    Arc<OnceLock<gritty::server::SessionMetadata>>,
) {
    let (client_tx, client_rx) = mpsc::unbounded_channel();
    let meta = Arc::new(OnceLock::new());
    let meta_clone = Arc::clone(&meta);
    let agent_path = unique_agent_socket_path();
    let svc_path = unique_svc_socket_path();
    let handle = tokio::spawn(async move {
        gritty::server::run(
            client_rx,
            meta_clone,
            SessionConfig {
                agent_socket_path: agent_path,
                svc_socket_path: svc_path,
                command: Some(FAST_SHELL.to_string()),
                ..Default::default()
            },
        )
        .await
    });

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();

    let mut framed = Framed::new(client_stream, FrameCodec);
    // Send Env frame so server reads it before spawning shell
    framed.send(Frame::Env { vars: env_vars }).await.unwrap();

    (client_tx, framed, handle, meta)
}

/// Wait for shell to produce initial output (confirms it's alive).
async fn wait_for_shell(framed: &mut Framed<UnixStream, FrameCodec>) {
    // Send initial resize
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    // Probe until the shell *executes* a command, not merely produces output.
    // Input typed too early races the PTY spawn, and shell init (zsh's
    // line-editor setup) can flush queued input with tcsetattr(TCSAFLUSH) --
    // the line discipline still echoes such input, so echoed bytes prove
    // nothing. Only the arithmetic expansion proves the shell is reading:
    // the typed probe contains "READY:$((41+1))", never "READY:42".
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut out: Vec<u8> = Vec::new();
    loop {
        framed.send(Frame::Data(Bytes::from("echo READY:$((41+1))\n"))).await.unwrap();
        let retry_at = tokio::time::Instant::now() + Duration::from_millis(300);
        loop {
            let now = tokio::time::Instant::now();
            if now >= retry_at {
                break;
            }
            match timeout(retry_at - now, framed.next()).await {
                Ok(Some(Ok(Frame::Data(data) | Frame::Notice(data)))) => {
                    out.extend_from_slice(&data);
                    if out.windows(8).any(|w| w == b"READY:42") {
                        return;
                    }
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(e))) => panic!("decode error while waiting for shell: {e}"),
                Ok(None) => panic!("stream ended while waiting for shell"),
                Err(_) => break,
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "shell did not execute the readiness probe within 15s, got: {:?}",
                String::from_utf8_lossy(&out)
            );
        }
    }
}

/// Drain all available terminal-output frames within a timeout, return the
/// concatenated bytes. Collects both `Data` (the live PTY stream) and `Notice`
/// (server reconnect chrome: dividers, truncation markers, priming) since both
/// render to the user's terminal -- a test asserting on what the user sees
/// shouldn't care which frame type carried a given byte.
async fn read_available_data(
    framed: &mut Framed<UnixStream, FrameCodec>,
    wait: Duration,
) -> Vec<u8> {
    let mut out = Vec::new();
    while let Ok(Some(Ok(frame))) = timeout(wait, framed.next()).await {
        match frame {
            Frame::Data(data) | Frame::Notice(data) => out.extend_from_slice(&data),
            _ => {}
        }
    }
    out
}

/// Read terminal-output frames until the concatenated bytes contain `needle`
/// or `limit` elapses, returning everything read either way -- callers assert
/// on the content, so a timeout surfaces as the same failure with context.
/// Unlike `read_available_data` this returns the moment the marker arrives
/// instead of charging a full silence window.
async fn read_until_contains(
    framed: &mut Framed<UnixStream, FrameCodec>,
    needle: &str,
    limit: Duration,
) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + limit;
    let mut out: Vec<u8> = Vec::new();
    let mut searched: usize = 0;
    loop {
        // Rescan only the tail that could hold a match spanning new bytes.
        let start = searched.saturating_sub(needle.len().saturating_sub(1));
        if out[start..].windows(needle.len()).any(|w| w == needle.as_bytes()) {
            return out;
        }
        searched = out.len();
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return out;
        }
        match timeout(deadline - now, framed.next()).await {
            Ok(Some(Ok(Frame::Data(data) | Frame::Notice(data)))) => out.extend_from_slice(&data),
            Ok(Some(Ok(_))) => {}
            _ => return out,
        }
    }
}

/// Consume the pending output burst (shell banner, prompt, reconnect replay)
/// without paying a long silence window. Assertions downstream are
/// marker-based, so bytes still trickling in afterwards are harmless.
async fn settle(framed: &mut Framed<UnixStream, FrameCodec>) {
    read_available_data(framed, Duration::from_millis(50)).await;
}

/// Round-trip a Ping so every frame sent before it is guaranteed processed:
/// the session task handles frames from one stream in order, so the Pong
/// proves the earlier frames (e.g. OpenForward) have been acted on.
async fn sync_ping(framed: &mut Framed<UnixStream, FrameCodec>) {
    framed.send(Frame::Ping).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match timeout(Duration::from_secs(1), framed.next()).await {
            Ok(Some(Ok(Frame::Pong))) => return,
            _ if tokio::time::Instant::now() >= deadline => panic!("no Pong within 3s"),
            _ => continue,
        }
    }
}

/// Block until the server has observed the client disconnect, by polling the
/// session's `attached` metadata flag -- the event-driven replacement for
/// "sleep 300ms and hope the EOF was noticed".
async fn wait_detached(meta: &Arc<OnceLock<gritty::server::SessionMetadata>>) {
    let m = meta.get().expect("metadata should be set");
    assert!(
        wait_until(|| !m.attached.load(Ordering::Relaxed), Duration::from_secs(5)).await,
        "server should notice client disconnect"
    );
}

/// Ask the server for its authoritative output-stream offset
/// (`History::total()`), parsed out of the `DiagResponse` text. Deriving the
/// rendered offset by counting bytes from time-boxed reads is racy: a loaded
/// runner can emit PTY output (e.g. a post-command prompt redraw) after the
/// read window closes, leaving the test's offset behind the server's so a
/// "clean" resume legitimately -- but surprisingly -- replays the uncounted
/// tail. The server's own offset makes the resume deterministic.
async fn server_stream_offset(framed: &mut Framed<UnixStream, FrameCodec>) -> u64 {
    framed.send(Frame::DiagRequest).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match timeout(Duration::from_secs(1), framed.next()).await {
            Ok(Some(Ok(Frame::DiagResponse { text }))) => {
                // "...history: N bytes in M chunks (offset K, cap C)..."
                let after =
                    text.split("(offset ").nth(1).expect("diag text should report an offset");
                return after
                    .split([',', ')'])
                    .next()
                    .unwrap()
                    .trim()
                    .parse()
                    .expect("offset should be a number");
            }
            _ if tokio::time::Instant::now() >= deadline => {
                panic!("no DiagResponse within 3s");
            }
            _ => continue,
        }
    }
}

/// Read frames until we see an Exit frame or timeout.
async fn expect_exit_frame(
    framed: &mut Framed<UnixStream, FrameCodec>,
    wait: Duration,
) -> Option<i32> {
    loop {
        match timeout(wait, framed.next()).await {
            Ok(Some(Ok(Frame::Exit { code }))) => return Some(code),
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            _ => return None,
        }
    }
}

#[tokio::test]
async fn server_spawns_shell_and_relays_output() {
    let (_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn server_relays_command_output() {
    let (_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed.send(Frame::Data(Bytes::from("echo TTYLEPORT_TEST_OK\n"))).await.unwrap();

    let output =
        read_until_contains(&mut framed, "TTYLEPORT_TEST_OK", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("TTYLEPORT_TEST_OK"),
        "expected command output in relay, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn server_sends_exit_frame_on_shell_exit() {
    let (_tx, mut framed, _server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed.send(Frame::Data(Bytes::from("exit 42\n"))).await.unwrap();

    let code = expect_exit_frame(&mut framed, Duration::from_secs(5)).await;
    assert_eq!(code, Some(42), "expected exit code 42");
}

#[tokio::test]
async fn server_sends_shutdown_frame_on_client_conn_shutdown() {
    // `daemon::shutdown()` sends `ClientConn::Shutdown` to each session on
    // kill-server / SIGTERM. The session task must forward `Frame::ServerShutdown`
    // to the attached client so it exits cleanly instead of spinning in its
    // reconnect loop.
    let (client_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    client_tx.send(ClientConn::Shutdown).unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut got_shutdown = false;
    loop {
        match timeout(Duration::from_millis(500), framed.next()).await {
            Ok(Some(Ok(Frame::ServerShutdown))) => {
                got_shutdown = true;
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            Ok(Some(Ok(other))) => panic!("expected ServerShutdown, got {other:?}"),
            Ok(Some(Err(e))) => panic!("decode error: {e}"),
            Ok(None) => break,
            Err(_) if tokio::time::Instant::now() < deadline => continue,
            Err(_) => break,
        }
    }
    assert!(got_shutdown, "attached client should receive ServerShutdown");

    let result = timeout(Duration::from_secs(3), server).await;
    assert!(result.is_ok(), "session task should exit after ClientConn::Shutdown");
}

#[tokio::test]
async fn server_shutdown_while_detached_exits_cleanly() {
    // ClientConn::Shutdown while no client is attached (the 'drain loop)
    // should cause the session task to exit promptly.
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Detach.
    drop(framed);
    wait_detached(&meta).await;

    client_tx.send(ClientConn::Shutdown).unwrap();

    let result = timeout(Duration::from_secs(3), server).await;
    assert!(result.is_ok(), "session task should exit after ClientConn::Shutdown while detached");
}

#[tokio::test]
async fn reconnect_preserves_shell_session() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed.send(Frame::Data(Bytes::from("export TTYLEPORT_MARKER=alive\n"))).await.unwrap();
    settle(&mut framed).await;

    // Disconnect by dropping the framed stream
    drop(framed);
    wait_detached(&meta).await;

    // Second connection via socketpair through channel
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    // The VALUE: prefix keeps the assertion from matching the replayed
    // `export` line or the echoed command -- only the shell's expansion of
    // the variable can produce it, so no pre-drain of the replay is needed.
    framed.send(Frame::Data(Bytes::from("echo VALUE:$TTYLEPORT_MARKER\n"))).await.unwrap();

    let output = read_until_contains(&mut framed, "VALUE:alive", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("VALUE:alive"),
        "shell session should persist across reconnect, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn server_exits_when_shell_dies_while_disconnected() {
    let (_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed.send(Frame::Data(Bytes::from("sleep 0.5 && exit 0\n"))).await.unwrap();

    // Disconnect. The Data frame above is processed before the EOF (frames on
    // one stream are handled in order), so the command still reaches the PTY.
    drop(framed);

    // Server should exit once the shell dies
    let result = timeout(Duration::from_secs(5), server).await;
    assert!(result.is_ok(), "server should exit after shell dies while disconnected");
}

#[tokio::test]
async fn second_client_detaches_first() {
    let (client_tx, mut client1, server, _meta) = setup_session().await;
    wait_for_shell(&mut client1).await;
    settle(&mut client1).await;

    // Second client connects via channel — should take over the session
    let (server_stream2, client_stream2) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream2, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut client2 = Framed::new(client_stream2, FrameCodec);
    client2.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    // First client should receive Detached
    let mut got_detached = false;
    loop {
        match timeout(Duration::from_secs(3), client1.next()).await {
            Ok(Some(Ok(Frame::Detached))) => {
                got_detached = true;
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            _ => break,
        }
    }
    assert!(got_detached, "first client should receive Detached frame");

    // Second client should be able to interact with the shell
    client2.send(Frame::Data(Bytes::from("echo TAKEOVER_OK\n"))).await.unwrap();

    let output = read_until_contains(&mut client2, "TAKEOVER_OK", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("TAKEOVER_OK"),
        "second client should be able to use the session, got: {output_str}"
    );

    let _ = client2.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn idle_evict_closes_socket_not_detached() {
    // Regression: idle-evict used to send Frame::Detached, which a suspended
    // laptop would read on wake as a terminal "taken over" and exit 0 instead
    // of reconnecting. It must close the socket (EOF) so the client routes to
    // its auto-reconnect loop, and the session must survive for that reconnect.
    let (client_tx, client_rx) = mpsc::unbounded_channel();
    let meta = Arc::new(OnceLock::new());
    let meta_clone = Arc::clone(&meta);
    let agent_path = unique_agent_socket_path();
    let svc_path = unique_svc_socket_path();
    let server = tokio::spawn(async move {
        gritty::server::run(
            client_rx,
            meta_clone,
            SessionConfig {
                agent_socket_path: agent_path,
                svc_socket_path: svc_path,
                command: Some(FAST_SHELL.to_string()),
                idle_evict_timeout: Duration::from_secs(2),
                ..Default::default()
            },
        )
        .await
    });

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut client1 = Framed::new(client_stream, FrameCodec);
    client1.send(Frame::Env { vars: vec![] }).await.unwrap();
    wait_for_shell(&mut client1).await;
    read_available_data(&mut client1, Duration::from_millis(200)).await;

    // Anchor last_client_frame_at so the evict window starts now, not at the
    // Resize sent inside wait_for_shell.
    client1.send(Frame::Ping).await.unwrap();

    // Go silent: the idle-evict arm should fire after ~2s. The client must
    // observe EOF (None), never Frame::Detached.
    loop {
        match timeout(Duration::from_secs(5), client1.next()).await {
            Ok(Some(Ok(Frame::Detached))) => {
                panic!("idle-evict sent Frame::Detached; client would exit instead of reconnecting")
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) | Ok(None) => break,
            Err(_) => panic!("idle-evict did not fire within 5s"),
        }
    }
    assert!(
        !meta.get().map(|m| m.attached.load(Ordering::Relaxed)).unwrap_or(true),
        "session should be marked detached after idle-evict",
    );

    // Session must survive: a fresh client can attach and interact.
    let (server_stream2, client_stream2) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream2, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut client2 = Framed::new(client_stream2, FrameCodec);
    client2.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();
    client2.send(Frame::Data(Bytes::from("echo EVICT_OK\n"))).await.unwrap();
    let output = read_until_contains(&mut client2, "EVICT_OK", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("EVICT_OK"),
        "reconnecting client should be able to use the session, got: {output_str}",
    );

    let _ = client2.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn exit_code_zero_sends_exit_frame() {
    let (_tx, mut framed, _server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed.send(Frame::Data(Bytes::from("exit 0\n"))).await.unwrap();

    let code = expect_exit_frame(&mut framed, Duration::from_secs(5)).await;
    assert_eq!(code, Some(0), "expected exit code 0");
}

#[tokio::test]
async fn exit_code_signal_death() {
    let (_tx, mut framed, _server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Wait for metadata
    assert!(
        wait_until(
            || meta
                .get()
                .map(|m| m.shell_pid.load(std::sync::atomic::Ordering::Relaxed) > 0)
                .unwrap_or(false),
            Duration::from_secs(5)
        )
        .await,
        "should have shell PID in metadata"
    );
    let shell_pid = meta.get().unwrap().shell_pid.load(std::sync::atomic::Ordering::Relaxed);

    unsafe {
        libc::kill(shell_pid as i32, libc::SIGKILL);
    }

    let code = expect_exit_frame(&mut framed, Duration::from_secs(5)).await;
    assert!(code.is_some(), "expected Exit frame after SIGKILL");
}

#[tokio::test]
async fn rapid_reconnect_cycles() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed.send(Frame::Data(Bytes::from("export RAPID_TEST_MARKER=survived\n"))).await.unwrap();
    settle(&mut framed).await;

    // Rapidly disconnect and reconnect 3 times
    for _i in 0..3 {
        drop(framed);
        wait_detached(&meta).await;

        let (server_stream, client_stream) = UnixStream::pair().unwrap();
        client_tx
            .send(ClientConn::Active {
                framed: Framed::new(server_stream, FrameCodec),
                client_name: String::new(),
                capabilities: 0,
                cols: 0,
                rows: 0,
                rendered_offset: 0,
                line_dirty: false,
                is_fresh: false,
            })
            .unwrap();
        framed = Framed::new(client_stream, FrameCodec);
        framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();
        settle(&mut framed).await;
    }

    // VALUE: prefix so neither the replayed export nor the echoed command
    // can satisfy the assertion -- only the shell expanding the variable.
    framed.send(Frame::Data(Bytes::from("echo VALUE:$RAPID_TEST_MARKER\n"))).await.unwrap();
    let output = read_until_contains(&mut framed, "VALUE:survived", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("VALUE:survived"),
        "shell should survive rapid reconnect cycles, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn control_frame_on_session_is_ignored() {
    let (_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Send various control frames that make no sense on a session connection
    framed.send(Frame::ListSessions).await.unwrap();
    framed.send(Frame::KillServer).await.unwrap();
    framed
        .send(Frame::NewSession {
            name: "bogus".to_string(),
            command: String::new(),
            cwd: String::new(),
            cols: 0,
            rows: 0,
            client_name: String::new(),
            linger_secs: 0,
        })
        .await
        .unwrap();

    // No sleep needed: the echo below is processed after the control frames
    // (same stream, in order), so its output proves they were survived.
    framed.send(Frame::Data(Bytes::from("echo STILL_ALIVE\n"))).await.unwrap();

    let output = read_until_contains(&mut framed, "STILL_ALIVE", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("STILL_ALIVE"),
        "server should survive control frames on session, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn pty_buffer_saturation_and_resume() {
    let (client_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let flag = unique_flag_path();
    framed
        .send(Frame::Data(Bytes::from(format!(
            "{{ sleep 0.3; seq 1 2000; echo PTY_DRAINED_OK; touch {}; }} &\n",
            flag.display()
        ))))
        .await
        .unwrap();

    // Disconnect, then wait for the background job to finish -- it can only
    // do so if the server keeps draining the PTY while detached, which is
    // exactly what this test guards.
    drop(framed);
    assert!(
        wait_until(|| flag.exists(), Duration::from_secs(15)).await,
        "background job did not finish while detached (PTY drain stalled?)"
    );

    // Reconnect via socketpair
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    let output = read_until_contains(&mut framed, "PTY_DRAINED_OK", Duration::from_secs(10)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("PTY_DRAINED_OK"),
        "shell should resume after PTY buffer drain, got last 200 chars: {}",
        &output_str[output_str.len().saturating_sub(200)..]
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn pty_ring_buffer_drains_during_disconnect() {
    let (client_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Start a background job that outputs more than 4KB (kernel PTY buffer)
    // but less than 1MB (ring buffer cap)
    let flag = unique_flag_path();
    framed
        .send(Frame::Data(Bytes::from(format!(
            "{{ sleep 0.3; seq 1 5000; echo RING_BUF_OK; touch {}; }} &\n",
            flag.display()
        ))))
        .await
        .unwrap();

    // Disconnect, then wait for the job to complete (it would stall without
    // the ring buffer draining the PTY).
    drop(framed);
    assert!(
        wait_until(|| flag.exists(), Duration::from_secs(15)).await,
        "background job did not finish while detached (ring buffer stalled?)"
    );

    // Reconnect
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    // Should get buffered output including the marker
    let output = read_until_contains(&mut framed, "RING_BUF_OK", Duration::from_secs(10)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("RING_BUF_OK"),
        "ring buffer should have captured output during disconnect, got last 200 chars: {}",
        &output_str[output_str.len().saturating_sub(200)..]
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn pty_ring_buffer_caps_at_limit() {
    let (client_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Generate ~1.3MB of output (exceeds 1MB ring buffer cap)
    let flag = unique_flag_path();
    framed
        .send(Frame::Data(Bytes::from(format!(
            "{{ sleep 0.3; seq 1 200000; echo CAP_TEST_DONE; touch {}; }} &\n",
            flag.display()
        ))))
        .await
        .unwrap();

    // Disconnect and wait for the job to complete
    drop(framed);
    assert!(
        wait_until(|| flag.exists(), Duration::from_secs(30)).await,
        "background job did not finish while detached"
    );

    // Reconnect
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    // Should get the tail of the output (ring buffer dropped old data)
    let output = read_until_contains(&mut framed, "CAP_TEST_DONE", Duration::from_secs(10)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("CAP_TEST_DONE"),
        "tail of output should be preserved even when buffer overflows cap, got last 200 chars: {}",
        &output_str[output_str.len().saturating_sub(200)..]
    );
    // Verify we didn't get all 2MB+ (some was dropped)
    assert!(output.len() < 1_500_000, "ring buffer should cap output, got {} bytes", output.len());

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn resize_propagates_to_pty() {
    let (_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // No sleep: the Resize is processed before the Data frame (same stream),
    // so stty runs against the already-resized PTY.
    framed.send(Frame::Resize { cols: 132, rows: 43 }).await.unwrap();

    framed.send(Frame::Data(Bytes::from("stty size\n"))).await.unwrap();
    let output = read_until_contains(&mut framed, "43 132", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("43 132"),
        "PTY should reflect resize (43 rows, 132 cols), got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn metadata_reflects_attached_state() {
    let (client_tx, mut framed, server, meta) = setup_session().await;

    // Wait for metadata to be set
    assert!(
        wait_until(|| meta.get().is_some(), Duration::from_secs(5)).await,
        "metadata should be set after server starts"
    );
    let m = meta.get().unwrap();

    // The first client was already sent via setup_session, so attached should be true after shell starts
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;
    assert!(
        m.attached.load(std::sync::atomic::Ordering::Relaxed),
        "should be attached after client connects"
    );

    // Disconnect
    drop(framed);
    wait_detached(&meta).await;

    // Reconnect and clean up
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();
    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn client_explicit_exit_frame() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Send Exit frame from client side; the server treats it as a disconnect.
    framed.send(Frame::Exit { code: 0 }).await.unwrap();
    wait_detached(&meta).await;

    // Server should still be running (it treats Exit as client disconnect).
    // Reconnect to verify shell is alive.
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();
    settle(&mut framed).await;

    framed.send(Frame::Data(Bytes::from("echo EXIT_FRAME_OK\n"))).await.unwrap();
    let output = read_until_contains(&mut framed, "EXIT_FRAME_OK", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("EXIT_FRAME_OK"),
        "shell should survive client Exit frame, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn high_throughput_data_relay() {
    let (_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed
        .send(Frame::Data(Bytes::from(
            "head -c 2000000 /dev/urandom | base64; echo THROUGHPUT_DONE\n",
        )))
        .await
        .unwrap();

    let mut total = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match timeout(Duration::from_secs(2), framed.next()).await {
            Ok(Some(Ok(Frame::Data(data)))) => total.extend_from_slice(&data),
            _ => {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                let s = String::from_utf8_lossy(&total);
                if s.contains("THROUGHPUT_DONE") {
                    break;
                }
                continue;
            }
        }
    }

    let output_str = String::from_utf8_lossy(&total);
    assert!(
        output_str.contains("THROUGHPUT_DONE"),
        "expected throughput marker, got {} bytes (last 100: {})",
        total.len(),
        &output_str[output_str.len().saturating_sub(100)..],
    );

    assert!(total.len() > 1_000_000, "expected >1MB of output, got {} bytes", total.len(),);

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn ping_pong_heartbeat() {
    let (_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Send Ping, expect Pong back
    framed.send(Frame::Ping).await.unwrap();
    let mut got_pong = false;
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::Pong))) => {
                got_pong = true;
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            _ => break,
        }
    }
    assert!(got_pong, "server should reply with Pong to Ping");

    // Verify last_heartbeat was updated in metadata
    let m = meta.get().expect("metadata should be set");
    assert!(
        wait_until(
            || m.last_heartbeat.load(std::sync::atomic::Ordering::Relaxed) > 0,
            Duration::from_secs(2)
        )
        .await,
        "last_heartbeat should be updated after Ping"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn metadata_tracks_activity_and_presence() {
    let (_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let m = meta.get().expect("metadata should be set");

    // Attach alone (no Ping sent yet) records client presence.
    let presence = m.last_heartbeat.load(std::sync::atomic::Ordering::Relaxed);
    assert!(presence > 0, "attach should record client presence without a Ping");

    // Terminal I/O (keystrokes in, PTY output back) advances last_activity
    // to at least the wall-clock time the I/O happened.
    let before =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    framed.send(Frame::Data(Bytes::from("echo ACTIVITY_OK\n"))).await.unwrap();
    let output = read_until_contains(&mut framed, "ACTIVITY_OK", Duration::from_secs(5)).await;
    assert!(String::from_utf8_lossy(&output).contains("ACTIVITY_OK"));
    let activity = m.last_activity.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        activity >= before,
        "last_activity ({activity}) should be at or after the I/O ({before})"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

/// The client pings only when it has sent nothing for a while, so typing has to
/// count as presence too.
#[tokio::test]
async fn keystrokes_count_as_client_presence() {
    let (_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let m = meta.get().expect("metadata should be set");
    m.last_heartbeat.store(0, Ordering::Relaxed);
    framed.send(Frame::Data(Bytes::from("echo TYPED:$((41+1))\n"))).await.unwrap();
    read_until_contains(&mut framed, "TYPED:42", Duration::from_secs(5)).await;
    let presence = m.last_heartbeat.load(Ordering::Relaxed);
    assert!(presence > 0, "a keystroke should record client presence");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn env_vars_forwarded() {
    let (_tx, mut framed, server, _meta) =
        setup_session_with_env(vec![("TERM".to_string(), "xterm-test-42".to_string())]).await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed.send(Frame::Data(Bytes::from("echo $TERM\n"))).await.unwrap();

    let output = read_until_contains(&mut framed, "xterm-test-42", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("xterm-test-42"),
        "expected forwarded TERM in output, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn disallowed_env_vars_rejected() {
    let (_tx, mut framed, server, _meta) = setup_session_with_env(vec![
        ("TERM".to_string(), "xterm-test-env".to_string()),
        ("LD_PRELOAD".to_string(), "/tmp/evil.so".to_string()),
    ])
    .await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // TERM should be forwarded (allowed)
    framed.send(Frame::Data(Bytes::from("echo TERM=$TERM\n"))).await.unwrap();
    let output =
        read_until_contains(&mut framed, "TERM=xterm-test-env", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("TERM=xterm-test-env"),
        "expected TERM to be forwarded, got: {output_str}"
    );

    // LD_PRELOAD should NOT be forwarded (disallowed)
    framed.send(Frame::Data(Bytes::from("echo LD_PRELOAD=${LD_PRELOAD:-unset}\n"))).await.unwrap();
    let output = read_until_contains(&mut framed, "LD_PRELOAD=unset", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("LD_PRELOAD=unset"),
        "expected LD_PRELOAD to be unset, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn login_shell_starts_in_home() {
    // The one test that spawns the real `$SHELL -l` (command: None).
    let (_tx, mut framed, server, _meta) = setup_session_cmd(None).await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed.send(Frame::Data(Bytes::from("pwd\n"))).await.unwrap();

    let home = std::env::var("HOME").unwrap();
    let output = read_until_contains(&mut framed, &home, Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(output_str.contains(&home), "expected CWD to be $HOME ({home}), got: {output_str}");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

/// Like setup_session but returns the agent socket path for agent forwarding tests.
async fn setup_session_with_agent_path() -> (
    mpsc::UnboundedSender<ClientConn>,
    Framed<UnixStream, FrameCodec>,
    JoinHandle<anyhow::Result<()>>,
    Arc<OnceLock<gritty::server::SessionMetadata>>,
    PathBuf,
) {
    let (client_tx, client_rx) = mpsc::unbounded_channel();
    let meta = Arc::new(OnceLock::new());
    let meta_clone = Arc::clone(&meta);
    let agent_path = unique_agent_socket_path();
    let agent_path_clone = agent_path.clone();
    let svc_path = unique_svc_socket_path();
    let handle = tokio::spawn(async move {
        gritty::server::run(
            client_rx,
            meta_clone,
            SessionConfig {
                agent_socket_path: agent_path_clone,
                svc_socket_path: svc_path,
                command: Some(FAST_SHELL.to_string()),
                ..Default::default()
            },
        )
        .await
    });

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();

    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Env { vars: vec![] }).await.unwrap();

    (client_tx, framed, handle, meta, agent_path)
}

#[tokio::test]
async fn agent_forwarding_data_roundtrip() {
    let (_tx, mut framed, server, _meta, agent_path) = setup_session_with_agent_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Client sends AgentForward to enable forwarding
    framed.send(Frame::AgentForward).await.unwrap();
    assert!(
        wait_until(|| agent_path.exists(), Duration::from_secs(2)).await,
        "agent socket should bind once -A is enabled"
    );

    // Connect to agent socket (simulating a process inside the session using SSH_AUTH_SOCK)
    let mut agent_conn = UnixStream::connect(&agent_path).await.unwrap();

    // Server should send AgentOpen
    let cid = loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::AgentOpen { channel_id }))) => break channel_id,
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected AgentOpen, got: {other:?}"),
        }
    };

    // Server should send AgentData with whatever the remote process wrote
    agent_conn.write_all(b"hello-agent").await.unwrap();

    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::AgentData { channel_id, data }))) => {
                assert_eq!(channel_id, cid);
                assert_eq!(&data[..], b"hello-agent");
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected AgentData, got: {other:?}"),
        }
    }

    // Client sends AgentData back (simulating a response from local agent)
    framed
        .send(Frame::AgentData { channel_id: cid, data: Bytes::from("agent-response") })
        .await
        .unwrap();

    // The remote agent connection should receive the data
    let mut response_buf = vec![0u8; 64];
    let n =
        timeout(Duration::from_secs(3), agent_conn.read(&mut response_buf)).await.unwrap().unwrap();
    assert_eq!(&response_buf[..n], b"agent-response");

    // Clean up
    drop(agent_conn);
    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn agent_close_on_remote_disconnect() {
    let (_tx, mut framed, server, _meta, agent_path) = setup_session_with_agent_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Enable agent forwarding
    framed.send(Frame::AgentForward).await.unwrap();
    assert!(
        wait_until(|| agent_path.exists(), Duration::from_secs(2)).await,
        "agent socket should bind once -A is enabled"
    );

    // Connect to agent socket
    let agent_conn = UnixStream::connect(&agent_path).await.unwrap();

    // Consume AgentOpen
    let cid = loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::AgentOpen { channel_id }))) => break channel_id,
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected AgentOpen, got: {other:?}"),
        }
    };

    // Drop the agent connection — server should send AgentClose
    drop(agent_conn);

    let mut got_close = false;
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::AgentClose { channel_id }))) => {
                assert_eq!(channel_id, cid);
                got_close = true;
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            _ => break,
        }
    }
    assert!(got_close, "should receive AgentClose when remote agent connection closes");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

fn connect_err_is_no_agent(err: &std::io::Error) -> bool {
    matches!(err.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound)
}

#[tokio::test]
async fn agent_socket_absent_without_forwarding() {
    let (_tx, mut framed, server, _meta, agent_path) = setup_session_with_agent_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Without AgentForward the listener is never bound, so SSH_AUTH_SOCK (which
    // is still exported) points at a path with no socket. A process connecting
    // to it -- e.g. `ssh-add -l` -- gets ECONNREFUSED/ENOENT and reports
    // "cannot connect to agent" (exit 2), rather than reaching a socket that
    // accepts and immediately closes (exit 1, which masquerades as a live
    // agent to presence-based login scripts).
    assert!(!agent_path.exists(), "agent socket must not be bound without -A");
    let err = UnixStream::connect(&agent_path).await.expect_err("connect must fail without -A");
    assert!(connect_err_is_no_agent(&err), "expected ECONNREFUSED/ENOENT, got {err:?}");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn agent_socket_toggles_with_forwarding() {
    let (client_tx, mut framed, server, _meta, agent_path) = setup_session_with_agent_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Off by default: no listener.
    assert!(!agent_path.exists(), "agent socket absent before -A");

    // Enable -A -> the listener binds and the socket becomes connectable.
    framed.send(Frame::AgentForward).await.unwrap();
    assert!(
        wait_until(|| agent_path.exists(), Duration::from_secs(2)).await,
        "agent socket should bind once -A is enabled"
    );
    UnixStream::connect(&agent_path).await.expect("connectable once -A is enabled");

    // Takeover by a client that does NOT enable -A -> listener torn down again,
    // so the detached window honestly reports "no agent".
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed2 = Framed::new(client_stream, FrameCodec);
    framed2.send(Frame::Env { vars: vec![] }).await.unwrap();

    assert!(
        wait_until(|| !agent_path.exists(), Duration::from_secs(2)).await,
        "agent socket should be torn down on takeover without -A"
    );
    let err =
        UnixStream::connect(&agent_path).await.expect_err("not connectable after -A-less takeover");
    assert!(connect_err_is_no_agent(&err), "expected ECONNREFUSED/ENOENT, got {err:?}");

    let _ = framed2.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn open_forwarding_url_roundtrip() {
    let (_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Client sends OpenForward to enable forwarding; the Pong round-trip
    // guarantees it has been processed before the URL arrives on the svc
    // socket (which is a separate stream, so ordering isn't otherwise given).
    framed.send(Frame::OpenForward).await.unwrap();
    sync_ping(&mut framed).await;

    // Connect to svc socket (simulating `gritty open` inside the session)
    let mut open_conn = UnixStream::connect(&svc_path).await.unwrap();
    open_conn.write_all(&[gritty::protocol::SvcRequest::OpenUrl.to_byte()]).await.unwrap();
    open_conn.write_all(b"https://example.com\n").await.unwrap();
    drop(open_conn);

    // Server should send OpenUrl to client
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::OpenUrl { url }))) => {
                assert_eq!(url, "https://example.com");
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected OpenUrl, got: {other:?}"),
        }
    }

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn open_forwarding_not_enabled() {
    let (_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Wait for svc socket to be bound
    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;

    // Svc socket IS always bound, but without OpenForward, URLs are silently ignored.
    let mut open_conn = UnixStream::connect(&svc_path).await.unwrap();
    open_conn.write_all(&[gritty::protocol::SvcRequest::OpenUrl.to_byte()]).await.unwrap();
    open_conn.write_all(b"https://example.com\n").await.unwrap();
    drop(open_conn);

    // Should NOT receive OpenUrl (forwarding disabled)
    match timeout(Duration::from_millis(500), framed.next()).await {
        Ok(Some(Ok(Frame::OpenUrl { .. }))) => {
            panic!("should not receive OpenUrl without OpenForward")
        }
        Ok(Some(Ok(Frame::Data(_)))) => {}
        _ => {}
    }

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

/// `gritty open` inside a *detached* session must get the same explicit
/// "not delivered" byte the forwarding-off case gets. The event used to be
/// dropped without a reply, so `open` sat out its 2s read timeout and then
/// claimed "could not confirm (server may be older)" -- and the `$BROWSER`
/// shim never printed the URL for manual opening. `copy` already replied.
#[tokio::test]
async fn open_while_detached_replies_not_delivered() {
    let (client_tx, mut framed, server, meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;
    framed.send(Frame::OpenForward).await.unwrap();

    // Detach.
    drop(framed);
    wait_detached(&meta).await;

    let mut open_conn = UnixStream::connect(&svc_path).await.unwrap();
    open_conn.write_all(&[gritty::protocol::SvcRequest::OpenUrl.to_byte()]).await.unwrap();
    open_conn.write_all(b"https://example.com\n").await.unwrap();
    let mut resp = [0xffu8; 1];
    timeout(Duration::from_secs(1), open_conn.read_exact(&mut resp))
        .await
        .expect("detached session must answer an open request promptly")
        .expect("reply byte");
    assert_eq!(resp, [0x00], "detached open must be reported as not delivered");

    client_tx.send(ClientConn::Shutdown).unwrap();
    let _ = timeout(Duration::from_secs(3), server).await;
}

/// Drive one `gritty copy` request by hand: `[Clipboard][0x01][data]`, half-close,
/// read the reply byte. Returns the reply and whether a `ClipboardSet` frame
/// reached the attached client within a second.
async fn copy_via_svc(
    svc_path: &std::path::Path,
    framed: &mut Framed<UnixStream, FrameCodec>,
    payload: &[u8],
) -> (u8, Option<usize>) {
    let mut conn = UnixStream::connect(svc_path).await.unwrap();
    conn.write_all(&[gritty::protocol::SvcRequest::Clipboard.to_byte(), 0x01]).await.unwrap();
    conn.write_all(payload).await.unwrap();
    conn.shutdown().await.unwrap();
    // The server acks only after the frame is handed to the client, and a
    // limit-sized frame doesn't fit in the socketpair buffer, so the client
    // side must be drained concurrently with waiting for the ack.
    let mut reply = [0xffu8; 1];
    let ack = async {
        timeout(Duration::from_secs(2), conn.read_exact(&mut reply))
            .await
            .expect("copy must be answered")
            .expect("reply byte");
    };
    let drain = async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            match timeout(deadline - tokio::time::Instant::now(), framed.next()).await {
                Ok(Some(Ok(Frame::ClipboardSet { data }))) => break Some(data.len()),
                Ok(Some(Ok(_))) => continue,
                _ => break None,
            }
        }
    };
    let ((), delivered) = tokio::join!(ack, drain);
    (reply[0], delivered)
}

#[tokio::test]
async fn copy_within_the_limit_is_delivered_whole() {
    let (client_tx, mut framed, server, _meta, svc_path) =
        setup_svc_session(gritty::protocol::CAP_CLIPBOARD).await;
    wait_for_shell(&mut framed).await;
    read_available_data(&mut framed, Duration::from_secs(1)).await;

    let payload = vec![b'x'; gritty::protocol::CLIPBOARD_MAX_BYTES];
    let (reply, delivered) = copy_via_svc(&svc_path, &mut framed, &payload).await;
    assert_eq!(reply, gritty::protocol::CLIPBOARD_REPLY_DELIVERED);
    assert_eq!(delivered, Some(payload.len()), "exactly the limit must go through intact");

    client_tx.send(ClientConn::Shutdown).unwrap();
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn oversize_copy_is_refused_not_truncated() {
    let (client_tx, mut framed, server, _meta, svc_path) =
        setup_svc_session(gritty::protocol::CAP_CLIPBOARD).await;
    wait_for_shell(&mut framed).await;
    read_available_data(&mut framed, Duration::from_secs(1)).await;

    // One byte over: the old server silently cut it down and acked success,
    // so a `cat big.log | gritty copy` pasted a truncated file with no hint.
    let payload = vec![b'x'; gritty::protocol::CLIPBOARD_MAX_BYTES + 1];
    let (reply, delivered) = copy_via_svc(&svc_path, &mut framed, &payload).await;
    assert_eq!(reply, gritty::protocol::CLIPBOARD_REPLY_TOO_LARGE);
    assert_eq!(delivered, None, "nothing may reach the clipboard on refusal");

    client_tx.send(ClientConn::Shutdown).unwrap();
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn ping_pong_response_is_fast() {
    let (_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let start = std::time::Instant::now();
    framed.send(Frame::Ping).await.unwrap();

    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::Pong))) => break,
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected Pong, got: {other:?}"),
        }
    }

    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(1), "Pong should arrive in <1s, took {elapsed:?}");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn multiple_pings_get_multiple_pongs() {
    let (_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Send 3 Pings rapidly
    for _ in 0..3 {
        framed.send(Frame::Ping).await.unwrap();
    }

    // Collect exactly 3 Pongs
    let mut pong_count = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while pong_count < 3 {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::Pong))) => pong_count += 1,
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected Pong #{}, got: {other:?}", pong_count + 1),
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
    }

    assert_eq!(pong_count, 3, "expected 3 Pongs for 3 Pings");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn ring_buffer_overflow_shows_truncation_marker() {
    let (client_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Generate ~2MB of output (exceeds 1MB ring buffer cap)
    let flag = unique_flag_path();
    framed
        .send(Frame::Data(Bytes::from(format!(
            "{{ sleep 0.3; dd if=/dev/zero bs=1024 count=2048 2>/dev/null | base64; echo TRUNC_DONE; touch {}; }} &\n",
            flag.display()
        ))))
        .await
        .unwrap();

    // Disconnect and wait for the job to complete
    drop(framed);
    assert!(
        wait_until(|| flag.exists(), Duration::from_secs(30)).await,
        "background job did not finish while detached"
    );

    // Reconnect
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    // The reconnect should carry a truncation marker: the client's offset (0)
    // fell out of the 1 MB history window, so some bytes are unrecoverable.
    let output = read_until_contains(&mut framed, "TRUNC_DONE", Duration::from_secs(10)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("lost while disconnected"),
        "reconnect should show truncation marker when history overflows, got first 200 chars: {}",
        output_str.chars().take(200).collect::<String>()
    );
    assert!(output_str.contains("TRUNC_DONE"), "tail of output should still be preserved");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn tail_receives_output() {
    let (client_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Connect a tail client via channel
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx.send(ClientConn::Tail(Framed::new(server_stream, FrameCodec))).unwrap();
    let mut tail = Framed::new(client_stream, FrameCodec);

    tokio::time::sleep(Duration::from_millis(200)).await;

    // Send command via active client
    framed.send(Frame::Data(Bytes::from("echo TAIL_TEST_OK\n"))).await.unwrap();

    // Tail client should see the output
    let mut output = Vec::new();
    while let Ok(Some(Ok(Frame::Data(data)))) = timeout(Duration::from_secs(3), tail.next()).await {
        output.extend_from_slice(&data);
        if String::from_utf8_lossy(&output).contains("TAIL_TEST_OK") {
            break;
        }
    }
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("TAIL_TEST_OK"),
        "tail client should receive PTY output, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn tail_does_not_detach_active_client() {
    let (client_tx, mut framed, server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Connect a tail client
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx.send(ClientConn::Tail(Framed::new(server_stream, FrameCodec))).unwrap();
    let mut _tail = Framed::new(client_stream, FrameCodec);

    tokio::time::sleep(Duration::from_millis(200)).await;

    // Active client should still be connected (no Detached frame)
    framed.send(Frame::Data(Bytes::from("echo STILL_ACTIVE\n"))).await.unwrap();
    let output = read_until_contains(&mut framed, "STILL_ACTIVE", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("STILL_ACTIVE"),
        "active client should not be detached by tail, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn tail_receives_exit_on_shell_exit() {
    let (client_tx, mut framed, _server, _meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Connect a tail client
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx.send(ClientConn::Tail(Framed::new(server_stream, FrameCodec))).unwrap();
    let mut tail = Framed::new(client_stream, FrameCodec);

    tokio::time::sleep(Duration::from_millis(200)).await;

    // Exit the shell
    framed.send(Frame::Data(Bytes::from("exit 42\n"))).await.unwrap();

    // Tail client should receive Exit frame
    let code = expect_exit_frame(&mut tail, Duration::from_secs(5)).await;
    assert_eq!(code, Some(42), "tail should receive exit code");
}

#[tokio::test]
async fn tunnel_forwarding_roundtrip() {
    let (_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Bind a TCP listener simulating the remote program waiting for OAuth callback
    let callback_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = callback_listener.local_addr().unwrap().port();
    callback_listener.set_nonblocking(true).ok();
    let callback_listener = tokio::net::TcpListener::from_std(callback_listener).unwrap();

    // Enable open forwarding
    framed.send(Frame::OpenForward).await.unwrap();
    sync_ping(&mut framed).await;

    // Send URL with redirect_uri pointing to the callback port
    let url = format!(
        "https://accounts.example.com/auth?redirect_uri=http://localhost:{port}/callback&client_id=test"
    );
    let mut open_conn = UnixStream::connect(&svc_path).await.unwrap();
    open_conn.write_all(&[gritty::protocol::SvcRequest::OpenUrl.to_byte()]).await.unwrap();
    open_conn.write_all(format!("{url}\n").as_bytes()).await.unwrap();
    drop(open_conn);

    // Should receive TunnelListen then OpenUrl
    let mut got_tunnel_listen = false;
    loop {
        match timeout(Duration::from_secs(5), framed.next()).await {
            Ok(Some(Ok(Frame::TunnelListen { port: p }))) => {
                assert_eq!(p, port);
                got_tunnel_listen = true;
            }
            Ok(Some(Ok(Frame::OpenUrl { url: u }))) => {
                assert!(u.contains("accounts.example.com"));
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected TunnelListen/OpenUrl, got: {other:?}"),
        }
    }
    assert!(got_tunnel_listen, "should have received TunnelListen before OpenUrl");

    // Send TunnelOpen with channel_id (simulating client accepted a connection)
    framed.send(Frame::TunnelOpen { channel_id: 0 }).await.unwrap();

    // Accept connection on the callback listener (simulating the remote program)
    let (mut callback_conn, _) = callback_listener.accept().await.unwrap();

    // Send data from client -> server -> callback program
    let request = b"GET /callback?code=abc123 HTTP/1.1\r\n\r\n";
    framed
        .send(Frame::TunnelData { channel_id: 0, data: Bytes::from_static(request) })
        .await
        .unwrap();

    // Read it from the callback connection
    let mut buf = vec![0u8; 4096];
    let n = timeout(Duration::from_secs(3), callback_conn.read(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf[..n], request);

    // Send response back: callback program -> server -> client
    let response = b"HTTP/1.1 200 OK\r\n\r\nSuccess";
    callback_conn.write_all(response).await.unwrap();

    // Read TunnelData back from the server
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::TunnelData { data, .. }))) => {
                assert_eq!(&data[..], response);
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected TunnelData, got: {other:?}"),
        }
    }

    // Drop the callback connection, should get TunnelClose
    drop(callback_conn);
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::TunnelClose { .. }))) => break,
            Ok(Some(Ok(Frame::Data(_) | Frame::TunnelData { .. }))) => continue,
            other => panic!("expected TunnelClose, got: {other:?}"),
        }
    }

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn tunnel_not_created_without_redirect_uri() {
    let (_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Enable open forwarding
    framed.send(Frame::OpenForward).await.unwrap();
    sync_ping(&mut framed).await;

    // Send URL without redirect_uri
    let mut open_conn = UnixStream::connect(&svc_path).await.unwrap();
    open_conn.write_all(&[gritty::protocol::SvcRequest::OpenUrl.to_byte()]).await.unwrap();
    open_conn.write_all(b"https://example.com/page\n").await.unwrap();
    drop(open_conn);

    // Should receive only OpenUrl, no TunnelListen
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::OpenUrl { url }))) => {
                assert_eq!(url, "https://example.com/page");
                break;
            }
            Ok(Some(Ok(Frame::TunnelListen { .. }))) => {
                panic!("should not receive TunnelListen without redirect_uri");
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected OpenUrl, got: {other:?}"),
        }
    }

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn tunnel_not_created_when_port_not_listening() {
    let (_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Enable open forwarding
    framed.send(Frame::OpenForward).await.unwrap();
    sync_ping(&mut framed).await;

    // Find a port that's NOT in use by binding and immediately dropping
    let temp_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unused_port = temp_listener.local_addr().unwrap().port();
    drop(temp_listener);

    // Send URL with redirect_uri pointing to the unused port
    let url = format!(
        "https://auth.example.com/authorize?redirect_uri=http://localhost:{unused_port}/callback"
    );
    let mut open_conn = UnixStream::connect(&svc_path).await.unwrap();
    open_conn.write_all(&[gritty::protocol::SvcRequest::OpenUrl.to_byte()]).await.unwrap();
    open_conn.write_all(format!("{url}\n").as_bytes()).await.unwrap();
    drop(open_conn);

    // Should receive only OpenUrl, no TunnelListen (nothing listening on the port)
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::OpenUrl { url: u }))) => {
                assert!(u.contains("auth.example.com"));
                break;
            }
            Ok(Some(Ok(Frame::TunnelListen { .. }))) => {
                panic!("should not receive TunnelListen when port is not in use");
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected OpenUrl, got: {other:?}"),
        }
    }

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

// =============================================================================
// File transfer tests
// =============================================================================

/// Helper: connect as sender, write manifest, wait for go signal, stream files.
async fn send_files(svc_path: &std::path::Path, files: &[(&str, &[u8])]) {
    let mut stream = UnixStream::connect(svc_path).await.unwrap();

    // SvcRequest discriminator
    stream.write_all(&[gritty::protocol::SvcRequest::Send.to_byte()]).await.unwrap();

    // Manifest
    let file_count = files.len() as u32;
    stream.write_all(&file_count.to_be_bytes()).await.unwrap();
    for (name, data) in files {
        let name_bytes = name.as_bytes();
        stream.write_all(&(name_bytes.len() as u16).to_be_bytes()).await.unwrap();
        stream.write_all(name_bytes).await.unwrap();
        stream.write_all(&(data.len() as u64).to_be_bytes()).await.unwrap();
        stream.write_all(&0o644u32.to_be_bytes()).await.unwrap(); // mode
    }

    // Wait for go signal
    let mut go = [0u8; 1];
    stream.read_exact(&mut go).await.unwrap();
    assert_eq!(go[0], 0x01);

    // Stream file data
    for (_name, data) in files {
        stream.write_all(data).await.unwrap();
    }
}

/// Helper: connect as receiver, read files, return Vec<(name, data)>.
async fn receive_files(svc_path: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut stream = UnixStream::connect(svc_path).await.unwrap();

    // SvcRequest discriminator
    stream.write_all(&[gritty::protocol::SvcRequest::Receive.to_byte()]).await.unwrap();

    // Dest dir (empty = cwd)
    stream.write_all(b"\n").await.unwrap();

    // Read file_count
    let mut buf4 = [0u8; 4];
    stream.read_exact(&mut buf4).await.unwrap();
    let file_count = u32::from_be_bytes(buf4);

    let mut result = Vec::new();
    loop {
        let mut buf2 = [0u8; 2];
        stream.read_exact(&mut buf2).await.unwrap();
        let name_len = u16::from_be_bytes(buf2) as usize;
        if name_len == 0 {
            break;
        }
        let mut name_buf = vec![0u8; name_len];
        stream.read_exact(&mut name_buf).await.unwrap();
        let name = String::from_utf8(name_buf).unwrap();

        let mut buf8 = [0u8; 8];
        stream.read_exact(&mut buf8).await.unwrap();
        let file_size = u64::from_be_bytes(buf8);

        let mut buf4 = [0u8; 4];
        stream.read_exact(&mut buf4).await.unwrap();
        let _mode = u32::from_be_bytes(buf4);

        let mut data = vec![0u8; file_size as usize];
        stream.read_exact(&mut data).await.unwrap();
        result.push((name, data));
    }
    assert_eq!(result.len(), file_count as usize);
    result
}

#[tokio::test]
async fn send_receive_single_file() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;

    // Wait for send socket to be bound
    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;
    assert!(svc_path.exists(), "send socket not bound");

    let file_data = b"hello world\n";

    // Spawn sender and receiver concurrently (sender first)
    let sp = svc_path.clone();
    let sender = tokio::spawn(async move {
        send_files(&sp, &[("test.txt", file_data)]).await;
    });
    // Small delay so sender arrives first
    tokio::time::sleep(Duration::from_millis(50)).await;
    let sp = svc_path.clone();
    let receiver = tokio::spawn(async move { receive_files(&sp).await });

    let (send_result, recv_result) = tokio::join!(sender, receiver);
    send_result.unwrap();
    let files = recv_result.unwrap();

    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "test.txt");
    assert_eq!(files[0].1, file_data);

    // Check for SendOffer + SendDone notification frames to the active client
    let mut got_offer = false;
    let mut got_done = false;
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::SendOffer { file_count, total_bytes }))) => {
                assert_eq!(file_count, 1);
                assert_eq!(total_bytes, file_data.len() as u64);
                got_offer = true;
            }
            Ok(Some(Ok(Frame::SendDone))) => {
                got_done = true;
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            Ok(Some(Ok(other))) => panic!("unexpected frame: {other:?}"),
            _ => break,
        }
    }
    assert!(got_offer, "did not receive SendOffer");
    assert!(got_done, "did not receive SendDone");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn send_receive_multiple_files() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;

    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;

    let files_to_send: Vec<(&str, &[u8])> = vec![
        ("a.txt", b"alpha"),
        ("b.bin", &[0u8, 1, 2, 3, 4, 5]),
        ("c.txt", b"gamma delta epsilon"),
    ];

    let sp = svc_path.clone();
    let f = files_to_send.clone();
    let sender = tokio::spawn(async move {
        send_files(&sp, &f).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let sp = svc_path.clone();
    let receiver = tokio::spawn(async move { receive_files(&sp).await });

    let (s, r) = tokio::join!(sender, receiver);
    s.unwrap();
    let received = r.unwrap();

    assert_eq!(received.len(), 3);
    assert_eq!(received[0].0, "a.txt");
    assert_eq!(received[0].1, b"alpha");
    assert_eq!(received[1].0, "b.bin");
    assert_eq!(received[1].1, &[0, 1, 2, 3, 4, 5]);
    assert_eq!(received[2].0, "c.txt");
    assert_eq!(received[2].1, b"gamma delta epsilon");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn send_receive_receiver_first() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;

    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;

    let file_data = b"receiver-first test data";

    // Spawn receiver first this time
    let sp = svc_path.clone();
    let receiver = tokio::spawn(async move { receive_files(&sp).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let sp = svc_path.clone();
    let sender = tokio::spawn(async move {
        send_files(&sp, &[("recv_first.dat", file_data)]).await;
    });

    let (r, s) = tokio::join!(receiver, sender);
    s.unwrap();
    let files = r.unwrap();

    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "recv_first.dat");
    assert_eq!(files[0].1, file_data);

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

/// Helper: write a one-file sender manifest on a raw svc-socket stream.
async fn write_sender_manifest(stream: &mut UnixStream, name: &str, size: u64) {
    stream.write_all(&[gritty::protocol::SvcRequest::Send.to_byte()]).await.unwrap();
    stream.write_all(&1u32.to_be_bytes()).await.unwrap();
    stream.write_all(&(name.len() as u16).to_be_bytes()).await.unwrap();
    stream.write_all(name.as_bytes()).await.unwrap();
    stream.write_all(&size.to_be_bytes()).await.unwrap();
    stream.write_all(&0o644u32.to_be_bytes()).await.unwrap();
}

// Regression: `gritty send` fans out one sender connection per discovered
// session, and a daemon reachable through two tunnel sockets is discovered
// twice -- so a session can see a second sender arrive while a relay is
// already streaming. That duplicate must be dropped (the sending client's
// pairing race skips a closed stream as a dead sibling), not allowed to
// abort the in-flight transfer with "superseded by new sender".
#[tokio::test]
async fn duplicate_sender_does_not_abort_active_transfer() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;

    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;
    assert!(svc_path.exists(), "send socket not bound");

    // Receiver first -- the order that failed in the field.
    let sp = svc_path.clone();
    let receiver = tokio::spawn(async move { receive_files(&sp).await });
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Sender #1 pairs and streams the first half, then stalls.
    let file_data: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    let mut s1 = UnixStream::connect(&svc_path).await.unwrap();
    write_sender_manifest(&mut s1, "big.bin", file_data.len() as u64).await;
    let mut go = [0u8; 1];
    s1.read_exact(&mut go).await.unwrap();
    assert_eq!(go[0], 0x01);
    let half = file_data.len() / 2;
    s1.write_all(&file_data[..half]).await.unwrap();

    // The duplicate sender arrives mid-relay.
    let mut s2 = UnixStream::connect(&svc_path).await.unwrap();
    write_sender_manifest(&mut s2, "dup.bin", 3).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The paired transfer must still complete.
    s1.write_all(&file_data[half..]).await.unwrap();
    let files = receiver.await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "big.bin");
    assert_eq!(files[0].1, file_data);

    // The duplicate is told the session is busy, then its stream is closed --
    // never a go byte, so it can't start streaming into a live relay.
    let mut tail = Vec::new();
    timeout(Duration::from_secs(3), s2.read_to_end(&mut tail))
        .await
        .expect("timed out waiting for the duplicate sender to be closed")
        .expect("read error on duplicate sender stream");
    assert_eq!(tail, [gritty::protocol::TRANSFER_GO_BUSY], "busy byte, then EOF");

    // The active client sees a clean SendOffer + SendDone, never a cancel.
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::SendCancel { reason }))) => {
                panic!("transfer was cancelled: {reason}");
            }
            Ok(Some(Ok(Frame::SendDone))) => break,
            Ok(Some(Ok(Frame::SendOffer { .. }))) | Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected SendDone, got: {other:?}"),
        }
    }

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn send_cancel_on_sender_disconnect() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;

    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;

    // Connect sender with a 1MB file but disconnect before sending data
    let sp = svc_path.clone();
    let sender = tokio::spawn(async move {
        let mut stream = UnixStream::connect(&sp).await.unwrap();
        stream.write_all(&[gritty::protocol::SvcRequest::Send.to_byte()]).await.unwrap();
        // 1 file, 1MB
        stream.write_all(&1u32.to_be_bytes()).await.unwrap();
        let name = b"big.bin";
        stream.write_all(&(name.len() as u16).to_be_bytes()).await.unwrap();
        stream.write_all(name).await.unwrap();
        stream.write_all(&(1024u64 * 1024).to_be_bytes()).await.unwrap();
        stream.write_all(&0o644u32.to_be_bytes()).await.unwrap(); // mode

        // Wait for go signal
        let mut go = [0u8; 1];
        stream.read_exact(&mut go).await.unwrap();
        // Drop stream without sending file data
        drop(stream);
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let sp = svc_path.clone();
    let receiver = tokio::spawn(async move {
        let mut stream = UnixStream::connect(&sp).await.unwrap();
        stream.write_all(&[gritty::protocol::SvcRequest::Receive.to_byte()]).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        // Try to read -- should fail when sender disconnects
        let mut buf4 = [0u8; 4];
        let _ = stream.read_exact(&mut buf4).await;
    });

    let _ = tokio::join!(sender, receiver);

    // Should get SendCancel notification
    let mut got_cancel = false;
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::SendCancel { reason }))) => {
                assert!(reason.contains("sender disconnected"), "got: {reason}");
                got_cancel = true;
                break;
            }
            Ok(Some(Ok(Frame::SendOffer { .. }))) => continue,
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            _ => break,
        }
    }
    assert!(got_cancel, "did not receive SendCancel");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn send_nested_path_preserved() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;

    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;

    // Nested relative path (as from `send -r`) must pass through unchanged.
    let file_data = b"nested";

    let sp = svc_path.clone();
    let sender = tokio::spawn(async move {
        let mut stream = UnixStream::connect(&sp).await.unwrap();
        stream.write_all(&[gritty::protocol::SvcRequest::Send.to_byte()]).await.unwrap();
        stream.write_all(&1u32.to_be_bytes()).await.unwrap();
        let name = b"dir/sub/file.txt";
        stream.write_all(&(name.len() as u16).to_be_bytes()).await.unwrap();
        stream.write_all(name).await.unwrap();
        stream.write_all(&(file_data.len() as u64).to_be_bytes()).await.unwrap();
        stream.write_all(&0o644u32.to_be_bytes()).await.unwrap(); // mode
        let mut go = [0u8; 1];
        stream.read_exact(&mut go).await.unwrap();
        stream.write_all(file_data).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let sp = svc_path.clone();
    let receiver = tokio::spawn(async move { receive_files(&sp).await });

    let (s, r) = tokio::join!(sender, receiver);
    s.unwrap();
    let files = r.unwrap();

    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "dir/sub/file.txt");
    assert_eq!(files[0].1, b"nested");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

async fn go_byte(stream: &mut UnixStream) -> u8 {
    let mut go = [0xffu8; 1];
    timeout(Duration::from_secs(2), stream.read_exact(&mut go))
        .await
        .expect("server must answer the waiting sender")
        .expect("go byte, not EOF");
    go[0]
}

#[tokio::test]
async fn displaced_sender_is_told_it_was_superseded() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;

    let mut first = UnixStream::connect(&svc_path).await.unwrap();
    write_sender_manifest(&mut first, "first.txt", 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut second = UnixStream::connect(&svc_path).await.unwrap();
    write_sender_manifest(&mut second, "second.txt", 1).await;

    // Before this byte existed the first sender just saw EOF and reported
    // "no receiver connected", which read as if the receiver were at fault.
    assert_eq!(go_byte(&mut first).await, gritty::protocol::TRANSFER_GO_SUPERSEDED);

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn send_traversal_path_rejected() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;

    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;

    // A traversal path is rejected: the server drops the sender stream, so the
    // sender's wait-for-go read sees EOF.
    let mut stream = UnixStream::connect(&svc_path).await.unwrap();
    stream.write_all(&[gritty::protocol::SvcRequest::Send.to_byte()]).await.unwrap();
    stream.write_all(&1u32.to_be_bytes()).await.unwrap();
    let name = b"../../etc/passwd";
    stream.write_all(&(name.len() as u16).to_be_bytes()).await.unwrap();
    stream.write_all(name).await.unwrap();
    stream.write_all(&9u64.to_be_bytes()).await.unwrap();
    stream.write_all(&0o644u32.to_be_bytes()).await.unwrap();
    let mut go = [0u8; 1];
    // Server drops the stream with unread bytes (size/mode) still buffered, so
    // read() may yield either EOF or ECONNRESET — both mean rejection.
    let res = timeout(Duration::from_secs(3), stream.read(&mut go)).await.unwrap();
    match res {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected EOF/reset after rejected manifest, got {other:?}"),
    }

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn stale_receiver_does_not_poison_next_transfer() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;

    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;
    assert!(svc_path.exists(), "svc socket not bound");

    // Step 1: Connect a receiver and immediately drop it.
    // This simulates the local side's auto-detect connecting to multiple sessions
    // and dropping the unpaired ones after select_first_ready picks a different session.
    {
        let mut stream = UnixStream::connect(&svc_path).await.unwrap();
        stream.write_all(&[gritty::protocol::SvcRequest::Receive.to_byte()]).await.unwrap();
        stream.write_all(b"/tmp\n").await.unwrap();
        // Drop stream -- server enters WaitingForSender with a dead receiver
    }

    // Give server time to process ReceiverArrived
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Step 2: Now do a real transfer. The sender arrives and should NOT pair
    // with the stale dead receiver. Instead it should wait, then pair with the
    // real receiver that arrives next.
    let file_data = b"stale test data\n";
    let sp = svc_path.clone();
    let sender = tokio::spawn(async move {
        send_files(&sp, &[("stale_test.txt", file_data)]).await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let sp = svc_path.clone();
    let receiver = tokio::spawn(async move { receive_files(&sp).await });

    let (send_result, recv_result) = tokio::join!(sender, receiver);
    send_result.unwrap();
    let files = recv_result.unwrap();

    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "stale_test.txt");
    assert_eq!(files[0].1, file_data);

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn stale_sender_does_not_poison_next_transfer() {
    let (_client_tx, mut framed, server, _meta, svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;

    wait_until(|| svc_path.exists(), Duration::from_secs(5)).await;
    assert!(svc_path.exists(), "svc socket not bound");

    // Step 1: Connect a sender with manifest and immediately drop it.
    {
        let mut stream = UnixStream::connect(&svc_path).await.unwrap();
        stream.write_all(&[gritty::protocol::SvcRequest::Send.to_byte()]).await.unwrap();
        // Manifest: 1 file, "ghost.txt", 100 bytes
        stream.write_all(&1u32.to_be_bytes()).await.unwrap();
        let name = b"ghost.txt";
        stream.write_all(&(name.len() as u16).to_be_bytes()).await.unwrap();
        stream.write_all(name).await.unwrap();
        stream.write_all(&100u64.to_be_bytes()).await.unwrap();
        stream.write_all(&0o644u32.to_be_bytes()).await.unwrap(); // mode
        // Drop stream -- server enters WaitingForReceiver with a dead sender
    }

    // Give server time to process SenderArrived
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Step 2: Real transfer should succeed despite stale sender state.
    let file_data = b"real data\n";
    let sp = svc_path.clone();
    let sender = tokio::spawn(async move {
        send_files(&sp, &[("real.txt", file_data)]).await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let sp = svc_path.clone();
    let receiver = tokio::spawn(async move { receive_files(&sp).await });

    let (send_result, recv_result) = tokio::join!(sender, receiver);
    send_result.unwrap();
    let files = recv_result.unwrap();

    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "real.txt");
    assert_eq!(files[0].1, file_data);

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

// ---------------------------------------------------------------------------
// Port forwarding tests
// ---------------------------------------------------------------------------

/// Pick an ephemeral port that is currently free.
fn find_free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Helper: send a PortForwardRequest frame and wait for PortForwardReady.
/// Returns the forward_id on success, panics on PortForwardStop.
async fn send_port_forward_request(
    framed: &mut Framed<UnixStream, FrameCodec>,
    forward_id: u32,
    direction: u8,
    listen_port: u16,
    target_port: u16,
) {
    framed
        .send(Frame::PortForwardRequest { forward_id, direction, listen_port, target_port })
        .await
        .unwrap();
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::PortForwardReady { forward_id: fid }))) => {
                assert_eq!(fid, forward_id);
                return;
            }
            Ok(Some(Ok(Frame::PortForwardStop { forward_id: fid }))) => {
                panic!("port forward request {fid} rejected by server");
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected PortForwardReady, got: {other:?}"),
        }
    }
}

#[tokio::test]
async fn local_forward_data_roundtrip() {
    let (_tx, mut framed, server, _meta, _svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let listen_port = find_free_port();
    let target_port = listen_port;
    let forward_id = 100;

    // Request local-forward (direction=0): server binds TCP on listen_port
    send_port_forward_request(&mut framed, forward_id, 0, listen_port, target_port).await;

    // Connect to the forwarded port (server side TCP listener)
    let mut tcp_stream = tokio::net::TcpStream::connect(("127.0.0.1", listen_port)).await.unwrap();

    // Server should send PortForwardOpen to client
    let (open_fwd_id, open_ch_id, open_target) = loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::PortForwardOpen { forward_id, channel_id, target_port: tp }))) => {
                break (forward_id, channel_id, tp);
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected PortForwardOpen, got: {other:?}"),
        }
    };
    assert_eq!(open_fwd_id, forward_id);
    assert_eq!(open_target, target_port);

    // Send data from client -> server via PortForwardData
    let payload = b"hello from client";
    framed
        .send(Frame::PortForwardData { channel_id: open_ch_id, data: Bytes::from_static(payload) })
        .await
        .unwrap();

    // TCP stream should receive the data
    let mut buf = vec![0u8; 64];
    let n = timeout(Duration::from_secs(3), tcp_stream.read(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf[..n], payload);

    // Send data from TCP -> server -> client via PortForwardData
    let reply = b"reply from tcp";
    tcp_stream.write_all(reply).await.unwrap();

    // Client should receive PortForwardData
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::PortForwardData { channel_id, data }))) => {
                assert_eq!(channel_id, open_ch_id);
                assert_eq!(&data[..], reply);
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected PortForwardData, got: {other:?}"),
        }
    }

    // Close the TCP connection -> server should send PortForwardClose
    drop(tcp_stream);
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::PortForwardClose { channel_id }))) => {
                assert_eq!(channel_id, open_ch_id);
                break;
            }
            Ok(Some(Ok(Frame::Data(_) | Frame::PortForwardData { .. }))) => continue,
            other => panic!("expected PortForwardClose, got: {other:?}"),
        }
    }

    // Send PortForwardStop to tear down the forward
    framed.send(Frame::PortForwardStop { forward_id }).await.unwrap();

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn remote_forward_data_roundtrip() {
    let (_tx, mut framed, server, _meta, _svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Bind echo server first to eliminate TOCTOU
    let echo_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = echo_listener.local_addr().unwrap().port();
    let listen_port = find_free_port();
    let echo_handle = tokio::spawn(async move {
        if let Ok((mut stream, _)) = echo_listener.accept().await {
            let mut buf = vec![0u8; 1024];
            loop {
                let n = match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                if stream.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    });

    let forward_id = 200;

    // Request remote-forward (direction=1): server registers forward_id
    send_port_forward_request(&mut framed, forward_id, 1, listen_port, target_port).await;

    // Simulate client accepting a TCP connection: send PortForwardOpen
    let channel_id = 42u32;
    framed.send(Frame::PortForwardOpen { forward_id, channel_id, target_port }).await.unwrap();

    // Server connects inline on PortForwardOpen, so the channel is
    // registered before the next frame -- no sleep needed.
    let payload = b"echo test data";
    framed
        .send(Frame::PortForwardData { channel_id, data: Bytes::from_static(payload) })
        .await
        .unwrap();

    // Should receive echoed data back via PortForwardData
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::PortForwardData { channel_id: ch, data }))) => {
                assert_eq!(ch, channel_id);
                assert_eq!(&data[..], payload);
                break;
            }
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected PortForwardData echo, got: {other:?}"),
        }
    }

    // Send PortForwardClose -> server should clean up
    framed.send(Frame::PortForwardClose { channel_id }).await.unwrap();

    // Tear down the forward
    framed.send(Frame::PortForwardStop { forward_id }).await.unwrap();

    echo_handle.abort();
    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

/// Regression for the rf slowness bug: PortForwardOpen used to spawn the
/// loopback connect in a task, and the biased select would read the next
/// frame (the browser's request as PortForwardData) before that task ran --
/// so the request was dropped because the channel wasn't registered yet.
/// A real browser sends its GET immediately after connect, so this race is
/// the common case, not the exception. The sibling test above still carries
/// a 200ms sleep; this one deliberately does not.
#[tokio::test]
async fn remote_forward_open_then_immediate_data() {
    let (_tx, mut framed, server, _meta, _svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    let target_handle = tokio::spawn(async move {
        let (mut stream, _) = target.accept().await.unwrap();
        let mut buf = [0u8; 64];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stream.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let forward_id = 201;
    send_port_forward_request(&mut framed, forward_id, 1, find_free_port(), target_port).await;

    // Open + Data back-to-back, no sleep: this is what the client relay
    // actually produces when a browser connects and immediately writes.
    let channel_id = 7u32;
    framed.send(Frame::PortForwardOpen { forward_id, channel_id, target_port }).await.unwrap();
    framed
        .send(Frame::PortForwardData { channel_id, data: Bytes::from_static(b"hello") })
        .await
        .unwrap();

    let mut got = Vec::new();
    while got.len() < 5 {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::PortForwardData { data, .. }))) => got.extend_from_slice(&data),
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            Ok(Some(Ok(Frame::PortForwardClose { .. }))) => {
                panic!("channel closed without echoing -- initial data was dropped")
            }
            Err(_) => panic!("initial PortForwardData was dropped (no echo within 3s)"),
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(&got, b"hello");

    framed.send(Frame::PortForwardClose { channel_id }).await.unwrap();
    framed.send(Frame::PortForwardStop { forward_id }).await.unwrap();
    target_handle.abort();
    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn port_forward_stop_teardown() {
    let (_tx, mut framed, server, _meta, _svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let listen_port = find_free_port();
    let forward_id = 300;

    // Request local-forward
    send_port_forward_request(&mut framed, forward_id, 0, listen_port, listen_port).await;

    // Send PortForwardStop immediately (simulates teardown)
    framed.send(Frame::PortForwardStop { forward_id }).await.unwrap();

    // Port should be released -- poll until we can bind it again
    assert!(
        wait_until(
            || std::net::TcpListener::bind(("127.0.0.1", listen_port)).is_ok(),
            Duration::from_secs(3)
        )
        .await,
        "port {listen_port} not released after teardown"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn port_forward_client_disconnect_cleanup() {
    let (client_tx, mut framed, server, _meta, _svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let listen_port = find_free_port();
    let forward_id = 400;

    // Request local-forward
    send_port_forward_request(&mut framed, forward_id, 0, listen_port, listen_port).await;

    // Connect a TCP client to verify the forward is active
    let tcp_conn = tokio::net::TcpStream::connect(("127.0.0.1", listen_port)).await.unwrap();
    drop(tcp_conn);

    // Simulate client disconnect by dropping the framed connection
    // and handing off a new client
    let (server_stream2, client_stream2) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream2, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed2 = Framed::new(client_stream2, FrameCodec);

    // Old client should get Detached
    loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::Detached))) => break,
            Ok(Some(Ok(
                Frame::Data(_) | Frame::PortForwardOpen { .. } | Frame::PortForwardClose { .. },
            ))) => continue,
            other => panic!("expected Detached on old client, got: {other:?}"),
        }
    }
    drop(framed);

    // New client should be able to set up a fresh session
    framed2.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    // Port forward is torn down on client disconnect (pf.teardown());
    // poll until the port is released.
    assert!(
        wait_until(
            || std::net::TcpListener::bind(("127.0.0.1", listen_port)).is_ok(),
            Duration::from_secs(3)
        )
        .await,
        "port {listen_port} not released after client disconnect"
    );

    let _ = framed2.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn local_forward_multiple_concurrent_connections() {
    let (_tx, mut framed, server, _meta, _svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let listen_port = find_free_port();
    let forward_id = 500;

    // Request local-forward
    send_port_forward_request(&mut framed, forward_id, 0, listen_port, listen_port).await;

    // Open 3 concurrent TCP connections
    let mut tcp1 = tokio::net::TcpStream::connect(("127.0.0.1", listen_port)).await.unwrap();
    let mut tcp2 = tokio::net::TcpStream::connect(("127.0.0.1", listen_port)).await.unwrap();
    let mut tcp3 = tokio::net::TcpStream::connect(("127.0.0.1", listen_port)).await.unwrap();

    // Collect the 3 PortForwardOpen frames (order may vary)
    let mut channel_ids = Vec::new();
    for _ in 0..3 {
        loop {
            match timeout(Duration::from_secs(3), framed.next()).await {
                Ok(Some(Ok(Frame::PortForwardOpen { channel_id, .. }))) => {
                    channel_ids.push(channel_id);
                    break;
                }
                Ok(Some(Ok(Frame::Data(_)))) => continue,
                other => panic!("expected PortForwardOpen, got: {other:?}"),
            }
        }
    }
    assert_eq!(channel_ids.len(), 3);
    // All channel IDs should be unique
    let unique: std::collections::HashSet<u32> = channel_ids.iter().copied().collect();
    assert_eq!(unique.len(), 3, "channel IDs not unique: {channel_ids:?}");

    // Send distinct data on each channel and verify it arrives on the right TCP stream
    for (i, ch_id) in channel_ids.iter().enumerate() {
        let msg = format!("msg-{i}");
        framed
            .send(Frame::PortForwardData { channel_id: *ch_id, data: Bytes::from(msg.clone()) })
            .await
            .unwrap();
    }

    // Read from each TCP stream -- we need to figure out which channel_id maps to which stream.
    // Read one message from each, verify they're all distinct.
    let mut received = std::collections::HashSet::new();
    for tcp in [&mut tcp1, &mut tcp2, &mut tcp3] {
        let mut buf = vec![0u8; 64];
        let n = timeout(Duration::from_secs(3), tcp.read(&mut buf)).await.unwrap().unwrap();
        let msg = String::from_utf8_lossy(&buf[..n]).to_string();
        received.insert(msg);
    }
    assert_eq!(received.len(), 3, "expected 3 distinct messages, got: {received:?}");

    // Send data back from each TCP stream and verify PortForwardData frames arrive
    for (i, tcp) in [&mut tcp1, &mut tcp2, &mut tcp3].iter_mut().enumerate() {
        let reply = format!("reply-{i}");
        tcp.write_all(reply.as_bytes()).await.unwrap();
    }

    let mut replies = std::collections::HashSet::new();
    for _ in 0..3 {
        loop {
            match timeout(Duration::from_secs(3), framed.next()).await {
                Ok(Some(Ok(Frame::PortForwardData { data, .. }))) => {
                    replies.insert(String::from_utf8_lossy(&data).to_string());
                    break;
                }
                Ok(Some(Ok(Frame::Data(_)))) => continue,
                other => panic!("expected PortForwardData, got: {other:?}"),
            }
        }
    }
    assert_eq!(replies.len(), 3, "expected 3 distinct replies, got: {replies:?}");

    // Close all TCP connections -- should get 3 PortForwardClose
    drop(tcp1);
    drop(tcp2);
    drop(tcp3);
    let mut close_count = 0;
    while close_count < 3 {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::PortForwardClose { .. }))) => close_count += 1,
            Ok(Some(Ok(Frame::Data(_) | Frame::PortForwardData { .. }))) => continue,
            other => panic!("expected PortForwardClose ({close_count}/3), got: {other:?}"),
        }
    }

    framed.send(Frame::PortForwardStop { forward_id }).await.unwrap();

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn local_forward_different_listen_and_target_ports() {
    let (_tx, mut framed, server, _meta, _svc_path) = setup_session_with_svc_path().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    let listen_port = find_free_port();
    let mut target_port = find_free_port();
    if target_port == listen_port {
        target_port = find_free_port();
    }
    let forward_id = 600;

    // Request local-forward with different listen and target ports
    send_port_forward_request(&mut framed, forward_id, 0, listen_port, target_port).await;

    // Connect to the listen port
    let _tcp = tokio::net::TcpStream::connect(("127.0.0.1", listen_port)).await.unwrap();

    // PortForwardOpen should carry target_port, not listen_port
    let open_target = loop {
        match timeout(Duration::from_secs(3), framed.next()).await {
            Ok(Some(Ok(Frame::PortForwardOpen { target_port: tp, .. }))) => break tp,
            Ok(Some(Ok(Frame::Data(_)))) => continue,
            other => panic!("expected PortForwardOpen, got: {other:?}"),
        }
    };
    assert_eq!(
        open_target, target_port,
        "PortForwardOpen should carry target_port, not listen_port"
    );
    assert_ne!(open_target, listen_port);

    framed.send(Frame::PortForwardStop { forward_id }).await.unwrap();

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn fresh_connect_shows_divider_on_main_screen() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Run a command so there is scrollback context to fence off; wait for its
    // output so it is in history before we disconnect.
    framed.send(Frame::Data(Bytes::from("echo MAIN_SCREEN_TEST\n"))).await.unwrap();
    read_until_contains(&mut framed, "MAIN_SCREEN_TEST", Duration::from_secs(5)).await;

    // Disconnect
    drop(framed);
    wait_detached(&meta).await;

    // Reconnect as a FRESH viewer (explicit `connect`, attach_token == 0). A
    // fresh viewer has no stream position, so it gets scrollback context under
    // a divider rather than an incremental resume.
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: true,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    let output = read_until_contains(&mut framed, RECONNECT_DIVIDER, Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains(RECONNECT_DIVIDER),
        "fresh connect on main screen should show a divider, got: {output_str}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn reconnect_resumes_incrementally_from_offset() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    // Consume the shell banner / first prompt.
    settle(&mut framed).await;

    // Produce and render a line.
    framed.send(Frame::Data(Bytes::from("echo BEFORE_DISCONNECT\n"))).await.unwrap();
    let seen = read_until_contains(&mut framed, "BEFORE_DISCONNECT", Duration::from_secs(5)).await;
    assert!(
        String::from_utf8_lossy(&seen).contains("BEFORE_DISCONNECT"),
        "should have rendered the pre-disconnect line"
    );

    // Drain anything still trickling (a loaded runner can emit the
    // post-command prompt redraw well after the line itself), then take the
    // server's own authoritative stream offset as "what we have rendered".
    // Counting bytes from time-boxed reads is racy; `History::total()` is
    // exact, so resuming from it replays nothing regardless of redraw timing.
    read_available_data(&mut framed, Duration::from_millis(300)).await;
    let rendered = server_stream_offset(&mut framed).await;

    // Disconnect.
    drop(framed);
    wait_detached(&meta).await;

    // Reconnect as an auto-reconnect (is_fresh: false) carrying our rendered
    // offset. The server should resume the stream, not re-dump what we saw.
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 80,
            rows: 24,
            rendered_offset: rendered,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);

    // The first frame after handoff is Resume, carrying our offset back.
    match timeout(Duration::from_secs(2), framed.next()).await {
        Ok(Some(Ok(Frame::Resume { offset }))) => {
            assert_eq!(offset, rendered, "clean resume should echo our offset");
        }
        other => panic!("expected Resume frame first, got {other:?}"),
    }

    // A clean resume of a quiet session replays nothing -- no divider, no
    // re-dump of BEFORE_DISCONNECT.
    let replayed = read_available_data(&mut framed, Duration::from_millis(500)).await;
    let replayed_str = String::from_utf8_lossy(&replayed);
    assert!(
        !replayed_str.contains("BEFORE_DISCONNECT"),
        "clean resume must not re-dump already-rendered output, got: {replayed_str:?}"
    );
    assert!(
        !replayed_str.contains(RECONNECT_DIVIDER),
        "clean resume must not emit a divider, got: {replayed_str:?}"
    );

    // The resumed session is live: new output flows normally.
    framed.send(Frame::Data(Bytes::from("echo AFTER_RESUME\n"))).await.unwrap();
    let after = read_until_contains(&mut framed, "AFTER_RESUME", Duration::from_secs(5)).await;
    assert!(
        String::from_utf8_lossy(&after).contains("AFTER_RESUME"),
        "resumed session should carry new output, got: {}",
        String::from_utf8_lossy(&after)
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

/// Terminal capability queries (DA1, XTVERSION, DECRQM -- the burst neovim
/// and other TUIs send at startup) are answered by the terminal. Replaying
/// them makes the terminal answer again, and with the original asker gone
/// the answers land in the shell prompt as garbage. A fresh viewer's
/// scrollback replay must not contain them, while the live relay must pass
/// them through untouched (the asker is waiting for its answer).
#[tokio::test]
async fn fresh_reconnect_strips_terminal_queries_from_scrollback() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    framed
        .send(Frame::Data(Bytes::from(
            "printf '\\033[>q\\033[c\\033[?2026$p\\033[c'; echo QUERY_\"DO\"NE\n",
        )))
        .await
        .unwrap();
    let live = read_until_contains(&mut framed, "QUERY_DONE", Duration::from_secs(5)).await;
    assert!(
        contains_bytes(&live, b"\x1b[c"),
        "live relay must pass queries through, got: {:?}",
        String::from_utf8_lossy(&live)
    );

    drop(framed);
    wait_detached(&meta).await;

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 80,
            rows: 24,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: true,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);

    let replayed = read_until_contains(&mut framed, "QUERY_DONE", Duration::from_secs(5)).await;
    assert_no_queries(&replayed);
    let replayed_str = String::from_utf8_lossy(&replayed);
    assert!(replayed_str.contains("QUERY_DONE"), "scrollback should replay, got: {replayed_str:?}");
    assert!(replayed_str.contains(RECONNECT_DIVIDER), "divider expected, got: {replayed_str:?}");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

/// Same for an auto-reconnect whose offset predates the query burst: the
/// history tail is replayed with the queries scrubbed. Scrubbing changes the
/// byte count, so the tail goes out as `Notice` (uncounted) and the `Resume`
/// jumps the client straight to the server's current offset.
#[tokio::test]
async fn clean_reconnect_strips_terminal_queries_from_history() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;
    read_available_data(&mut framed, Duration::from_millis(300)).await;
    let before_burst = server_stream_offset(&mut framed).await;

    framed
        .send(Frame::Data(Bytes::from(
            "printf '\\033[>q\\033[c\\033[?2026$p\\033[c'; echo QUERY_\"DO\"NE\n",
        )))
        .await
        .unwrap();
    read_until_contains(&mut framed, "QUERY_DONE", Duration::from_secs(5)).await;
    read_available_data(&mut framed, Duration::from_millis(300)).await;
    let total = server_stream_offset(&mut framed).await;

    drop(framed);
    wait_detached(&meta).await;

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 80,
            rows: 24,
            rendered_offset: before_burst,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);

    match timeout(Duration::from_secs(2), framed.next()).await {
        Ok(Some(Ok(Frame::Resume { offset }))) => {
            assert_eq!(offset, total, "resume should land the client at the server's offset");
        }
        other => panic!("expected Resume frame first, got {other:?}"),
    }
    let mut replayed = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !contains_bytes(&replayed, b"QUERY_DONE") {
        let now = tokio::time::Instant::now();
        assert!(
            now < deadline,
            "replay never arrived, got: {:?}",
            String::from_utf8_lossy(&replayed)
        );
        match timeout(deadline - now, framed.next()).await {
            Ok(Some(Ok(Frame::Notice(data)))) => replayed.extend_from_slice(&data),
            Ok(Some(Ok(Frame::Data(data)))) => {
                panic!(
                    "scrubbed replay must be Notice, not Data: {:?}",
                    String::from_utf8_lossy(&data)
                )
            }
            Ok(Some(Ok(_))) => {}
            other => panic!("stream ended: {other:?}"),
        }
    }
    assert_no_queries(&replayed);
    assert!(
        !contains_bytes(&replayed, b"READY:"),
        "replay must start at the client's offset, got: {:?}",
        String::from_utf8_lossy(&replayed)
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn assert_no_queries(replayed: &[u8]) {
    for query in [b"\x1b[>q".as_slice(), b"\x1b[c", b"\x1b[?2026$p"] {
        assert!(
            !contains_bytes(replayed, query),
            "replay must not contain {:?}, got: {:?}",
            String::from_utf8_lossy(query),
            String::from_utf8_lossy(replayed)
        );
    }
}

/// A `line_dirty` auto-reconnect (the client painted a reconnect status line,
/// so its cursor parked at column 0 of the current line) must restore the
/// cursor's column and SGR state WITHOUT clearing or repainting the line --
/// the line is still intact on the client's screen, and a raw-transcript
/// repaint corrupts shell prompt lines (their editing sequences only make
/// sense against the cells present when first played).
#[tokio::test]
async fn reconnect_line_dirty_restores_cursor_without_repaint() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Leave a partial line (a prompt-like tail without newline) on screen.
    framed.send(Frame::Data(Bytes::from("printf 'PROMPT> '\n"))).await.unwrap();
    let seen = read_until_contains(&mut framed, "PROMPT> ", Duration::from_secs(5)).await;
    assert!(
        String::from_utf8_lossy(&seen).contains("PROMPT> "),
        "should have rendered the partial line"
    );

    // Drain stragglers, then resume from the server's exact offset.
    read_available_data(&mut framed, Duration::from_millis(300)).await;
    let rendered = server_stream_offset(&mut framed).await;

    drop(framed);
    wait_detached(&meta).await;

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 80,
            rows: 24,
            rendered_offset: rendered,
            line_dirty: true,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);

    match timeout(Duration::from_secs(2), framed.next()).await {
        Ok(Some(Ok(Frame::Resume { offset }))) => {
            assert_eq!(offset, rendered, "clean resume should echo our offset");
        }
        other => panic!("expected Resume frame first, got {other:?}"),
    }

    // Resume is followed by the terminal-mode sync Notice, then the
    // cursor-restore Notice.
    let mut next_notice_fn = async || match timeout(Duration::from_secs(2), framed.next()).await {
        Ok(Some(Ok(Frame::Notice(bytes)))) => bytes,
        other => panic!("expected a Notice after Resume, got {other:?}"),
    };
    let mode_sync = next_notice_fn().await;
    assert_eq!(final_mode_state(&mode_sync, 1003), Some(false), "got {mode_sync:?}");
    let restore = next_notice_fn().await;
    let restore_str = String::from_utf8_lossy(&restore).into_owned();
    assert!(
        !restore_str.contains("\x1b[K"),
        "restore must not clear the line, got {restore_str:?}"
    );
    assert!(
        !restore_str.contains("PROMPT>"),
        "restore must not repaint line content, got {restore_str:?}"
    );
    assert!(
        restore_str.starts_with('\r') || restore_str.starts_with("\x1b["),
        "restore should be a cursor move, got {restore_str:?}"
    );
    assert!(
        restore_str.contains("\x1b[0m"),
        "restore should re-establish SGR state from a clean reset, got {restore_str:?}"
    );

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn reconnect_sends_ctrl_l_on_alternate_screen() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Enter alternate screen mode by having the shell emit the sequence as output
    // (what vim/htop would do). printf writes to stdout, the PTY carries it back
    // to the server which scans it; seeing it relayed proves it was scanned.
    framed.send(Frame::Data(Bytes::from("printf '\\033[?1049h'\n"))).await.unwrap();
    read_until_contains(&mut framed, "\x1b[?1049h", Duration::from_secs(5)).await;

    // Disconnect
    drop(framed);
    wait_detached(&meta).await;

    // Reconnect
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    let output = read_available_data(&mut framed, Duration::from_millis(500)).await;
    let output_str = String::from_utf8_lossy(&output);
    // Should NOT contain the separator
    assert!(
        !output_str.contains(RECONNECT_DIVIDER),
        "alternate screen reconnect should not show separator, got: {output_str}"
    );

    // Leave alt screen and exit cleanly
    framed.send(Frame::Data(Bytes::from("printf '\\033[?1049l'\n"))).await.unwrap();
    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

/// Whether `output` leaves private mode `mode` set, reset, or untouched.
fn final_mode_state(output: &[u8], mode: u16) -> Option<bool> {
    use gritty::term_modes::{ModeEvent, PrivateModeScanner};
    let mut state = None;
    PrivateModeScanner::new().scan(output, |event| {
        if let ModeEvent::Changed { mode: changed, is_set } = event
            && changed == mode
        {
            state = Some(is_set);
        }
    });
    state
}

#[tokio::test]
async fn reconnect_syncs_terminal_modes_the_replay_does_not_carry() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // A "TUI" on the alt screen turns on all-motion mouse reporting. The alt
    // screen reconnect replays no history, so only the mode sync can tell the
    // next client's terminal about it.
    framed.send(Frame::Data(Bytes::from("printf '\\033[?1049h\\033[?1003h'\n"))).await.unwrap();
    read_until_contains(&mut framed, "\x1b[?1003h", Duration::from_secs(5)).await;
    drop(framed);
    wait_detached(&meta).await;

    let attach_fn = || {
        let (server_stream, client_stream) = UnixStream::pair().unwrap();
        client_tx
            .send(ClientConn::Active {
                framed: Framed::new(server_stream, FrameCodec),
                client_name: String::new(),
                capabilities: 0,
                cols: 80,
                rows: 24,
                rendered_offset: 0,
                line_dirty: false,
                is_fresh: true,
            })
            .unwrap();
        Framed::new(client_stream, FrameCodec)
    };

    let mut framed = attach_fn();
    let output = read_available_data(&mut framed, Duration::from_millis(500)).await;
    assert_eq!(
        final_mode_state(&output, 1003),
        Some(true),
        "a client attaching to a mouse-enabled TUI must get mouse reporting, got: {:?}",
        String::from_utf8_lossy(&output)
    );

    // The TUI turns the mouse off again. A terminal that still has it on (a
    // client that missed those bytes) must be told to turn it off.
    framed.send(Frame::Data(Bytes::from("printf '\\033[?1003l'\n"))).await.unwrap();
    read_until_contains(&mut framed, "\x1b[?1003l", Duration::from_secs(5)).await;
    drop(framed);
    wait_detached(&meta).await;

    let mut framed = attach_fn();
    let output = read_available_data(&mut framed, Duration::from_millis(500)).await;
    assert_eq!(
        final_mode_state(&output, 1003),
        Some(false),
        "a reconnect must turn off mouse reporting the session no longer wants, got: {:?}",
        String::from_utf8_lossy(&output)
    );

    framed.send(Frame::Data(Bytes::from("printf '\\033[?1049l'\n"))).await.unwrap();
    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn reconnect_alt_screen_primes_client_and_discards_ring_buf() {
    // Spawn a session whose "TUI" enters alt-screen immediately, then emits
    // a recognizable marker after a short delay so it lands in the ring
    // buffer while the client is detached.
    let (client_tx, client_rx) = mpsc::unbounded_channel();
    let meta: Arc<OnceLock<gritty::server::SessionMetadata>> = Arc::new(OnceLock::new());
    let meta_clone = Arc::clone(&meta);
    let agent_path = unique_agent_socket_path();
    let svc_path = unique_svc_socket_path();
    let flag = unique_flag_path();
    let cmd = format!(
        r"printf '\033[?1049h'; sleep 0.5; printf STALE_DELTA; touch {}; sleep 10",
        flag.display()
    );
    let server = tokio::spawn(async move {
        gritty::server::run(
            client_rx,
            meta_clone,
            SessionConfig {
                agent_socket_path: agent_path,
                svc_socket_path: svc_path,
                command: Some(cmd),
                ..Default::default()
            },
        )
        .await
    });

    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Env { vars: vec![] }).await.unwrap();
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    // First client sees the alt-screen entry (confirms tracker will flip).
    let initial = read_until_contains(&mut framed, "\x1b[?1049h", Duration::from_secs(5)).await;
    assert!(
        initial.windows(8).any(|w| w == b"\x1b[?1049h"),
        "shell should enter alt-screen, got: {:?}",
        String::from_utf8_lossy(&initial)
    );

    // Disconnect before STALE_DELTA is emitted (it comes 0.5s after the
    // alt-screen entry), then wait for the flag proving the detached-drain
    // loop had STALE_DELTA available to read into ring_buf.
    drop(framed);
    assert!(
        wait_until(|| flag.exists(), Duration::from_secs(10)).await,
        "command did not reach the STALE_DELTA point while detached"
    );
    // The flag proves STALE_DELTA was written to the PTY, not that the
    // detached-drain loop has read it into ring_buf yet -- give that
    // unobservable last hop a moment.
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Reconnect with a known winsize so the alt-screen redraw path runs.
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 80,
            rows: 24,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: false,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);

    let output = read_available_data(&mut framed, Duration::from_secs(1)).await;
    let output_str = String::from_utf8_lossy(&output);
    let priming = b"\x1b[?1049h\x1b[H\x1b[2J";
    assert!(
        output.windows(priming.len()).any(|w| w == priming),
        "new client should be primed into alt-screen, got: {output_str:?}"
    );
    assert!(
        !output_str.contains("STALE_DELTA"),
        "stale ring-buffered alt-screen output should be discarded, got: {output_str:?}"
    );

    drop(framed);
    server.abort();
}

#[tokio::test]
async fn reconnect_replays_scrollback_lines() {
    let (client_tx, mut framed, server, meta) = setup_session().await;
    wait_for_shell(&mut framed).await;
    settle(&mut framed).await;

    // Produce some distinctive output, waiting for each line to land in
    // history before disconnecting.
    framed.send(Frame::Data(Bytes::from("echo SCROLLBACK_LINE_1\n"))).await.unwrap();
    read_until_contains(&mut framed, "SCROLLBACK_LINE_1", Duration::from_secs(5)).await;
    framed.send(Frame::Data(Bytes::from("echo SCROLLBACK_LINE_2\n"))).await.unwrap();
    read_until_contains(&mut framed, "SCROLLBACK_LINE_2", Duration::from_secs(5)).await;

    // Disconnect
    drop(framed);
    wait_detached(&meta).await;

    // Reconnect as a fresh viewer so we get scrollback context + a divider.
    let (server_stream, client_stream) = UnixStream::pair().unwrap();
    client_tx
        .send(ClientConn::Active {
            framed: Framed::new(server_stream, FrameCodec),
            client_name: String::new(),
            capabilities: 0,
            cols: 0,
            rows: 0,
            rendered_offset: 0,
            line_dirty: false,
            is_fresh: true,
        })
        .unwrap();
    let mut framed = Framed::new(client_stream, FrameCodec);
    framed.send(Frame::Resize { cols: 80, rows: 24 }).await.unwrap();

    let output =
        read_until_contains(&mut framed, "SCROLLBACK_LINE_2", Duration::from_secs(5)).await;
    let output_str = String::from_utf8_lossy(&output);

    // Scrollback should contain our output lines
    assert!(
        output_str.contains("SCROLLBACK_LINE_1"),
        "scrollback should replay pre-disconnect output, got: {output_str}"
    );
    assert!(
        output_str.contains("SCROLLBACK_LINE_2"),
        "scrollback should replay pre-disconnect output, got: {output_str}"
    );

    assert!(
        output_str.contains(RECONNECT_DIVIDER),
        "reconnect divider should appear, got: {output_str}"
    );

    // Divider precedes scrollback so replayed output ends with the cursor where
    // the shell left it.
    let scrollback_pos = output_str.find("SCROLLBACK_LINE_2").unwrap();
    let separator_pos = output_str.find(RECONNECT_DIVIDER).unwrap();
    assert!(separator_pos < scrollback_pos, "divider should appear before scrollback");

    let _ = framed.send(Frame::Data(Bytes::from("exit\n"))).await;
    let _ = timeout(Duration::from_secs(3), server).await;
}
