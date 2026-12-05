mod commands;

use clap::{CommandFactory, Parser, Subcommand};
use commands::*;
use gritty::ui;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};

fn version_string() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| format!("{} ({})", env!("CARGO_PKG_VERSION"), env!("GRITTY_GIT_HASH"),))
}

/// Heading the three global flags are listed under in every subcommand's
/// help, so they don't interleave with the command's own options.
const GLOBAL_HEADING: &str = "Global options";

// help_template left-aligned so the string content has no spurious indentation
#[derive(Parser)]
#[command(
    name = "gritty",
    version = version_string(),
    about = "Persistent TTY sessions over Unix domain sockets",
    help_template = "\
{before-help}{about}

{usage-heading} {usage}

Sessions:
  connect (c)                Attach to a session, creating it if needed
  list-sessions (ls, list)   List sessions (every known host unless one is given)
  tail (t)                   Stream a session's output read-only (like tail -f)
  kill-session (kill)        Kill one or more sessions
  prune                      Bulk-kill stale detached sessions (dry run unless -y)
  rename                     Rename a session
  kill-server                Kill a host's server and every session on it
  restart                    Kill and restart a host's server and tunnel (sessions die)
  refresh                    Restart only processes running stale code (idempotent)

Tunnels:
  tunnels (tun)              List SSH tunnels
  tunnel-create              Start a background SSH tunnel to a host
  tunnel-destroy             Tear down an SSH tunnel
  bootstrap                  Install gritty on a remote host over ssh

Forwarding & transfer:
  local-forward (lf)         Make a local port reachable inside the session (like ssh -R)
  remote-forward (rf)        Bring a session's port to this machine (like ssh -L)
  send                       Send files to a paired receiver
  receive                    Receive files from a paired sender

In-session (run inside a gritty session):
  open                       Open a URL in the local browser
  copy                       Copy stdin to the local clipboard

Configuration:
  info                       Show paths, server status and tunnels
  config                     Open the config file in $VISUAL/$EDITOR (created if missing)
  doctor                     Check for stale processes, orphaned files and config errors

Plumbing:
  server (s)                 Start the server (backgrounds; -f stays in the foreground)
  mangen                     Write man pages into a directory (for packagers)
  socket-path (socket)       Print the control socket path
  protocol-version           Print the wire protocol version

Options:
{options}

See 'gritty help <command>' for details.
{after-help}"
)]
struct Cli {
    /// Use the daemon at this control socket instead of the default one
    /// (rejected by commands that don't talk to a daemon)
    #[arg(long, global = true, value_name = "PATH", help_heading = GLOBAL_HEADING)]
    ctl_socket: Option<PathBuf>,

    /// Enable verbose logging
    #[arg(short = 'v', long, global = true, help_heading = GLOBAL_HEADING)]
    verbose: bool,

    /// When to colorize output
    #[arg(
        long,
        global = true,
        value_name = "WHEN",
        default_value_t = ColorWhen::Auto,
        help_heading = GLOBAL_HEADING
    )]
    color: ColorWhen,

    #[command(subcommand)]
    command: Command,
}

/// `--color`. `Auto` defers to the stream (is it a terminal?) and to the
/// `NO_COLOR` / `CLICOLOR` / `CLICOLOR_FORCE` / `TERM=dumb` conventions.
#[derive(Copy, Clone, PartialEq, Eq, clap::ValueEnum)]
enum ColorWhen {
    Auto,
    Always,
    Never,
}

impl std::fmt::Display for ColorWhen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ColorWhen::Auto => "auto",
            ColorWhen::Always => "always",
            ColorWhen::Never => "never",
        })
    }
}

impl From<ColorWhen> for gritty::ui::ColorChoice {
    fn from(w: ColorWhen) -> Self {
        match w {
            ColorWhen::Auto => Self::Auto,
            ColorWhen::Always => Self::Always,
            ColorWhen::Never => Self::Never,
        }
    }
}

#[derive(Subcommand, Debug)]
enum Command {
    // -- Sessions --
    /// Attach to a session, creating it if needed
    #[command(
        display_order = 0,
        visible_alias = "c",
        after_help = "Flag defaults come from config, with precedence CLI > [host.<name>] > \
                      [defaults] > built-in. Enable flags for on-by-default features (-O) exist \
                      to override a config-file `false` for one invocation; --no-* flags win \
                      over everything."
    )]
    Connect {
        /// Target host, with optional session name (host or host:name);
        /// host defaults to `local` when omitted
        #[arg(add = complete::target())]
        target: Option<String>,

        /// Command to run instead of a login shell when the session is created
        /// (warns if the session already exists)
        #[arg(short = 'c', long, conflicts_with = "no_create")]
        command: Option<String>,

        /// Create the session but don't attach (for background jobs). With no
        /// session name this creates the next free slot, like -n
        #[arg(short = 'd', long, conflicts_with = "pick")]
        detach: bool,

        /// Attach only, error if session doesn't exist
        #[arg(long)]
        no_create: bool,

        /// Disable escape sequences (~. detach, ~? help, etc.)
        #[arg(long)]
        no_escape: bool,

        /// Forward local SSH agent to the session
        #[arg(short = 'A', long)]
        forward_agent: bool,

        /// Forward URL opens to the local machine (default: on; overrides
        /// a config-file `forward-open = false`)
        #[arg(short = 'O', long)]
        forward_open: bool,

        /// Disable SSH agent forwarding
        #[arg(long)]
        no_forward_agent: bool,

        /// Disable URL open forwarding
        #[arg(long)]
        no_forward_open: bool,

        /// Disable OAuth callback tunneling (part of --forward-open)
        #[arg(long)]
        no_oauth_redirect: bool,

        /// Timeout in seconds for OAuth callback tunnel (default: 180)
        #[arg(long)]
        oauth_timeout: Option<u64>,

        /// Wait indefinitely for the server instead of giving up after retries
        #[arg(short = 'w', long)]
        wait: bool,

        /// Take over an already-attached session without prompting
        #[arg(long)]
        force: bool,

        /// Always show session picker, even if unambiguous
        #[arg(long, conflicts_with = "no_pick")]
        pick: bool,

        /// Never show session picker; always target session `0`
        #[arg(long, conflicts_with = "pick")]
        no_pick: bool,

        /// Skip the picker and create a new session in the next free
        /// integer slot in your namespace (`0` if unused, else the lowest
        /// free `N`).
        #[arg(short = 'n', long = "new", conflicts_with_all = ["pick", "no_pick"])]
        new_session: bool,

        /// How long the session survives with no client attached before
        /// the server reaps it (e.g. `30m`, `1h`, `never`). Overrides the
        /// `linger` / `linger-unnamed` config.
        #[arg(long, value_name = "DURATION")]
        linger: Option<String>,
    },
    /// Stream a session's output read-only (like tail -f)
    #[command(display_order = 2, visible_alias = "t")]
    Tail {
        /// Target host and session (host:session); host defaults to `local`
        #[arg(add = complete::target())]
        target: Option<String>,
    },
    /// List sessions (every known host unless one is given)
    #[command(display_order = 1, visible_alias = "ls", visible_alias = "list")]
    ListSessions {
        /// Target host (omit to list every known host)
        #[arg(add = complete::host())]
        target: Option<String>,

        /// Machine-readable output (array of host groups with sessions)
        #[arg(long, conflicts_with = "full")]
        json: bool,

        /// Also show the diagnostic columns: session ID, last client, PTY,
        /// shell PID, creation time, and linger limit
        #[arg(long)]
        full: bool,
    },
    /// Kill one or more sessions
    #[command(display_order = 3, visible_alias = "kill")]
    KillSession {
        /// Sessions to kill: `host:session`, or a bare session name killed on
        /// `local` (a bare known host name lists that host's sessions instead)
        #[arg(add = complete::kill_target())]
        targets: Vec<String>,
    },
    /// Bulk-kill stale detached sessions (dry run unless -y)
    // The filter group is validated by hand (`ensure_prune_filter`) instead of
    // `required(true)` so a bare `gritty prune` gets a steering error rather
    // than clap's generic required-group message.
    #[command(display_order = 4, group = clap::ArgGroup::new("prune_filter").multiple(true))]
    Prune {
        /// Target host (defaults to `local`)
        #[arg(add = complete::host())]
        target: Option<String>,

        /// Only sessions created by this client (the `name/` prefix shown in
        /// `gritty ls`). Repeatable.
        #[arg(long = "client", value_name = "NAME", group = "prune_filter")]
        clients: Vec<String>,

        /// Only sessions with no terminal activity for at least this long
        /// (e.g. 90s, 30m, 12h, 7d)
        #[arg(long, value_name = "DURATION", group = "prune_filter")]
        idle: Option<String>,

        /// Select every detached session
        #[arg(long, group = "prune_filter", conflicts_with_all = ["clients", "idle"])]
        all: bool,

        /// Pick victims interactively (TUI): space marks, enter kills the
        /// marked set after a y/n confirm. `--client`/`--idle` narrow the
        /// candidate list
        #[arg(long, group = "prune_filter", conflicts_with_all = ["all", "yes"])]
        pick: bool,

        /// Actually kill the selection (without this, prune only prints it)
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Kill a host's server and every session on it
    #[command(display_order = 6)]
    KillServer {
        /// Target host (defaults to `local`)
        #[arg(add = complete::host())]
        target: Option<String>,
    },
    /// Kill and restart a host's server and tunnel (sessions die)
    #[command(
        display_order = 7,
        after_help = "One-shot recovery that works even across a protocol mismatch: kills the \
                      daemon, tears down the tunnel for remote hosts, and starts both back up. \
                      Every session on the host dies; prefer `refresh` after an upgrade."
    )]
    Restart {
        /// Target host (defaults to `local`)
        #[arg(add = complete::host())]
        target: Option<String>,
    },
    /// Restart only processes running stale code (idempotent)
    #[command(
        display_order = 8,
        after_help = "Compares each long-lived process (local daemon, tunnel supervisors, remote \
                      daemons) against the binary on disk and restarts only what is behind, so \
                      running it twice is a no-op. Use it after upgrading; `restart` is the \
                      scorched-earth alternative."
    )]
    Refresh {
        /// Target host (defaults to `local` plus all active tunnels)
        #[arg(add = complete::host())]
        target: Option<String>,
        /// Restart a stale daemon even when clients are attached (their
        /// sessions are killed). Without this, refresh refuses.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Rename a session
    #[command(display_order = 5)]
    Rename {
        /// Target host and session (host:session)
        #[arg(add = complete::target())]
        target: String,
        /// New name for the session
        new_name: String,
    },
    // -- In-session tools --
    /// Send files to a paired receiver
    #[command(display_order = 32)]
    Send {
        /// Session to use (host:session); auto-detected if omitted
        #[arg(long, add = complete::target())]
        session: Option<String>,

        /// Read data from stdin instead of files (use - as shorthand)
        #[arg(long, hide = true)]
        stdin: bool,

        /// Send directories recursively
        #[arg(short, long)]
        recursive: bool,

        /// Seconds to wait for a receiver to pair
        #[arg(long, default_value_t = 300)]
        timeout: u64,

        /// Wait indefinitely for a receiver
        #[arg(long)]
        no_timeout: bool,

        /// Files to send (use - for stdin)
        files: Vec<PathBuf>,
    },
    /// Receive files from a paired sender
    #[command(display_order = 33)]
    Receive {
        /// Session to use (host:session); auto-detected if omitted
        #[arg(long, add = complete::target())]
        session: Option<String>,

        /// Write received data to stdout instead of files (use - as shorthand)
        #[arg(long, hide = true)]
        stdout: bool,

        /// Seconds to wait for a sender to pair
        #[arg(long, default_value_t = 300)]
        timeout: u64,

        /// Wait indefinitely for a sender
        #[arg(long)]
        no_timeout: bool,

        /// Destination directory (default: current directory, - for stdout;
        /// stdout is implied when omitted and stdout is redirected)
        dir: Option<PathBuf>,
    },
    /// Open a URL in the local browser
    #[command(display_order = 34)]
    Open {
        /// URL to open
        url: String,
    },
    /// Copy stdin to the local clipboard
    #[command(display_order = 35)]
    Copy,
    /// Make a local port reachable inside the session (like ssh -R)
    // The two positionals are declared optional because the *first* one is:
    // `lf 8080` and `lf devbox:work 8080` are both valid. util::forward_args
    // sorts out which is which and insists on the port; the usage line shows
    // the real grammar.
    #[command(
        display_order = 30,
        visible_alias = "lf",
        override_usage = "gritty local-forward [OPTIONS] [TARGET] <PORT>",
        after_help = "Named for where the service lives: `gritty lf 5432` lets processes in the \
                      session reach the postgres on your local machine. Listens in the session, \
                      connects on the client."
    )]
    LocalForward {
        /// Target session (host[:session]); omit to use the only attached session
        #[arg(add = complete::target())]
        target: Option<String>,
        /// Required. PORT (same number on both ends) or LISTEN_PORT:TARGET_PORT
        port: Option<String>,
    },
    /// Bring a session's port to this machine (like ssh -L)
    #[command(
        display_order = 31,
        visible_alias = "rf",
        override_usage = "gritty remote-forward [OPTIONS] [TARGET] <PORT>",
        after_help = "Named for where the service lives: `gritty rf 3000` lets you browse the \
                      session's :3000 at localhost:3000 -- the common dev-server case. Listens on \
                      the client, connects in the session."
    )]
    RemoteForward {
        /// Target session (host[:session]); omit to use the only attached session
        #[arg(add = complete::target())]
        target: Option<String>,
        /// Required. PORT (same number on both ends) or LISTEN_PORT:TARGET_PORT
        port: Option<String>,
    },
    // -- Tunnels --
    /// Start a background SSH tunnel to a host
    #[command(display_order = 11)]
    TunnelCreate {
        /// Remote destination ([user@]host[:port])
        destination: String,

        /// Connection name (defaults to hostname from destination)
        #[arg(short = 'n', long)]
        name: Option<String>,

        /// Don't auto-start remote server
        #[arg(long)]
        no_server_start: bool,

        /// Extra SSH options (can be repeated)
        #[arg(long = "ssh-option", short = 'o')]
        ssh_options: Vec<String>,

        /// Print the SSH commands instead of running them
        #[arg(long)]
        dry_run: bool,

        /// Run in the foreground instead of backgrounding
        #[arg(long, short = 'f')]
        foreground: bool,

        /// Connect even if remote protocol version differs from local
        #[arg(long)]
        ignore_version_mismatch: bool,
    },
    /// Tear down an SSH tunnel
    #[command(display_order = 12)]
    TunnelDestroy {
        /// Connection name (as shown in `gritty tunnels`)
        #[arg(add = complete::tunnel())]
        name: String,
    },
    /// Install gritty on a remote host over ssh
    #[command(display_order = 13)]
    Bootstrap {
        /// Remote destination ([user@]host[:port])
        destination: String,

        /// Remote install directory
        #[arg(long, default_value = "~/.local/bin")]
        install_dir: String,

        /// Release to install: defaults to this binary's version so both
        /// sides speak the same protocol; `latest` takes the newest published
        #[arg(long, value_name = "VERSION", default_value = env!("CARGO_PKG_VERSION"))]
        release: String,

        /// Extra SSH options (can be repeated)
        #[arg(long = "ssh-option", short = 'o')]
        ssh_options: Vec<String>,
    },
    /// List SSH tunnels
    #[command(display_order = 10, visible_alias = "tun")]
    Tunnels {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    // -- Server & config --
    /// Start the server (backgrounds; -f stays in the foreground)
    #[command(display_order = 40, visible_alias = "s")]
    Server {
        /// Run in the foreground instead of daemonizing
        #[arg(long, short = 'f')]
        foreground: bool,
    },
    /// Show paths, server status and tunnels
    #[command(display_order = 20)]
    Info {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Open the config file in $VISUAL/$EDITOR (created if missing)
    #[command(display_order = 21)]
    Config,
    /// Check for stale processes, orphaned files and config errors
    #[command(display_order = 22)]
    Doctor {
        /// Remove socket-dir files this gritty version doesn't recognize
        #[arg(long)]
        clean: bool,

        /// Machine-readable output (paths, check groups, summary)
        #[arg(long)]
        json: bool,

        /// Print an LLM-ready diagnostic report (primer, checks, state, log
        /// excerpts) to paste into a chat or pipe into an LLM CLI; gritty
        /// never calls an LLM itself. Optionally describe the problem.
        #[arg(
            long,
            value_name = "DESCRIPTION",
            num_args = 0..=1,
            default_missing_value = "",
            conflicts_with_all = ["json", "clean"],
        )]
        llm: Option<String>,

        /// Tail length per log excerpt in the --llm report
        #[arg(long, value_name = "N", requires = "llm")]
        log_lines: Option<usize>,
    },
    /// Write man pages into a directory (for packagers)
    #[command(display_order = 44)]
    Mangen {
        /// Directory to write the man pages into (created if missing)
        dir: PathBuf,
    },
    // -- Internal/plumbing --
    /// Print the control socket path
    #[command(display_order = 42, visible_alias = "socket")]
    SocketPath,
    /// Print the wire protocol version
    #[command(display_order = 43)]
    ProtocolVersion,
}

impl Command {
    /// Whether the command reads `--ctl-socket`. Everything that talks to a
    /// daemon (or starts one) does; tunnel management, in-session helpers,
    /// and pure output commands don't. Keep in step with `run()`.
    fn uses_ctl_socket(&self) -> bool {
        !matches!(
            self,
            Command::TunnelCreate { .. }
                | Command::TunnelDestroy { .. }
                | Command::Tunnels { .. }
                | Command::Bootstrap { .. }
                | Command::Open { .. }
                | Command::Copy
                | Command::Config
                | Command::Mangen { .. }
                | Command::ProtocolVersion
        )
    }

    /// The command's CLI name (`kill-session`): the variant name in
    /// kebab-case, which is exactly how the clap derive names subcommands
    /// (none of ours override it -- `command_names_match_clap` checks).
    fn name(&self) -> String {
        let debug = format!("{self:?}");
        let variant = debug.split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default();
        let mut out = String::new();
        for (i, ch) in variant.chars().enumerate() {
            if ch.is_ascii_uppercase() {
                if i > 0 {
                    out.push('-');
                }
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch);
            }
        }
        out
    }
}

fn init_tracing(verbose: bool, log_path: Option<&Path>, stderr_default: &'static str) {
    gritty::logging::init_tracing(verbose, log_path, stderr_default);
    let argv: Vec<String> = std::env::args().collect();
    // Audit line for log files (which command/pid started this process, which
    // client invocations attached over a tunnel). Filtered out on an
    // interactive terminal by the client's `gritty=warn` stderr default.
    tracing::info!(cmd = %argv.join(" "), pid = std::process::id(), "gritty invoked");
}

/// Log file to pair with a ctl socket path: a tunnel's forward socket
/// (`connect-{name}.sock`) shares the tunnel's own `connect-{name}.log`, so
/// client-side reconnect events land alongside the supervisor's entries;
/// anything else (the local daemon's `ctl.sock`, a `--ctl-socket` override)
/// gets a `client.log` sibling.
fn log_path_for_ctl_socket(ctl: &Path) -> PathBuf {
    let name = ctl.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    match name.strip_prefix("connect-").and_then(|rest| rest.strip_suffix(".sock")) {
        Some(tunnel) => ctl.with_file_name(format!("connect-{tunnel}.log")),
        None => ctl.with_file_name("client.log"),
    }
}

/// For long-lived client commands (`connect`/`tail`), route tracing to a log
/// file next to the ctl socket the command will use, so client-side
/// reconnect/link-down events never spray stderr into a raw-mode terminal --
/// local sessions and `--ctl-socket` overrides included. One-shot commands
/// keep stderr.
fn client_log_path(
    config: &gritty::config::ConfigFile,
    cmd: &Command,
    ctl_socket: Option<&Path>,
) -> Option<PathBuf> {
    let target = match cmd {
        Command::Connect { target, .. } | Command::Tail { target } => target.as_deref(),
        _ => return None,
    };
    if let Some(ctl) = ctl_socket {
        return Some(log_path_for_ctl_socket(ctl));
    }
    // Quiet alias resolution: run() canonicalizes the same target right after
    // and owns any ambiguity warning.
    let host = match target {
        Some(t) => {
            let (host, _) = split_target(t);
            config.canonical_host_quiet(&host)
        }
        None => "local".to_string(),
    };
    let ctl = match host.as_str() {
        "local" => gritty::daemon::control_socket_path(),
        h => gritty::connect::connection_socket_path(h),
    };
    Some(log_path_for_ctl_socket(&ctl))
}

/// Apply the client-name prefix rule to the session part of a `host:session`
/// target string, leaving the host part untouched. Used by `send` / `receive`
/// which take an opaque `--session host:session` string and pass it down to
/// the transfer helpers (which don't know about config).
///
/// `--session` exists to pin the transfer to one session, so a value with no
/// session part is an error rather than a silent fall-through to
/// auto-detection across every host.
fn resolve_target_session(
    config: &gritty::config::ConfigFile,
    target: Option<String>,
) -> anyhow::Result<Option<String>> {
    let Some(target) = target else {
        return Ok(None);
    };
    let (host, session) = parse_target(config, &target);
    let Some(session) = session else {
        anyhow::bail!("--session needs a host:session target (got `{target}`, e.g. `{host}:work`)");
    };
    let client_name = config.resolve_session(Some(&host)).client_name;
    let wire = gritty::naming::resolve_session_name(&session, &client_name);
    Ok(Some(format!("{host}:{wire}")))
}

/// Fork into background, returning the write end of the readiness pipe.
///
/// Double-fork daemonize: parent -> session leader -> grandchild (daemon).
///
/// Parent: blocks reading the pipe (record format: lib.rs readiness section) --
/// warnings are printed as they arrive; ready runs `on_ready(pid)` and exits 0;
/// an error message exits 1; EOF means the child crashed.
/// Session leader (middle child): calls setsid(), forks again, exits immediately.
/// Grandchild (daemon): redirects stdio, chdir("/"), returns Ok(OwnedFd) for the pipe.
///
/// If `output_path` is `Some`, stdout/stderr are redirected to that file (O_APPEND).
/// Otherwise they go to `/dev/null`. stdin always goes to `/dev/null`.
fn daemonize(on_ready: impl FnOnce(u32), output_path: Option<&Path>) -> anyhow::Result<OwnedFd> {
    use nix::unistd::{ForkResult, fork, pipe, setsid};
    // CLOEXEC (pipe2 is not portable to macOS): the pipe must survive the
    // forks (it does -- only exec closes it) but not leak into what the
    // daemon/supervisor go on to exec (ssh, session shells). A leaked write
    // end keeps the parent's error read from seeing EOF until that unrelated
    // process happens to exit.
    let (read_fd, write_fd) = pipe()?;
    gritty::security::set_cloexec(read_fd.as_raw_fd())?;
    gritty::security::set_cloexec(write_fd.as_raw_fd())?;

    // Safety: fork before any threads (tokio runtime not yet created)
    match unsafe { fork() }? {
        ForkResult::Parent { child } => {
            // Close write end
            drop(write_fd);

            // Reap the middle child (exits immediately after second fork)
            let _ = nix::sys::wait::waitpid(child, None);

            // Record format: see the readiness-pipe section of lib.rs.
            match gritty::read_ready_pipe(std::fs::File::from(read_fd), ui::warn) {
                gritty::ReadyOutcome::Ready { pid } => {
                    on_ready(pid);
                    std::process::exit(0);
                }
                gritty::ReadyOutcome::Failed(msg) => {
                    ui::error(&msg);
                    std::process::exit(1);
                }
                gritty::ReadyOutcome::Crashed => {
                    ui::error("failed to start");
                    std::process::exit(1);
                }
            }
        }
        ForkResult::Child => {
            // Close read end
            drop(read_fd);

            // New session, detach from terminal
            setsid()?;

            // Second fork: session leader exits, grandchild can't acquire a tty
            match unsafe { fork() }? {
                ForkResult::Parent { .. } => {
                    // Middle child (session leader): exit immediately.
                    // write_fd is closed by the OS; grandchild's copy keeps the pipe alive.
                    std::process::exit(0);
                }
                ForkResult::Child => {
                    // Grandchild: not a session leader. Become our own process-group
                    // leader so `killpg(our_pid)` (e.g. from `tunnel-destroy`) reaches
                    // us and any children we spawn.
                    let _ = nix::unistd::setpgid(
                        nix::unistd::Pid::from_raw(0),
                        nix::unistd::Pid::from_raw(0),
                    );
                    let _ = std::env::set_current_dir("/");

                    // stdin always to /dev/null
                    let devnull = nix::fcntl::open(
                        "/dev/null",
                        nix::fcntl::OFlag::O_RDWR,
                        nix::sys::stat::Mode::empty(),
                    )?;
                    unsafe {
                        libc::dup2(devnull.as_raw_fd(), 0);
                    }

                    // stdout/stderr: to output file if provided, else /dev/null
                    let out_fd = match output_path {
                        Some(path) => nix::fcntl::open(
                            path,
                            nix::fcntl::OFlag::O_WRONLY
                                | nix::fcntl::OFlag::O_CREAT
                                | nix::fcntl::OFlag::O_APPEND,
                            nix::sys::stat::Mode::from_bits_truncate(0o600),
                        )?,
                        None => nix::fcntl::open(
                            "/dev/null",
                            nix::fcntl::OFlag::O_RDWR,
                            nix::sys::stat::Mode::empty(),
                        )?,
                    };
                    unsafe {
                        libc::dup2(out_fd.as_raw_fd(), 1);
                        libc::dup2(out_fd.as_raw_fd(), 2);
                    }
                    // devnull and out_fd drop here, closing the original fds (always >2 post-fork)

                    Ok(write_fd)
                }
            }
        }
    }
}

/// Dup the ready_fd so we can send errors back to the parent after `run()` consumes it.
fn dup_ready_fd(ready_fd: &Option<OwnedFd>) -> Option<OwnedFd> {
    ready_fd.as_ref().and_then(|fd| gritty::security::checked_dup(fd.as_raw_fd()).ok())
}

/// Write error to the readiness pipe (so the parent displays it), print to stderr, and exit.
///
/// The pipe carries the plain message and the parent renders it (see
/// `daemonize`): styling belongs at the sink, and by this point the daemon's own
/// stderr is redirected to a file or `/dev/null` anyway.
fn report_error(error_pipe: &Option<OwnedFd>, e: &anyhow::Error) -> ! {
    let msg = format!("{e:#}");
    if let Some(fd) = error_pipe {
        let _ = nix::unistd::write(fd, msg.as_bytes());
    }
    ui::error(&msg);
    std::process::exit(1);
}

fn main() {
    // `COMPLETE=<shell> gritty` prints that shell's completion glue; while
    // completing, the glue re-invokes gritty with COMPLETE set and this call
    // answers and exits. Must run before anything writes to stdout.
    clap_complete::CompleteEnv::with_factory(Cli::command).complete();

    // When invoked as "gritty-open" (symlink), dispatch directly to open.
    if let Some(prog) = std::env::args().next()
        && Path::new(&prog).file_name().and_then(|f| f.to_str()) == Some("gritty-open")
    {
        let url = match std::env::args().nth(1) {
            Some(u) => u,
            None => {
                ui::error("gritty-open needs a <url> argument");
                std::process::exit(1);
            }
        };
        open_url(&url, true);
        return;
    }

    let cli = Cli::parse();
    // Before anything prints -- `ConfigFile::load()` already emits warnings.
    gritty::ui::set_color_choice(cli.color.into());
    if cli.ctl_socket.is_some() && !cli.command.uses_ctl_socket() {
        // A clap usage error (exit 2), not a runtime one: the flag is a
        // global so it parses everywhere, but silently ignoring it here
        // would let e.g. `tunnels --ctl-socket X` look like it inspected X.
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                format!(
                    "--ctl-socket has no effect on `{}`, which does not talk to a daemon",
                    cli.command.name()
                ),
            )
            .exit();
    }
    let verbose = cli.verbose;
    // Record verbosity so auto_start can forward --verbose to daemons it spawns.
    set_verbose(verbose);
    let config = gritty::config::ConfigFile::load();

    match cli.command {
        Command::Server { foreground } => {
            let ctl_path = cli.ctl_socket.unwrap_or_else(gritty::daemon::control_socket_path);
            let socket_dir = ctl_path.parent().unwrap_or(Path::new("."));
            if let Err(e) = gritty::security::secure_create_dir_all(socket_dir) {
                ui::error(&format!("{e}"));
                std::process::exit(1);
            }
            let out_path = socket_dir.join("daemon.out");
            let log_path = socket_dir.join("daemon.log");

            let ready_fd = if foreground {
                None
            } else {
                match daemonize(
                    |pid| ui::success(&format!("server started (pid {pid})")),
                    Some(&out_path),
                ) {
                    Ok(fd) => Some(fd),
                    Err(e) => {
                        ui::error(&format!("failed to daemonize: {e}"));
                        std::process::exit(1);
                    }
                }
            };

            // Init tracing AFTER fork: file in daemon mode, stderr in foreground.
            // Foreground is a diagnostic mode -- keep info on stderr.
            init_tracing(
                verbose,
                if ready_fd.is_some() { Some(&log_path) } else { None },
                "gritty=info",
            );

            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    ui::error(&format!("{e}"));
                    std::process::exit(1);
                }
            };
            let error_pipe = dup_ready_fd(&ready_fd);
            if let Err(e) = rt.block_on(gritty::daemon::run(&ctl_path, ready_fd)) {
                report_error(&error_pipe, &e);
            }
        }
        Command::TunnelCreate {
            destination,
            name,
            no_server_start,
            ssh_options,
            dry_run,
            foreground,
            ignore_version_mismatch,
        } => {
            // Compute connection name before fork so parent can print socket path
            let connection_name = match name {
                Some(n) => n,
                None => match gritty::connect::parse_host(&destination) {
                    Ok(h) => h,
                    Err(e) => {
                        ui::error(&format!("{e:#}"));
                        std::process::exit(1);
                    }
                },
            };
            // Canonicalize through `[host.*] aliases` so `tunnel-create
            // FOO.BAR.COM` lands on the same connection name (and config
            // section) as `connect FOO`.
            let connection_name = config.canonical_host(&connection_name);
            if connection_name == "local" {
                ui::error(
                    "'local' is reserved for the local server; \
                     use 'localhost.' to SSH to this machine",
                );
                std::process::exit(1);
            }
            let local_sock = gritty::connect::connection_socket_path(&connection_name);
            let resolved = config.resolve_tunnel(&connection_name);

            let socket_dir = gritty::daemon::socket_dir();
            if let Err(e) = gritty::security::secure_create_dir_all(&socket_dir) {
                ui::error(&format!("{e}"));
                std::process::exit(1);
            }
            let out_path = gritty::connect::connect_out_path(&connection_name);
            let log_path = gritty::connect::connect_log_path(&connection_name);

            // Merge CLI -o options with config-layer options so preflight
            // sees the same SSH option set the real tunnel will use.
            // Running preflight against only the CLI options produced
            // false-negative "cannot connect non-interactively" when the
            // config supplied IdentityFile / ProxyJump / etc.
            let merged_ssh_options =
                gritty::connect::merge_ssh_options(&ssh_options, &resolved.ssh_options);

            // A healthy tunnel under this name needs nothing from us: say so
            // and stop, before paying the ssh preflight or forking. Only the
            // Healthy state short-circuits -- a supervisor that holds the
            // lock but whose socket is not up yet must still go through
            // `connect::run`, which waits for the socket before exiting 0
            // (auto-start relies on "exit 0 => connectable"). Without this
            // the child noticed the running tunnel but reported it into the
            // `.out` file, and the parent's ready-byte handler printed a
            // flat "started" regardless.
            if !foreground
                && !dry_run
                && gritty::connect::probe_tunnel_status(&connection_name)
                    == gritty::connect::TunnelStatus::Healthy
            {
                gritty::connect::report_already_running(&connection_name, &local_sock);
                std::process::exit(0);
            }

            if !foreground
                && !dry_run
                && let Err(e) = gritty::connect::preflight_ssh(
                    &destination,
                    &merged_ssh_options,
                    resolved.connect_timeout,
                )
            {
                ui::error(&format!("{e:#}"));
                std::process::exit(1);
            }

            let ready_fd = if foreground || dry_run {
                None
            } else {
                let sock = local_sock.clone();
                let conn_name = connection_name.clone();
                match daemonize(
                    move |_pid| {
                        gritty::connect::announce_socket_path(&sock);
                        ui::success(&format!("tunnel {conn_name} started"));
                    },
                    Some(&out_path),
                ) {
                    Ok(fd) => Some(fd),
                    Err(e) => {
                        ui::error(&format!("failed to daemonize: {e}"));
                        std::process::exit(1);
                    }
                }
            };

            // In the parent process, daemonize() exits via std::process::exit.
            // If we're here, we're either the child or running in foreground.

            // Foreground is a diagnostic mode -- keep info on stderr.
            init_tracing(
                verbose,
                if ready_fd.is_some() { Some(&log_path) } else { None },
                "gritty=info",
            );

            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    ui::error(&format!("{e}"));
                    std::process::exit(1);
                }
            };

            let opts = gritty::connect::ConnectOpts {
                destination,
                no_server_start: no_server_start || resolved.no_server_start,
                ssh_options: merged_ssh_options,
                // Persist only the pre-merge CLI -o options: tunnel-create
                // re-resolves config ssh-options on replay, so storing the
                // merged set would double them.
                cli_ssh_options: ssh_options,
                // The canonical (alias-resolved) name, not the raw `-n` /
                // destination host: the parent already printed the socket
                // path and "started" line for this name, and `connect
                // <alias>` will look for its socket under it. Passing the
                // raw form let the child create the tunnel under a
                // different name than the one just announced.
                name: connection_name,
                dry_run,
                foreground,
                ignore_version_mismatch,
                isolate_control_path: resolved.isolate_control_path,
                connect_timeout: resolved.connect_timeout,
            };

            let error_pipe = dup_ready_fd(&ready_fd);
            match rt.block_on(gritty::connect::run(opts, ready_fd)) {
                Ok(code) => std::process::exit(code),
                Err(e) => report_error(&error_pipe, &e),
            }
        }
        _ => {
            let log_path = client_log_path(&config, &cli.command, cli.ctl_socket.as_deref());
            // On a fresh machine `connect` runs before anything created the
            // socket dir; make sure the log file has a home. Only for paths
            // gritty owns -- a `--ctl-socket` override points wherever the
            // user said, and its socket must already exist to be usable.
            if cli.ctl_socket.is_none()
                && let Some(dir) = log_path.as_deref().and_then(Path::parent)
            {
                let _ = gritty::security::secure_create_dir_all(dir);
            }
            // Client commands log telemetry, not UI: keep stderr quiet (warn)
            // so e.g. `gritty ls` doesn't print its own invocation audit line.
            init_tracing(verbose, log_path.as_deref(), "gritty=warn");
            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    ui::error(&format!("{e}"));
                    std::process::exit(1);
                }
            };
            if let Err(e) = rt.block_on(run(cli, config)) {
                // `{e:#}` renders anyhow's full cause chain, matching
                // `report_error`. Plain `{e}` drops every `.context()` the
                // command layer attached.
                ui::error(&format!("{e:#}"));
                std::process::exit(1);
            }
        }
    }
}

async fn run(cli: Cli, config: gritty::config::ConfigFile) -> anyhow::Result<()> {
    match cli.command {
        Command::Server { .. } | Command::TunnelCreate { .. } => unreachable!(),
        Command::Connect {
            target,
            command,
            detach,
            no_create,
            no_escape,
            forward_agent,
            forward_open,
            no_forward_agent,
            no_forward_open,
            no_oauth_redirect,
            oauth_timeout,
            wait,
            force,
            pick,
            no_pick,
            new_session,
            linger,
        } => {
            let (host, session) = split_optional_target(&config, target.as_deref());
            let auto_start_mode = match (&cli.ctl_socket, host.as_str()) {
                (Some(_), _) => AutoStart::None,
                (None, "local") => AutoStart::Server,
                (None, h) => AutoStart::Tunnel {
                    name: h.to_string(),
                    config_dest: config.alias_destination(h),
                },
            };
            let ctl_path = resolve_ctl_path(cli.ctl_socket, Some(&host))?;
            let resolved = config.resolve_session(Some(&host));
            let settings = gritty::config::SessionSettings {
                no_escape: no_escape || resolved.no_escape,
                forward_agent: if no_forward_agent {
                    false
                } else {
                    forward_agent || resolved.forward_agent
                },
                agent_idle_timeout: resolved.agent_idle_timeout,
                forward_open: if no_forward_open {
                    false
                } else {
                    forward_open || resolved.forward_open
                },
                oauth_redirect: if no_oauth_redirect { false } else { resolved.oauth_redirect },
                oauth_timeout: oauth_timeout.unwrap_or(resolved.oauth_timeout),
                heartbeat_interval: resolved.heartbeat_interval,
                heartbeat_timeout: resolved.heartbeat_timeout,
                ring_buffer_size: resolved.ring_buffer_size,
                oauth_tunnel_idle_timeout: resolved.oauth_tunnel_idle_timeout,
                client_name: resolved.client_name,
                linger: resolved.linger,
                linger_unnamed: resolved.linger_unnamed,
            };
            // Resolve the linger duration to send in NewSession. `--linger`
            // wins; otherwise an omitted session name (`host` -> auto-slot)
            // uses `linger-unnamed`, and a typed name (`host:foo`) uses
            // `linger`. The server just stores and enforces the result.
            let linger_from_cli = linger.is_some();
            let linger_secs = match linger.as_deref().map(gritty::config::parse_linger) {
                Some(Ok(secs)) => secs,
                Some(Err(e)) => anyhow::bail!("--linger: {e}"),
                None if session.is_none() => settings.linger_unnamed,
                None => settings.linger,
            };
            // Prefix the user-supplied session into this client's namespace
            // (e.g. `work` -> `mylaptop/work`). Names containing `/` pass
            // through literally -- the foreign-access / shared-session form.
            let session =
                session.map(|s| gritty::naming::resolve_session_name(&s, &settings.client_name));
            connect_session(
                session,
                command,
                ConnectFlags {
                    detach,
                    no_create,
                    force,
                    pick,
                    no_pick,
                    new_session,
                    wait,
                    linger_secs,
                    linger_from_cli,
                },
                settings,
                ctl_path,
                auto_start_mode,
            )
            .await
        }
        Command::Tail { target } => {
            let (host, session) = split_optional_target(&config, target.as_deref());
            let ctl_path = resolve_ctl_path(cli.ctl_socket, Some(&host))?;
            let client_name = config.resolve_session(Some(&host)).client_name;
            let session = match session {
                Some(s) => gritty::naming::resolve_session_name(&s, &client_name),
                None => {
                    suggest_session("tail", &host, &ctl_path, &client_name).await?;
                    unreachable!()
                }
            };
            let code = tail_session(session, ctl_path, &client_name).await?;
            std::process::exit(code);
        }
        Command::ListSessions { target, json, full } => {
            let format = ListFormat { json, full };
            if target.is_none() && cli.ctl_socket.is_none() {
                list_all_sessions(&config, format).await
            } else {
                let host = target
                    .as_deref()
                    .map_or_else(|| "local".to_string(), |t| parse_target(&config, t).0);
                list_sessions(probe_for_host(&host, cli.ctl_socket), &config, format).await
            }
        }
        Command::KillSession { targets } => {
            if targets.is_empty() {
                // No targets: bare names kill on `local`, so list local's
                // sessions to pick from (or the --ctl-socket daemon's).
                let ctl_path = resolve_ctl_path(cli.ctl_socket, Some("local"))?;
                let client_name = config.resolve_session(None).client_name;
                suggest_session("kill-session", "local", &ctl_path, &client_name).await?;
                unreachable!()
            }
            kill_sessions(&targets, cli.ctl_socket.as_deref(), &config).await
        }
        Command::Prune { target, clients, idle, all, pick, yes } => {
            ensure_prune_filter(&clients, idle.as_deref(), all, pick)?;
            let host = parse_host_or_local(&config, target.as_deref());
            let ctl_path = resolve_ctl_path(cli.ctl_socket, Some(&host))?;
            let client_name = config.resolve_session(Some(&host)).client_name;
            prune_sessions(ctl_path, &client_name, &clients, idle.as_deref(), all, pick, yes).await
        }
        Command::Rename { target, new_name } => {
            let (host, session) = parse_target(&config, &target);
            let ctl_path = resolve_ctl_path(cli.ctl_socket, Some(&host))?;
            let client_name = config.resolve_session(Some(&host)).client_name;
            let session = match session {
                Some(s) => gritty::naming::resolve_session_name(&s, &client_name),
                None => {
                    ui::error("specify session as host:session (e.g. local:mysession)");
                    std::process::exit(1);
                }
            };
            let new_name = gritty::naming::resolve_session_name(&new_name, &client_name);
            rename_session(session, new_name, ctl_path, &client_name).await
        }
        Command::KillServer { target } => {
            let host = parse_host_or_local(&config, target.as_deref());
            let ctl_path = resolve_ctl_path(cli.ctl_socket, Some(&host))?;
            let kill_result = kill_server(ctl_path).await;
            if host == "local" {
                kill_result
            } else {
                // Always tear down the tunnel supervisor: if the remote
                // daemon is already down it would otherwise reconnect
                // forever. A kill_server error here usually just means the
                // remote daemon was already gone -- downgrade it to a
                // warning and let the tunnel teardown decide the outcome.
                if let Err(e) = &kill_result {
                    ui::status(&format!("{host}: {e}"));
                }
                gritty::connect::disconnect(&host).await
            }
        }
        Command::Restart { target } => {
            let host = target.as_deref().map(|t| parse_target(&config, t).0);
            restart(host, cli.ctl_socket, &config).await
        }
        Command::Refresh { target, yes } => {
            let host = target.as_deref().map(|t| parse_target(&config, t).0);
            refresh(host, cli.ctl_socket, &config, yes).await
        }
        Command::SocketPath => {
            let ctl_path = cli.ctl_socket.unwrap_or_else(gritty::daemon::control_socket_path);
            println!("{}", ctl_path.display());
            Ok(())
        }
        Command::Send { session, stdin, timeout, no_timeout, recursive, mut files } => {
            let use_stdin = stdin || files.iter().any(|f| f.as_os_str() == "-");
            if use_stdin {
                files.retain(|f| f.as_os_str() != "-");
            }
            let timeout = if no_timeout { None } else { Some(timeout) };
            let session = resolve_target_session(&config, session)?;
            send_command(&config, cli.ctl_socket, session, use_stdin, timeout, recursive, files)
                .await
        }
        Command::Receive { session, stdout, timeout, no_timeout, dir } => {
            use std::io::IsTerminal;
            let (use_stdout, dir, auto) =
                resolve_receive_output(stdout, dir, std::io::stdout().is_terminal());
            if auto {
                ui::status(
                    "stdout is redirected; streaming data to it (pass a directory to receive files instead)",
                );
            }
            let timeout = if no_timeout { None } else { Some(timeout) };
            let session = resolve_target_session(&config, session)?;
            receive_command(&config, cli.ctl_socket, session, use_stdout, timeout, dir).await
        }
        Command::Open { url } => {
            open_url(&url, false);
            Ok(())
        }
        Command::Copy => {
            clipboard_copy();
            Ok(())
        }
        Command::LocalForward { target, port } => {
            port_forward_command(&config, cli.ctl_socket, target, port, 0).await
        }
        Command::RemoteForward { target, port } => {
            port_forward_command(&config, cli.ctl_socket, target, port, 1).await
        }
        Command::Bootstrap { destination, install_dir, release, ssh_options } => {
            // Canonicalize so a `[host.FOO]` section (ssh-options etc.)
            // applies when bootstrapping via an alias destination.
            let host = config.canonical_host(&gritty::connect::parse_host(&destination)?);
            let resolved = config.resolve_tunnel(&host);
            // Merge configured ssh-options with the CLI ones (CLI first, SSH
            // first-match wins) -- every other SSH path does this, so a host
            // reachable only via a configured ProxyJump/IdentityFile/Port
            // must work for `bootstrap` too.
            let merged_ssh_options =
                gritty::connect::merge_ssh_options(&ssh_options, &resolved.ssh_options);
            gritty::connect::bootstrap(
                &destination,
                &host,
                &merged_ssh_options,
                &install_dir,
                &release,
                resolved.connect_timeout,
            )
            .await
        }
        Command::TunnelDestroy { name } => gritty::connect::destroy_tunnel(&name).await,
        Command::Tunnels { json } => {
            gritty::connect::list_tunnels(json);
            Ok(())
        }
        Command::Info { json } => info(cli.ctl_socket, json).await,
        Command::Config => config_edit(),
        Command::Doctor { clean, json, llm, log_lines } => match llm {
            Some(description) => {
                llm_report(
                    cli.ctl_socket.as_deref(),
                    &description,
                    log_lines.unwrap_or(DEFAULT_TAIL_LINES),
                )
                .await
            }
            None => doctor(cli.ctl_socket, clean, json).await,
        },
        Command::ProtocolVersion => {
            println!("{}", gritty::protocol::PROTOCOL_VERSION);
            Ok(())
        }
        Command::Mangen { dir } => {
            std::fs::create_dir_all(&dir)?;
            clap_mangen::generate_to(Cli::command(), &dir)?;
            println!("man pages written to {}", dir.display());
            Ok(())
        }
    }
}

/// A bare `gritty prune` selects nothing rather than defaulting to
/// everything; require an explicit filter and steer toward the choices.
fn ensure_prune_filter(
    clients: &[String],
    idle: Option<&str>,
    all: bool,
    pick: bool,
) -> anyhow::Result<()> {
    if all || pick || idle.is_some() || !clients.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "prune needs a filter: --all (every detached session), --idle <duration> \
         (e.g. --idle 2h), --client <name>, or --pick (choose interactively). \
         Dry-run by default; add -y to actually kill."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clap_config_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn command_names_match_clap() {
        let registered: Vec<String> =
            Cli::command().get_subcommands().map(|c| c.get_name().to_string()).collect();
        for (cmd, expected) in [
            (Command::Copy, "copy"),
            (Command::ProtocolVersion, "protocol-version"),
            (Command::SocketPath, "socket-path"),
            (Command::KillSession { targets: vec!["x".into()] }, "kill-session"),
            (Command::Tunnels { json: true }, "tunnels"),
        ] {
            assert_eq!(cmd.name(), expected);
            assert!(registered.contains(&cmd.name()), "{expected} not registered: {registered:?}");
        }
    }

    #[test]
    fn ctl_socket_is_rejected_only_where_it_would_be_ignored() {
        assert!(Command::KillSession { targets: vec![] }.uses_ctl_socket());
        assert!(Command::SocketPath.uses_ctl_socket());
        assert!(!Command::Tunnels { json: false }.uses_ctl_socket());
        assert!(!Command::Copy.uses_ctl_socket());
        assert!(!Command::ProtocolVersion.uses_ctl_socket());
    }

    #[test]
    fn transfer_session_target_is_prefixed_or_rejected() {
        let config = gritty::config::ConfigFile::default();
        let client = config.resolve_session(None).client_name;

        assert_eq!(resolve_target_session(&config, None).unwrap(), None);
        assert_eq!(
            resolve_target_session(&config, Some("devbox:work".into())).unwrap().unwrap(),
            format!("devbox:{client}/work")
        );
        // Slash-bearing names are taken literally, like everywhere else.
        assert_eq!(
            resolve_target_session(&config, Some("devbox:pat/work".into())).unwrap().unwrap(),
            "devbox:pat/work"
        );
        // A host alone used to yield None and silently auto-detect across
        // all hosts -- the opposite of what --session is for.
        let err = resolve_target_session(&config, Some("devbox".into())).unwrap_err().to_string();
        assert!(err.contains("host:session"), "{err}");
        assert!(err.contains("`devbox`"), "{err}");
    }

    #[test]
    fn ctl_socket_to_log_pairing() {
        // A tunnel's forward socket shares the tunnel's own log file, so
        // client reconnect events land alongside the supervisor's entries.
        // Tunnel names may contain dots.
        assert_eq!(
            log_path_for_ctl_socket(Path::new("/run/gritty/connect-devbox.sock")),
            PathBuf::from("/run/gritty/connect-devbox.log")
        );
        assert_eq!(
            log_path_for_ctl_socket(Path::new("/x/connect-fate.x.pattern.net.sock")),
            PathBuf::from("/x/connect-fate.x.pattern.net.log")
        );
        // Everything else -- the local daemon's ctl.sock, a sandbox override
        // -- gets a client.log sibling.
        assert_eq!(
            log_path_for_ctl_socket(Path::new("/run/gritty/ctl.sock")),
            PathBuf::from("/run/gritty/client.log")
        );
        assert_eq!(
            log_path_for_ctl_socket(Path::new("/tmp/sandbox/anything.sock")),
            PathBuf::from("/tmp/sandbox/client.log")
        );
    }

    fn parsed(args: &[&str]) -> Command {
        Cli::try_parse_from(args).expect("args should parse").command
    }

    #[test]
    fn client_log_path_routes_every_interactive_attach_to_a_file() {
        let config = gritty::config::ConfigFile::default();

        // Remote target -> the tunnel's log.
        let p = client_log_path(&config, &parsed(&["gritty", "connect", "devbox:0"]), None)
            .expect("remote connect should file-route");
        assert_eq!(p.file_name().unwrap(), "connect-devbox.log");

        // Local attach (explicit or defaulted) -> client.log, not stderr: a
        // WARN during a local attach corrupts a raw-mode terminal just as
        // thoroughly as a remote one.
        for args in [&["gritty", "connect"][..], &["gritty", "connect", "local:0"][..]] {
            let p = client_log_path(&config, &parsed(args), None)
                .expect("local connect should file-route");
            assert_eq!(p.file_name().unwrap(), "client.log");
        }

        // --ctl-socket override -> log sibling of the override socket (this
        // is exactly how a tunnel socket is addressed in testing, where
        // is_remote is still true).
        let p = client_log_path(
            &config,
            &parsed(&["gritty", "connect", "local:0"]),
            Some(Path::new("/tmp/sb/connect-devbox.sock")),
        )
        .expect("ctl-socket override should file-route");
        assert_eq!(p, PathBuf::from("/tmp/sb/connect-devbox.log"));

        // tail routes like connect.
        let p = client_log_path(&config, &parsed(&["gritty", "tail", "devbox:0"]), None)
            .expect("tail should file-route");
        assert_eq!(p.file_name().unwrap(), "connect-devbox.log");

        // One-shot commands keep stderr.
        assert!(client_log_path(&config, &parsed(&["gritty", "ls"]), None).is_none());
        assert!(client_log_path(&config, &parsed(&["gritty", "doctor"]), None).is_none());
    }

    // A bare `gritty prune` must parse (no clap required-group error) so the
    // hand-written steering error in `ensure_prune_filter` is what users see.
    #[test]
    fn prune_without_filters_parses_then_fails_validation() {
        let cli = Cli::try_parse_from(["gritty", "prune"]).expect("bare prune should parse");
        let Command::Prune { clients, idle, all, pick, .. } = cli.command else {
            panic!("expected Prune");
        };
        let err = ensure_prune_filter(&clients, idle.as_deref(), all, pick)
            .expect_err("no filter must be rejected");
        for hint in ["--all", "--idle", "--client", "--pick"] {
            assert!(err.to_string().contains(hint), "error should mention {hint}");
        }
    }

    #[test]
    fn prune_filters_pass_validation_and_combine() {
        // Each filter alone satisfies the check.
        assert!(ensure_prune_filter(&[], None, true, false).is_ok());
        assert!(ensure_prune_filter(&[], None, false, true).is_ok());
        assert!(ensure_prune_filter(&[], Some("2h"), false, false).is_ok());
        assert!(ensure_prune_filter(&["laptop".into()], None, false, false).is_ok());
        // --client and --idle still combine at the clap level.
        assert!(Cli::try_parse_from(["gritty", "prune", "--client", "x", "--idle", "2h"]).is_ok());
        // --all and --pick still conflict at the clap level.
        assert!(Cli::try_parse_from(["gritty", "prune", "--all", "--pick"]).is_err());
    }

    // The top-level `gritty --help` uses a hand-written help_template with no
    // {subcommands} placeholder, so it can silently drift from the Command
    // enum. Guard it: every subcommand must be named in the rendered help.
    /// The grouped listing in `help_template` is hand-written (clap can't
    /// group subcommands), so pin it to the enum: every subcommand must appear
    /// with exactly its registered aliases and exactly its `about`, in the
    /// listing's `  name (aliases)  about` shape.
    /// USAGE.md's command table is hand-written too. Every subcommand must
    /// have a row starting `| \`gritty <name>`, and that row's alias column
    /// must list each registered alias (hidden subcommands excepted).
    #[test]
    fn usage_command_table_lists_every_subcommand_and_alias() {
        let usage = include_str!("../USAGE.md");
        // `\|` inside a code span is a literal pipe, not a column break.
        let lines: Vec<String> = usage
            .lines()
            .filter(|l| l.starts_with("| `gritty "))
            .map(|l| l.replace("\\|", "\u{0}"))
            .collect();
        let rows: Vec<Vec<&str>> =
            lines.iter().map(|l| l.split('|').map(str::trim).collect()).collect();
        for sub in Cli::command().get_subcommands().filter(|s| !s.is_hide_set()) {
            let name = sub.get_name();
            let row = rows
                .iter()
                .find(|cols| {
                    let cmd = cols[1].trim_start_matches('`').trim_start_matches("gritty ");
                    cmd.split([' ', '`']).next() == Some(name)
                })
                .unwrap_or_else(|| panic!("USAGE.md command table has no row for `gritty {name}`"));
            for alias in sub.get_visible_aliases() {
                assert!(
                    row[2].contains(&format!("`{alias}`")),
                    "USAGE.md row for `gritty {name}` does not list alias `{alias}`: {row:?}"
                );
            }
        }
    }

    #[test]
    fn help_template_matches_every_subcommand() {
        let help = Cli::command().render_help().to_string();
        for sub in Cli::command().get_subcommands() {
            let aliases: Vec<&str> = sub.get_visible_aliases().collect();
            let label = if aliases.is_empty() {
                sub.get_name().to_string()
            } else {
                format!("{} ({})", sub.get_name(), aliases.join(", "))
            };
            let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
            let listed = help.lines().any(|line| {
                let line = line.trim_start();
                line.starts_with(&label)
                    && line[label.len()..].starts_with(' ')
                    && line.trim_end().ends_with(&about)
            });
            assert!(listed, "help_template line for `{label}` missing or not `{label}  {about}`");
        }
    }
}
