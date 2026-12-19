// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use rmpd_core::error::{Result, RmpdError};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::broadcast;
use tracing::{debug, error, info, warn};

use crate::commands::utils::{ACK_ERROR_ARG, ACK_ERROR_PERMISSION, ACK_ERROR_UNKNOWN};
use crate::commands::{
    connection, database, fingerprint, messaging, options, outputs, partition, playback, playlists,
    queue, reflection, stickers, storage,
};
use crate::parser::{Command, parse_command};
use crate::queue_playback::QueuePlaybackManager;
use crate::response::{Response, ResponseBuilder, Stats};
use crate::state::AppState;

/// Whether a configured bind address names a UNIX domain socket rather than a
/// TCP address.
///
/// This mirrors MPD's `bind_to_address`, which accepts either an address or a
/// socket path; naming only a path means no TCP listener is bound at all.
/// Linux abstract sockets (`@name`) are not supported.
pub fn is_socket_path(addr: &str) -> bool {
    addr.starts_with('/') || addr.starts_with('~')
}

/// Append the port to a TCP bind address, bracketing bare IPv6 addresses.
pub fn make_bind_addr(addr: &str, port: u16) -> String {
    // IPv6 bare addresses (contain ':' but aren't already bracketed) need wrapping
    if addr.contains(':') && !addr.starts_with('[') {
        format!("[{addr}]:{port}")
    } else {
        format!("{addr}:{port}")
    }
}

/// Turn the configured bind address into the string the server should bind.
///
/// A socket path and an empty address pass through untouched: appending a port
/// to either produces something that cannot be bound, which is how an empty
/// `bind_address` used to fail with a name-resolution error.
pub fn resolve_bind_address(bind_address: &str, port: u16) -> String {
    if bind_address.is_empty() || is_socket_path(bind_address) {
        bind_address.to_string()
    } else {
        make_bind_addr(bind_address, port)
    }
}

/// The parent directory of a socket path, when it does not exist.
///
/// A missing parent surfaces as a bare `ENOENT` from `bind()`, so callers use
/// this to report which directory is missing instead.
pub fn missing_socket_parent(path: &str) -> Option<std::path::PathBuf> {
    let parent = std::path::Path::new(path).parent()?;
    if parent.as_os_str().is_empty() || parent.exists() {
        None
    } else {
        Some(parent.to_path_buf())
    }
}

/// Decide whether the daemon should serve a socket instead of TCP.
///
/// Returns the socket path to serve, or `None` for a normal TCP listener. An
/// empty `bind_address` means "no TCP" and takes its path from `unix_socket`;
/// with neither configured there is nothing to listen on.
pub fn socket_only_path(bind_address: &str, unix_socket: Option<&str>) -> Result<Option<String>> {
    if is_socket_path(bind_address) {
        if unix_socket.is_some() {
            warn!("network.bind_address names a socket, so network.unix_socket is ignored");
        }

        // `~` is expanded for the other configured paths, so do the same here:
        // the listener would otherwise land in a literal `~` directory.
        let path = rmpd_core::path::expand_tilde(&camino::Utf8PathBuf::from(bind_address));
        let path = path.as_str().to_string();

        if let Some(parent) = missing_socket_parent(&path) {
            return Err(RmpdError::Config(format!(
                "network.bind_address: directory {} does not exist",
                parent.display()
            )));
        }

        return Ok(Some(path));
    }

    if bind_address.is_empty() {
        return unix_socket.map(str::to_string).map(Some).ok_or_else(|| {
            RmpdError::Config(
                "network.bind_address is empty and no unix socket is configured; there is nothing to listen on"
                    .to_string(),
            )
        });
    }

    Ok(None)
}

/// Bind the daemon's Unix socket at `path`, owner-only (0600).
///
/// - An existing path that is not a socket is never touched: it is an error.
/// - An existing socket is probed with `connect`. One that answers (or does
///   not answer within a second) belongs to a running instance, so binding
///   fails with `AddrInUse` (as TCP would) instead of silently unlinking it;
///   one that refuses connections is a stale leftover and is replaced.
/// - `bind()` creates the socket file with the process umask, which usually
///   leaves it world-connectable until a later `chmod`. To avoid that window
///   the socket is bound inside a fresh 0700 directory next to `path`, made
///   0600, and only then renamed onto `path`. Any local user able to connect
///   could otherwise control playback and read the library (mpd's
///   `ListenXdgRuntimeDir` restricts its socket for the same reason).
pub async fn bind_unix_socket(path: &str) -> Result<tokio::net::UnixListener> {
    use std::io::ErrorKind;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};

    let target = std::path::Path::new(path);
    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(RmpdError::Config(format!(
                    "{path} exists and is not a socket; refusing to replace it"
                )));
            }
            // Bounded: connecting to a live server whose accept queue is full
            // would otherwise wait for room.
            let probe = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                tokio::net::UnixStream::connect(target),
            )
            .await;
            match probe {
                Err(_) | Ok(Ok(_)) => {
                    return Err(RmpdError::Io(std::io::Error::new(
                        ErrorKind::AddrInUse,
                        format!("{path} is in use by a running server"),
                    )));
                }
                Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(target)?;
                }
                // Anything else (e.g. permission denied) means we cannot tell
                // the socket is stale; do not unlink it.
                Ok(Err(e)) => {
                    return Err(RmpdError::Io(std::io::Error::new(
                        e.kind(),
                        format!("cannot determine whether {path} is in use: {e}"),
                    )));
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    };
    let staging = parent.join(format!(
        ".rmpd-sock-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos())
    ));
    std::fs::DirBuilder::new().mode(0o700).create(&staging)?;
    let result = (|| -> Result<tokio::net::UnixListener> {
        let staged = staging.join("s");
        let listener = tokio::net::UnixListener::bind(&staged)?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&staged, target)?;
        Ok(listener)
    })();
    // The staging directory is empty on success; on failure remove whatever
    // was left in it.
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// MPD protocol version we implement. This is the MPD protocol spec version,
/// not the rmpd software version.
const PROTOCOL_VERSION: &str = "0.24.0";

/// Default maximum number of concurrent client connections when not
/// overridden via `with_max_connections`.
const DEFAULT_MAX_CONNECTIONS: usize = 100;

/// Default idle timeout (seconds) for a connection waiting on its next
/// command line, when not overridden via `with_connection_timeout`.
const DEFAULT_CONNECTION_TIMEOUT_SECS: u64 = 60;

/// Hard cap on a single protocol line (MPD's own line-length limit), so a
/// client that never sends a newline can't grow the read buffer without
/// bound. Enforced by capping the reader with `AsyncReadExt::take` before
/// `read_line`, not by checking the length after the fact.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// Hard cap on the total size of an in-flight `command_list_begin` /
/// `command_list_ok_begin` batch, so an unterminated command list can't
/// grow `batch_commands` without bound. This is only the *fallback*
/// default for `AppState::max_command_list_size` (used when nothing
/// overrides it, e.g. tests constructing `AppState` directly); the
/// configured default (`network.max_command_list_size`, mirroring
/// `mpd.conf`'s `max_command_list_size`) is MPD's actual default of
/// 16 MiB — see `rmpd_core::config::NetworkConfig`.
pub(crate) const MAX_COMMAND_LIST_BYTES: usize = 2 * 1024 * 1024;

/// Fallback default for `AppState::max_output_buffer_size` (MPD's
/// `max_output_buffer_size`, `mpd.conf`, default 8 MiB) — the cap on a
/// single response's byte size before the connection is closed. See
/// `AppState::max_output_buffer_size` for why this only approximates
/// MPD's real per-connection output-queue accounting.
pub(crate) const DEFAULT_MAX_OUTPUT_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Convert a `parse_command` error into the correct ACK response string.
/// `parse_command` returns one of three message shapes: the complete,
/// final `unknown command "X"` text (an unrecognized command name,
/// including a nested command-list token or an empty line); a raw
/// tokenizer failure mirroring MPD's `Tokenizer` exceptions ("Invalid
/// unquoted character", "Missing closing '\"'", "Space expected after
/// closing '\"'") — both of these are thrown/caught before the command name
/// is ever looked up, so they get code 5 with an empty `{}` field, matching
/// MPD's `Response::command` defaulting to ""; or anything else — an arity
/// mismatch ("wrong number / too few / too many arguments for ...") or a
/// handler-level value error a token parser recorded ("Boolean (0/1)
/// expected: X", "Malformed range: X", "Incorrect number of filter
/// arguments", ...) — which gets code 2 against the real command name.
///
/// A recognised command the client may not run is answered with the
/// permission error rather than its arity/argument error: MPD checks the
/// permission (`command_process`) before it looks at the arguments, so an
/// unauthenticated client must not learn anything about admin commands'
/// argument shapes.
fn parse_error_to_ack(
    cmd_line: &str,
    err: &str,
    index: i32,
    conn_state: &crate::ConnectionState,
) -> String {
    if err.starts_with("unknown command \"")
        || err == "Invalid unquoted character"
        || err == "Missing closing '\"'"
        || err == "Space expected after closing '\"'"
    {
        return ResponseBuilder::error(ACK_ERROR_UNKNOWN, index, "", err);
    }
    let cmd_name = cmd_line.split_whitespace().next().unwrap_or(cmd_line);
    if let Some(required) = crate::parser::command_permission_by_name(cmd_name)
        && !conn_state.has_permission(required)
    {
        return ResponseBuilder::error(
            ACK_ERROR_PERMISSION,
            index,
            cmd_name,
            &format!("you don't have permission for \"{cmd_name}\""),
        );
    }
    ResponseBuilder::error(ACK_ERROR_ARG, index, cmd_name, err)
}

/// Convert Unix timestamp to ISO 8601 format (RFC 3339)
#[derive(Debug)]
pub struct MpdServer {
    bind_address: String,
    unix_socket: Option<String>,
    state: AppState,
    shutdown_rx: broadcast::Receiver<()>,
    max_connections: usize,
    connection_timeout: std::time::Duration,
    /// Fired once every listener is bound and the accept loop is about to
    /// run (used for systemd `READY=1`).
    ready_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl MpdServer {
    pub fn new(bind_address: String, shutdown_rx: broadcast::Receiver<()>) -> Self {
        Self {
            bind_address,
            unix_socket: None,
            state: AppState::new(),
            shutdown_rx,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            connection_timeout: std::time::Duration::from_secs(DEFAULT_CONNECTION_TIMEOUT_SECS),
            ready_tx: None,
        }
    }

    pub fn with_state(
        bind_address: String,
        state: AppState,
        shutdown_rx: broadcast::Receiver<()>,
    ) -> Self {
        Self {
            bind_address,
            unix_socket: None,
            state,
            shutdown_rx,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            connection_timeout: std::time::Duration::from_secs(DEFAULT_CONNECTION_TIMEOUT_SECS),
            ready_tx: None,
        }
    }

    pub fn with_unix_socket(mut self, path: Option<String>) -> Self {
        self.unix_socket = path;
        self
    }

    /// Set the maximum number of concurrent client connections. Connections
    /// beyond this limit are rejected (dropped) as soon as they are accepted.
    pub fn with_max_connections(mut self, n: usize) -> Self {
        self.max_connections = n;
        self
    }

    /// Set the idle timeout for a connection waiting on its next command
    /// line. A client that connects and then sends nothing is disconnected
    /// after this duration. Does not apply while a client is in `idle` mode.
    pub fn with_connection_timeout(mut self, d: std::time::Duration) -> Self {
        self.connection_timeout = d;
        self
    }

    /// Register a one-shot signal fired once all listeners are bound and the
    /// server is accepting connections. It is dropped unfired if the server
    /// fails before reaching that point.
    pub fn with_ready_signal(mut self, tx: tokio::sync::oneshot::Sender<()>) -> Self {
        self.ready_tx = Some(tx);
        self
    }

    /// Fire the ready signal, if one was registered.
    fn signal_ready(&mut self) {
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(());
        }
    }

    pub async fn run(self) -> Result<()> {
        let listener = TcpListener::bind(&self.bind_address).await?;
        info!("mpd server listening on {}", self.bind_address);
        self.run_with_listener(listener).await
    }

    /// Run the server accept loop using a pre-bound listener.
    ///
    /// This is useful for tests that need to bind to port 0 and discover the
    /// actual port before handing the listener to the server.
    pub async fn run_with_listener(self, listener: TcpListener) -> Result<()> {
        self.run_with_optional_tcp(Some(listener)).await
    }

    /// Serve a single UNIX socket, with no TCP listener.
    ///
    /// Used for socket-only mode, where `bind_address` named a path or was left
    /// empty with `unix_socket` supplying one.
    pub async fn run_unix_socket(mut self, path: String) -> Result<()> {
        self.unix_socket = Some(path);
        self.run_with_optional_tcp(None).await
    }

    async fn run_with_optional_tcp(mut self, listener: Option<TcpListener>) -> Result<()> {
        // Start queue playback manager
        let mut playback_manager = QueuePlaybackManager::new(self.state.clone());
        playback_manager.start();
        info!("queue playback manager started");

        // Optionally bind Unix socket
        let unix_listener = if let Some(path) = &self.unix_socket {
            if let Some(parent) = missing_socket_parent(path) {
                return Err(RmpdError::Config(format!(
                    "network.unix_socket: directory {} does not exist",
                    parent.display()
                )));
            }

            let listener = bind_unix_socket(path).await?;
            Some(listener)
        } else {
            None
        };

        self.signal_ready();

        // Bounds the number of concurrently active connections. Each spawned
        // connection task holds a permit for its lifetime; the accept loop
        // never blocks on permit acquisition (that would stall accepting from
        // the other listener in the `select!` below) — it just drops the
        // connection immediately if none are available.
        let connection_limiter =
            std::sync::Arc::new(tokio::sync::Semaphore::new(self.max_connections));
        let connection_timeout = self.connection_timeout;

        loop {
            tokio::select! {
                // Handle incoming connections. The TCP arm parks in `pending()`
                // when there is no TCP listener (socket-only mode), the same way
                // the unix arm behaves without a configured socket.
                result = async {
                    if let Some(l) = &listener {
                        l.accept().await
                    } else {
                        std::future::pending::<
                            std::io::Result<(TcpStream, std::net::SocketAddr)>,
                        >()
                        .await
                    }
                } => {
                    match result {
                        Ok((stream, addr)) => {
                            debug!("new connection from {}", addr);
                            match connection_limiter.clone().try_acquire_owned() {
                                Ok(permit) => {
                                    let state = self.state.clone();
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        if let Err(e) = handle_client(stream, state, connection_timeout).await {
                                            log_client_error("client", &e);
                                        }
                                    });
                                }
                                Err(_) => {
                                    debug!(
                                        "connection limit ({}) reached, dropping connection from {}",
                                        self.max_connections, addr
                                    );
                                    drop(stream);
                                }
                            }
                        }
                        Err(e) => {
                            error!("failed to accept connection: {}", e);
                            // Avoid a busy-spin log flood under persistent
                            // accept failures (e.g. EMFILE/ENFILE).
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    }
                }
                result = async {
                    if let Some(ul) = &unix_listener {
                        ul.accept().await.map(|(s, _)| s)
                    } else {
                        std::future::pending::<tokio::io::Result<tokio::net::UnixStream>>().await
                    }
                } => {
                    match result {
                        Ok(stream) => {
                            match connection_limiter.clone().try_acquire_owned() {
                                Ok(permit) => {
                                    let state = self.state.clone();
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        if let Err(e) = handle_unix_client(stream, state, connection_timeout).await {
                                            log_client_error("unix client", &e);
                                        }
                                    });
                                }
                                Err(_) => {
                                    debug!(
                                        "connection limit ({}) reached, dropping unix connection",
                                        self.max_connections
                                    );
                                    drop(stream);
                                }
                            }
                        }
                        Err(e) => {
                            error!("unix accept error: {}", e);
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    }
                }
                // Handle shutdown signal
                _ = self.shutdown_rx.recv() => {
                    info!("shutdown signal received, stopping server");
                    break;
                }
            }
        }

        // Clean up socket file on shutdown
        if let Some(path) = &self.unix_socket {
            let _ = std::fs::remove_file(path);
        }

        info!("server shutdown complete");
        Ok(())
    }

    /// Run the server accept loops on already-bound listeners (e.g. sockets
    /// inherited via systemd socket activation) instead of binding anything.
    ///
    /// Any number of TCP and Unix listeners is served concurrently. The
    /// configured `unix_socket` path is ignored and the listeners' socket
    /// files are never removed: whoever created the sockets owns them.
    /// Returns when the shutdown signal is received.
    pub async fn run_with_listeners(
        mut self,
        tcp: Vec<TcpListener>,
        unix: Vec<tokio::net::UnixListener>,
    ) -> Result<()> {
        let mut playback_manager = QueuePlaybackManager::new(self.state.clone());
        playback_manager.start();
        info!("queue playback manager started");

        let connection_limiter =
            std::sync::Arc::new(tokio::sync::Semaphore::new(self.max_connections));
        let mut acceptors = tokio::task::JoinSet::new();
        for listener in tcp {
            acceptors.spawn(accept_tcp_loop(
                listener,
                self.state.clone(),
                connection_limiter.clone(),
                self.connection_timeout,
                self.max_connections,
            ));
        }
        for listener in unix {
            acceptors.spawn(accept_unix_loop(
                listener,
                self.state.clone(),
                connection_limiter.clone(),
                self.connection_timeout,
                self.max_connections,
            ));
        }

        self.signal_ready();

        let _ = self.shutdown_rx.recv().await;
        info!("shutdown signal received, stopping server");
        acceptors.abort_all();
        while acceptors.join_next().await.is_some() {}

        info!("server shutdown complete");
        Ok(())
    }
}

/// Accept loop for one inherited TCP listener (see `run_with_listeners`).
async fn accept_tcp_loop(
    listener: TcpListener,
    state: AppState,
    limiter: std::sync::Arc<tokio::sync::Semaphore>,
    timeout: std::time::Duration,
    max_connections: usize,
) {
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                debug!("new connection from {}", addr);
                match limiter.clone().try_acquire_owned() {
                    Ok(permit) => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(e) = handle_client(stream, state, timeout).await {
                                log_client_error("client", &e);
                            }
                        });
                    }
                    Err(_) => {
                        debug!(
                            "connection limit ({}) reached, dropping connection from {}",
                            max_connections, addr
                        );
                    }
                }
            }
            Err(e) => {
                error!("failed to accept connection: {}", e);
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

/// Accept loop for one inherited Unix listener (see `run_with_listeners`).
async fn accept_unix_loop(
    listener: tokio::net::UnixListener,
    state: AppState,
    limiter: std::sync::Arc<tokio::sync::Semaphore>,
    timeout: std::time::Duration,
    max_connections: usize,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => match limiter.clone().try_acquire_owned() {
                Ok(permit) => {
                    let state = state.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(e) = handle_unix_client(stream, state, timeout).await {
                            log_client_error("unix client", &e);
                        }
                    });
                }
                Err(_) => {
                    debug!(
                        "connection limit ({}) reached, dropping unix connection",
                        max_connections
                    );
                }
            },
            Err(e) => {
                error!("unix accept error: {}", e);
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

/// Log an error from a client connection. A client closing its socket
/// (connection reset / broken pipe / EOF) is routine for MPD clients, so those
/// are logged at debug; anything else is a genuine error.
fn log_client_error(kind: &str, e: &rmpd_core::error::RmpdError) {
    use std::io::ErrorKind;
    let benign = matches!(
        e,
        rmpd_core::error::RmpdError::Io(io)
            if matches!(
                io.kind(),
                ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::TimedOut
            )
    );
    if benign {
        debug!("{kind} disconnected: {e}");
    } else {
        error!("{kind} error: {e}");
    }
}

async fn handle_client(
    mut stream: TcpStream,
    state: AppState,
    timeout: std::time::Duration,
) -> Result<()> {
    // Enable TCP_NODELAY for low-latency responses (disable Nagle's algorithm)
    stream.set_nodelay(true)?;

    // Peer address, used to resolve `host_permissions` for this connection.
    // Best effort: an error here just means no host_permissions entry can
    // match, same as an unconfigured one.
    let peer_ip = stream.peer_addr().ok().map(|addr| addr.ip());

    // Send greeting
    stream
        .write_all(format!("OK MPD {PROTOCOL_VERSION}\n").as_bytes())
        .await?;

    let (reader, writer) = stream.into_split();
    handle_client_inner(
        tokio::io::BufReader::new(reader),
        writer,
        state,
        timeout,
        false,
        peer_ip,
    )
    .await
}

async fn handle_unix_client(
    mut stream: UnixStream,
    state: AppState,
    timeout: std::time::Duration,
) -> Result<()> {
    // Send greeting
    stream
        .write_all(format!("OK MPD {PROTOCOL_VERSION}\n").as_bytes())
        .await?;

    let (reader, writer) = stream.into_split();
    handle_client_inner(
        tokio::io::BufReader::new(reader),
        writer,
        state,
        timeout,
        true,
        None,
    )
    .await
}

async fn handle_client_inner(
    mut reader: tokio::io::BufReader<impl tokio::io::AsyncRead + Unpin>,
    mut writer: impl tokio::io::AsyncWrite + Unpin,
    state: AppState,
    timeout: std::time::Duration,
    is_local: bool,
    peer_ip: Option<std::net::IpAddr>,
) -> Result<()> {
    let mut line = String::new();

    // Subscribe to event bus for idle notifications
    let mut event_rx = state.event_bus.subscribe();

    // Per-client connection state
    let mut conn_state = crate::ConnectionState::new();
    // Mirrors MPD's Client::IsLocal(): true only for the Unix domain socket,
    // never for TCP (gates `config` and the `file://` line of `urlhandlers`).
    conn_state.is_local = is_local;
    // Resolve this connection's pre-auth permissions (see
    // `resolve_initial_permissions` for the local/host/default precedence
    // order); a subsequent successful `password` command replaces this set.
    let any_password_configured = state.password.is_some() || !state.passwords.is_empty();
    conn_state.permissions = crate::connection::resolve_initial_permissions(
        is_local,
        peer_ip,
        state.local_permissions.as_deref(),
        &state.host_permissions,
        state.default_permissions.as_deref(),
        any_password_configured,
    );

    // Track which partition this connection is in (see `partition` commands);
    // unregistered on every exit path in the cleanup below.
    if let Some(manager) = &state.partition_manager {
        manager.register_client(conn_state.id);
    }

    // Subsystems that changed but have not yet been reported to this client by
    // an `idle`. Like MPD's per-client idle flags it persists between `idle`
    // calls: an event outside one call's filter is held for a later call.
    let mut idle_pending: Vec<rmpd_core::event::Subsystem> = Vec::new();

    // Command batching state
    let mut batch_mode = false;
    let mut batch_ok_mode = false;
    let mut batch_commands: Vec<String> = Vec::new();
    let mut batch_bytes: usize = 0;

    let result: Result<()> = async {
        loop {
            line.clear();
            // Cap the reader with `take` so `line` can never grow past
            // `MAX_LINE_BYTES`, regardless of whether the client ever sends a
            // newline — bounding the allocation, not just checking it after.
            let bytes_read = match tokio::time::timeout(
                timeout,
                (&mut reader)
                    .take(MAX_LINE_BYTES as u64)
                    .read_line(&mut line),
            )
            .await
            {
                Ok(Ok(n)) => n,
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                    // Not UTF-8 (read_line consumed the line): answer with an
                    // ACK like any other unparseable line, abandoning a
                    // half-collected command list.
                    batch_mode = false;
                    batch_ok_mode = false;
                    batch_commands.clear();
                    batch_bytes = 0;
                    let response = Response::Text(ResponseBuilder::error(
                        ACK_ERROR_ARG,
                        0,
                        "",
                        "invalid UTF-8 in command line",
                    ));
                    write_response(&mut writer, response.as_bytes(), timeout).await?;
                    continue;
                }
                Ok(Err(e)) => return Err(e.into()),
                Err(_elapsed) => {
                    // Idle timeout: client connected but sent nothing for
                    // `timeout`. Disconnect as if it had closed the socket.
                    debug!("connection idle for {:?}, closing", timeout);
                    break;
                }
            };

            if bytes_read == 0 {
                // Connection closed
                break;
            }

            if bytes_read == MAX_LINE_BYTES && !line.ends_with('\n') {
                // Hit the cap without finding a terminator: reject and close
                // rather than keep waiting for a newline that would let the
                // client grow the buffer unbounded.
                let response = Response::Text(ResponseBuilder::error(
                    ACK_ERROR_ARG,
                    0,
                    "",
                    "Line too long",
                ));
                write_response(&mut writer, response.as_bytes(), timeout).await?;
                break;
            }

            let stripped = line.trim_end();
            if !stripped
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase())
            {
                // MPD closes the connection immediately on any line that doesn't
                // start with a lowercase ASCII letter — empty lines, leading
                // whitespace, stray HTTP probes, etc. (Client::ProcessLine's
                // IsLowerAlphaASCII check; no ACK is sent for this).
                debug!("malformed command line, closing connection: {:?}", stripped);
                break;
            }

            if batch_mode && (stripped == "idle" || stripped == "noidle") {
                // MPD: idle/noidle are async commands that can't be used inside a
                // command list; the connection is closed immediately with no ACK
                // (Client::ProcessLine's IsAsyncCommmand check).
                debug!("async command {stripped:?} not allowed inside command list, closing");
                break;
            }

            let trimmed = stripped;
            if trimmed.starts_with("password ") || trimmed == "password" {
                debug!("received command: password ***");
            } else {
                debug!("received command: {}", trimmed);
            }

            let response = match parse_command(trimmed) {
                Ok(Command::CommandListBegin) if !batch_mode => {
                    batch_mode = true;
                    batch_ok_mode = false;
                    batch_commands.clear();
                    batch_bytes = 0;
                    continue; // Don't send response yet
                }
                Ok(Command::CommandListOkBegin) if !batch_mode => {
                    batch_mode = true;
                    batch_ok_mode = true;
                    batch_commands.clear();
                    batch_bytes = 0;
                    continue; // Don't send response yet
                }
                Ok(Command::CommandListEnd) => {
                    if !batch_mode {
                        // Real MPD has no dedicated "not in list" error:
                        // `command_list_end` isn't in the `commands[]` table, so
                        // outside a list it's looked up like any other name and
                        // reported as unknown, same as a typo'd command.
                        Response::Text(ResponseBuilder::error(
                            ACK_ERROR_UNKNOWN,
                            0,
                            "",
                            "unknown command \"command_list_end\"",
                        ))
                    } else {
                        let (response, should_close) = execute_command_list(
                            &batch_commands,
                            &state,
                            &mut conn_state,
                            batch_ok_mode,
                        )
                        .await;
                        batch_mode = false;
                        batch_ok_mode = false;
                        batch_commands.clear();
                        batch_bytes = 0;
                        if should_close {
                            // `close` ran inside the list: send whatever partial
                            // output preceded it, then drop the connection —
                            // there's no final "OK" for a list that never
                            // finished (matches MPD's `CommandResult::FINISH`).
                            write_response(&mut writer, response.as_bytes(), timeout).await?;
                            break;
                        }
                        response
                    }
                }
                Ok(Command::Idle { subsystems }) if !batch_mode => {
                    // idle bypasses handle_command's generic permission check
                    // because it needs raw reader/event_rx access for long-poll;
                    // enforce the same PERMISSION_READ MPD requires here.
                    if !conn_state.has_permission(crate::connection::PERMISSION_READ) {
                        Response::Text(ResponseBuilder::error(
                            ACK_ERROR_PERMISSION,
                            0,
                            "idle",
                            "you don't have permission for \"idle\"",
                        ))
                    } else if let Some(bad) =
                        subsystems.iter().find(|s| subsystem_from_str(s).is_none())
                    {
                        // MPD (since 0.19): reject an unrecognized idle event
                        // name with ACK_ERROR_ARG instead of silently ignoring it.
                        Response::Text(ResponseBuilder::error(
                            ACK_ERROR_ARG,
                            0,
                            "idle",
                            &format!("Unrecognized idle event: {bad}"),
                        ))
                    } else {
                        match handle_idle(
                            &mut reader,
                            &mut event_rx,
                            &mut idle_pending,
                            conn_state.subscribed_channels(),
                            &subsystems,
                            timeout,
                        )
                        .await
                        {
                            IdleOutcome::Reply(resp) => Response::Text(resp),
                            IdleOutcome::Close => break,
                        }
                    }
                }
                _ if batch_mode => {
                    // Accumulate the raw line, capped so an unterminated
                    // command list can't grow `batch_commands` without bound.
                    // Lines that fail to parse are queued too: MPD only reports
                    // them when execution reaches them, with their own
                    // `[code@index]`, after running (and answering) the earlier
                    // commands and without running any later one.
                    if batch_bytes + trimmed.len() > state.max_command_list_size {
                        // The client is still streaming the rest of the list;
                        // keeping the connection would execute its remaining
                        // lines as standalone commands. MPD
                        // (Client::ProcessLine) closes the client instead.
                        warn!(
                            "command list exceeds max_command_list_size ({} bytes); closing connection",
                            state.max_command_list_size
                        );
                        let ack = ResponseBuilder::error(
                            ACK_ERROR_ARG,
                            0,
                            "command_list",
                            "command list too large",
                        );
                        write_response(&mut writer, ack.as_bytes(), timeout).await?;
                        break;
                    } else {
                        batch_bytes += trimmed.len();
                        batch_commands.push(trimmed.to_string());
                        continue; // Don't send response yet
                    }
                }
                Ok(Command::NoIdle) => {
                    // `noidle` received while NOT in idle mode. This happens when an
                    // idle event was already delivered (flushing `changed: …\nOK\n`)
                    // before the client's racing `noidle` arrived. Per MPD's
                    // Client::ProcessLine, the server writes NOTHING in this case —
                    // the client already received the full idle response. Emitting an
                    // extra `OK` here would desync the stream (clients like rmpc then
                    // report `Expected 'OK' but got '<value>'`).
                    Response::Text(String::new())
                }
                Ok(Command::Close) => {
                    // Close: terminate the connection immediately (per MPD spec)
                    break;
                }
                Ok(cmd) => handle_command(cmd, &state, &mut conn_state).await,
                Err(e) => Response::Text(parse_error_to_ack(trimmed, &e, 0, &conn_state)),
            };

            let response_bytes = response.as_bytes();
            if response_bytes.len() > state.max_output_buffer_size {
                // MPD closes a client whose queued output exceeds
                // max_output_buffer_size (Client::Write) rather than growing
                // its output buffer without bound. rmpd builds each response
                // fully in memory before writing it instead of truly
                // streaming it, so this approximates that accounting: the
                // one response about to be flushed is treated as the
                // "pending output".
                warn!(
                    "response of {} bytes exceeds max_output_buffer_size ({} bytes); closing connection",
                    response_bytes.len(),
                    state.max_output_buffer_size
                );
                break;
            }
            write_response(&mut writer, response_bytes, timeout).await?;
        }
        Ok(())
    }
    .await;

    // Cleanup: unregister any channel subscriptions when connection closes,
    // on every exit path (normal close, malformed line, timeout, or an I/O
    // error propagated from a read/write above) so an abrupt disconnect
    // never leaves a stale subscriber_counts entry in the MessageBroker.
    if let Some(manager) = &state.partition_manager {
        manager.unregister_client(conn_state.id);
    }
    let sid = crate::commands::messaging::subscriber_id(&conn_state);
    for channel in conn_state.subscribed_channels() {
        state
            .message_broker
            .unregister_subscriber(channel, sid)
            .await;
    }
    result
}

/// Write and flush one response, giving up after `timeout`.
///
/// A client that requests a large response and then stops reading would
/// otherwise park its task, and its connection permit, in `write_all`
/// forever (the idle timeout only covers reads). Expiry is reported as a
/// `TimedOut` I/O error, which closes the connection.
async fn write_response(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    bytes: &[u8],
    timeout: std::time::Duration,
) -> Result<()> {
    let write = async {
        writer.write_all(bytes).await?;
        // Flush immediately to ensure low latency
        writer.flush().await
    };
    match tokio::time::timeout(timeout, write).await {
        Ok(result) => Ok(result?),
        Err(_elapsed) => Err(RmpdError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("client did not read its response within {timeout:?}"),
        ))),
    }
}

fn push_text(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(s.as_bytes());
}

/// Wrap a command list's accumulated output: only lists that contained a
/// binary reply are sent as raw bytes; the rest stay valid UTF-8 text.
fn finish_list(buf: Vec<u8>, binary: bool) -> Response {
    if binary {
        Response::Binary(buf)
    } else {
        Response::Text(String::from_utf8(buf).expect("text-only list output is UTF-8"))
    }
}

async fn execute_command_list(
    commands: &[String],
    state: &AppState,
    conn_state: &mut crate::ConnectionState,
    ok_mode: bool,
) -> (Response, bool) {
    let mut response: Vec<u8> = Vec::new();
    // Set once an `albumart`/`readpicture` reply was appended: the output is
    // then no longer guaranteed UTF-8.
    let mut binary = false;

    for (index, cmd_str) in commands.iter().enumerate() {
        match parse_command(cmd_str) {
            Ok(Command::Idle { .. }) => {
                push_text(
                    &mut response,
                    &ResponseBuilder::error(
                        5,
                        index as i32,
                        "idle",
                        "cannot be used inside a command list",
                    ),
                );
                return (finish_list(response, binary), false);
            }
            Ok(Command::NoIdle) => {
                // Silently ignore noidle inside command list
                continue;
            }
            Ok(Command::Close) => {
                // MPD terminates the connection immediately when `close` runs
                // inside a command list (`CommandResult::FINISH` short-circuits
                // `ProcessCommandList`), emitting no further list output; the
                // real `handle_command` dispatch for `Close` is unreachable by
                // design, so it must never receive it here.
                return (finish_list(response, binary), true);
            }
            Ok(
                Command::CommandListBegin | Command::CommandListOkBegin | Command::CommandListEnd,
            ) => {
                // None of these are in MPD's `commands[]` table either — the
                // top level treats them specially only when *not* already
                // inside a list (`Client::ProcessLine` appends every other
                // line verbatim once a list is active, with no nesting
                // check). Encountered here, they're looked up like any
                // other name and reported as unknown, aborting the list.
                let name = cmd_str.split_whitespace().next().unwrap_or(cmd_str);
                push_text(
                    &mut response,
                    &ResponseBuilder::error(
                        5,
                        index as i32,
                        "",
                        &format!("unknown command \"{name}\""),
                    ),
                );
                return (finish_list(response, binary), false);
            }
            Ok(cmd) => {
                let cmd_response = handle_command(cmd, state, conn_state).await;
                // Binary replies (`albumart`, `readpicture`) are allowed in a
                // list, as in MPD: the body is spliced in like text output.
                let cmd_response_str = match cmd_response {
                    Response::Text(s) => s,
                    Response::Binary(b) => {
                        binary = true;
                        let body = b.strip_suffix(b"OK\n").unwrap_or(&b);
                        response.extend_from_slice(body);
                        if ok_mode {
                            push_text(&mut response, "list_OK\n");
                        }
                        if response.len() > state.max_output_buffer_size {
                            warn!(
                                "command list response exceeds max_output_buffer_size ({} bytes); closing connection",
                                state.max_output_buffer_size
                            );
                            return (Response::Text(String::new()), true);
                        }
                        continue;
                    }
                };

                // Check for errors: re-emit ACK with the correct command-list index
                if cmd_response_str.starts_with("ACK [") {
                    // In ok_mode, flush accumulated response (list_OK for prior cmds) THEN the ACK.
                    // MPD emits list_OK for each successful cmd before the error.
                    // The 'response' already contains list_OKs for prior cmds, so
                    // we just append the fixed ACK to it and return.
                    //
                    // Parse: ACK [{code}@{old_idx}] {cmd} msg
                    // Rebuild with actual `index` as the command-list position.
                    let fixed = if let Some(at_pos) = cmd_response_str.find('@') {
                        if let Some(bracket_end) = cmd_response_str.find(']') {
                            // code_part is text between '[' and '@'
                            let code_part = &cmd_response_str[5..at_pos]; // after "ACK ["
                            // rest starts AFTER ']' (skip the ']' itself)
                            let rest = &cmd_response_str[bracket_end + 1..];
                            format!("ACK [{}@{}]{}", code_part, index, rest)
                        } else {
                            cmd_response_str.clone()
                        }
                    } else {
                        cmd_response_str.clone()
                    };
                    push_text(&mut response, &fixed);
                    return (finish_list(response, binary), false);
                }

                // Successful command: append response body (strip trailing "OK\n") to buffer
                let body = cmd_response_str
                    .strip_suffix("OK\n")
                    .unwrap_or(&cmd_response_str);
                push_text(&mut response, body);

                if ok_mode {
                    // In OK mode, append list_OK after each successful command
                    push_text(&mut response, "list_OK\n");
                }

                // Bound the accumulated output like MPD bounds a client's
                // output buffer (Client::Write closes the client once it
                // exceeds max_output_buffer_size). Without this a list that
                // repeats a large listing grows `response` without limit.
                if response.len() > state.max_output_buffer_size {
                    warn!(
                        "command list response exceeds max_output_buffer_size ({} bytes); closing connection",
                        state.max_output_buffer_size
                    );
                    return (Response::Text(String::new()), true);
                }
            }
            Err(e) => {
                // Unparseable line: report it at its own index, after the
                // output of the commands that already ran.
                push_text(
                    &mut response,
                    &parse_error_to_ack(cmd_str, &e, index as i32, conn_state),
                );
                return (finish_list(response, binary), false);
            }
        }
    }

    // All commands succeeded
    push_text(&mut response, "OK\n");
    (finish_list(response, binary), false)
}

/// How an `idle` ended.
enum IdleOutcome {
    /// Send this reply (`changed:` lines plus `OK`, or a bare `OK` for `noidle`).
    Reply(String),
    /// Close the connection: EOF, an I/O error, or a client that sent
    /// something other than `noidle` while idle.
    Close,
}

const ALL_SUBSYSTEMS: [rmpd_core::event::Subsystem; 14] = {
    use rmpd_core::event::Subsystem;
    [
        Subsystem::Database,
        Subsystem::Update,
        Subsystem::StoredPlaylist,
        Subsystem::Playlist,
        Subsystem::Player,
        Subsystem::Mixer,
        Subsystem::Output,
        Subsystem::Options,
        Subsystem::Partition,
        Subsystem::Sticker,
        Subsystem::Subscription,
        Subsystem::Message,
        Subsystem::Neighbor,
        Subsystem::Mount,
    ]
};

/// Record the outcome of one `event_rx` receive in the pending set.
/// Returns `false` when the event channel is closed.
fn note_event(
    pending: &mut Vec<rmpd_core::event::Subsystem>,
    channels: &[String],
    received: std::result::Result<rmpd_core::event::Event, broadcast::error::RecvError>,
) -> bool {
    use broadcast::error::RecvError;
    match received {
        Ok(event) => {
            debug!("idle received event: {:?}", event);
            // MPD only wakes `message` listeners subscribed to the channel.
            if let rmpd_core::event::Event::MessageReceived(channel) = &event
                && !channels.contains(channel)
            {
                return true;
            }
            for s in event.subsystems() {
                if !pending.contains(s) {
                    pending.push(*s);
                }
            }
            true
        }
        Err(RecvError::Lagged(skipped)) => {
            // The channel overflowed; we no longer know exactly which
            // subsystems changed, so every one of them counts as changed.
            debug!("idle: channel lagged, skipped {} messages", skipped);
            for s in ALL_SUBSYSTEMS {
                if !pending.contains(&s) {
                    pending.push(s);
                }
            }
            true
        }
        Err(RecvError::Closed) => false,
    }
}

/// Move everything already queued on the event channel into `pending`.
fn drain_events(
    pending: &mut Vec<rmpd_core::event::Subsystem>,
    channels: &[String],
    event_rx: &mut broadcast::Receiver<rmpd_core::event::Event>,
) {
    use broadcast::error::TryRecvError;
    loop {
        match event_rx.try_recv() {
            Ok(event) => {
                note_event(pending, channels, Ok(event));
            }
            Err(TryRecvError::Lagged(n)) => {
                note_event(
                    pending,
                    channels,
                    Err(broadcast::error::RecvError::Lagged(n)),
                );
            }
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
}

/// Remove the pending subsystems selected by `filter` (all of them when it is
/// empty) and format them as an idle reply. Subsystems outside the filter stay
/// pending for a later `idle`. `None` when nothing selected has changed.
fn take_pending(
    pending: &mut Vec<rmpd_core::event::Subsystem>,
    filter: &[rmpd_core::event::Subsystem],
) -> Option<String> {
    let mut resp = String::new();
    pending.retain(|s| {
        if filter.is_empty() || filter.contains(s) {
            resp.push_str("changed: ");
            resp.push_str(subsystem_to_string(*s));
            resp.push('\n');
            false
        } else {
            true
        }
    });
    if resp.is_empty() {
        None
    } else {
        resp.push_str("OK\n");
        Some(resp)
    }
}

/// Run one `idle`: wait until a watched subsystem has changed (reporting it
/// and clearing it from `pending`) or the client sends `noidle`.
///
/// `pending` is the connection's set of unreported changes, kept across calls
/// so events outside this call's `subsystems` filter are not lost (MPD's
/// per-client idle flags). Any line other than `noidle` closes the connection,
/// as in MPD.
async fn handle_idle(
    reader: &mut tokio::io::BufReader<impl tokio::io::AsyncRead + Unpin>,
    event_rx: &mut broadcast::Receiver<rmpd_core::event::Event>,
    pending: &mut Vec<rmpd_core::event::Subsystem>,
    channels: &[String],
    subsystems: &[String],
    timeout: std::time::Duration,
) -> IdleOutcome {
    // Convert string subsystems to enum; empty means "all"
    let filter: Vec<rmpd_core::event::Subsystem> = subsystems
        .iter()
        .filter_map(|s| subsystem_from_str(s))
        .collect();

    // Changes since the last idle (or since the connection began).
    drain_events(pending, channels, event_rx);
    if let Some(resp) = take_pending(pending, &filter) {
        return IdleOutcome::Reply(resp);
    }

    loop {
        tokio::select! {
            event_result = event_rx.recv() => {
                // MPD accumulates every pending change and reports them all
                // in one reply ("lists all changed systems in a line",
                // protocol.rst command_idle), so also take what is queued.
                if !note_event(pending, channels, event_result) {
                    debug!("idle: event channel closed");
                    return IdleOutcome::Close;
                }
                drain_events(pending, channels, event_rx);
                if let Some(resp) = take_pending(pending, &filter) {
                    debug!("idle returning: {:?}", resp);
                    return IdleOutcome::Reply(resp);
                }
            }
            // `fill_buf` only waits for input and consumes none, so a
            // half-received `noidle` is never lost when an event wins the race.
            readable = reader.fill_buf() => {
                match readable {
                    Ok(buf) if !buf.is_empty() => {}
                    // EOF or read error
                    _ => return IdleOutcome::Close,
                }
                let mut line = String::new();
                let read = tokio::time::timeout(
                    timeout,
                    (&mut *reader).take(MAX_LINE_BYTES as u64).read_line(&mut line),
                )
                .await;
                return match read {
                    Ok(Ok(n)) if n > 0 && line.trim_end() == "noidle" => {
                        IdleOutcome::Reply("OK\n".to_owned())
                    }
                    _ => {
                        // Log only the command name: the arguments may be a
                        // `password`.
                        debug!(
                            "command {:?} received during idle, closing",
                            line.split_whitespace().next().unwrap_or("")
                        );
                        IdleOutcome::Close
                    }
                };
            }
        }
    }
}

fn subsystem_to_string(subsystem: rmpd_core::event::Subsystem) -> &'static str {
    use rmpd_core::event::Subsystem;
    match subsystem {
        Subsystem::Database => "database",
        Subsystem::Update => "update",
        Subsystem::StoredPlaylist => "stored_playlist",
        Subsystem::Playlist => "playlist",
        Subsystem::Player => "player",
        Subsystem::Mixer => "mixer",
        Subsystem::Output => "output",
        Subsystem::Options => "options",
        Subsystem::Partition => "partition",
        Subsystem::Sticker => "sticker",
        Subsystem::Subscription => "subscription",
        Subsystem::Message => "message",
        Subsystem::Neighbor => "neighbor",
        Subsystem::Mount => "mount",
    }
}

fn subsystem_from_str(s: &str) -> Option<rmpd_core::event::Subsystem> {
    use rmpd_core::event::Subsystem;
    match s.to_lowercase().as_str() {
        "database" => Some(Subsystem::Database),
        "update" => Some(Subsystem::Update),
        "stored_playlist" => Some(Subsystem::StoredPlaylist),
        "playlist" => Some(Subsystem::Playlist),
        "player" => Some(Subsystem::Player),
        "mixer" => Some(Subsystem::Mixer),
        "output" => Some(Subsystem::Output),
        "options" => Some(Subsystem::Options),
        "partition" => Some(Subsystem::Partition),
        "sticker" => Some(Subsystem::Sticker),
        "subscription" => Some(Subsystem::Subscription),
        "message" => Some(Subsystem::Message),
        "neighbor" => Some(Subsystem::Neighbor),
        "mount" => Some(Subsystem::Mount),
        _ => None,
    }
}

async fn handle_command(
    cmd: Command,
    state: &AppState,
    conn_state: &mut crate::ConnectionState,
) -> Response {
    // Pick up a partition deletion made by another connection.
    partition::sync_client_partition(state, conn_state).await;

    // Enforce permissions. PERMISSION_NONE commands always pass.
    // ArgError/UnknownSubcmd carry no permission of their own: look up the
    // real command's, so an unprivileged client gets the permission error
    // (as MPD) instead of an argument error revealing admin command shapes.
    let (name, required) = match &cmd {
        Command::ArgError(name, ..) | Command::UnknownSubcmd(name, _) => (
            name.as_str(),
            crate::parser::command_permission_by_name(name)
                .unwrap_or_else(|| cmd.command_required_permission()),
        ),
        _ => (cmd.command_name(), cmd.command_required_permission()),
    };
    if !conn_state.has_permission(required) {
        return Response::Text(ResponseBuilder::error(
            ACK_ERROR_PERMISSION,
            0,
            name,
            &format!("you don't have permission for \"{}\"", name),
        ));
    }

    // Commands whose output contains song blocks, to which the client's
    // `tagtypes` mask applies.
    let prints_songs = matches!(
        cmd,
        Command::CurrentSong
            | Command::PlaylistInfo { .. }
            | Command::Playlist
            | Command::PlChanges { .. }
            | Command::PlaylistId { .. }
            | Command::PlaylistFind { .. }
            | Command::PlaylistSearch { .. }
            | Command::Find { .. }
            | Command::Search { .. }
            | Command::LsInfo { .. }
            | Command::ListAllInfo { .. }
            | Command::ListPlaylistInfo { .. }
            | Command::SearchPlaylist { .. }
    );

    // Special handling for binary commands
    match cmd {
        Command::AlbumArt { uri, offset } => {
            return database::handle_albumart_command(
                state,
                &uri,
                offset,
                conn_state.binary_limit as usize,
            )
            .await;
        }
        Command::ReadPicture { uri, offset } => {
            return database::handle_readpicture_command(
                state,
                &uri,
                offset,
                conn_state.binary_limit as usize,
            )
            .await;
        }
        _ => {}
    }

    // All other commands return text responses
    let response_str = match cmd {
        Command::Ping => ResponseBuilder::new().ok(),
        Command::Close => {
            // Close is handled in the accept loop; this branch is unreachable
            // but kept so the match is exhaustive.
            unreachable!("Close is handled before dispatch")
        }
        Command::Commands => reflection::handle_commands_command(conn_state).await,
        Command::NotCommands => reflection::handle_notcommands_command(conn_state).await,
        Command::TagTypes { subcommand } => {
            reflection::handle_tagtypes_command(conn_state, subcommand).await
        }
        Command::UrlHandlers => reflection::handle_urlhandlers_command(conn_state).await,
        Command::Decoders => reflection::handle_decoders_command().await,
        Command::StringNormalization { subcommand } => {
            reflection::handle_stringnormalization_command(conn_state, subcommand).await
        }
        Command::Status => {
            let mut status = {
                let mut guard = state.status.write().await;
                // Sync status.state with atomic_state WHILE holding the lock
                // This prevents race conditions between reading atomic_state and writing to status
                guard.state = rmpd_core::state::PlayerState::from_atomic(
                    state
                        .atomic_state
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                guard.clone()
            };
            // Compute elapsed LIVE at query time from the engine's
            // lock-free played-frames counter, instead of trusting the
            // cached value from the last periodic PositionChanged event
            // (which can be stale by up to that throttle interval). Falls
            // back to the cached value when nothing is loaded/playing.
            if status.state != rmpd_core::state::PlayerState::Stop
                && let Some(live) = state.engine.read().await.get_elapsed_live()
            {
                status.elapsed = Some(live);
            }

            let last_loaded_playlist = state.queue.read().await.last_loaded_playlist().to_string();
            // Volume comes from the active mixer (hardware level, or omitted
            // when every output has `mixer_type = none`).
            let volume = options::current_volume(state).await;
            if let Some(v) = volume {
                status.volume = v;
            }
            let mut resp = ResponseBuilder::new();
            resp.status_with_volume(
                &status,
                &conn_state.current_partition,
                &last_loaded_playlist,
                volume.is_some(),
            );
            resp.ok()
        }
        Command::Stats => {
            // Get stats from database if available
            let (songs, artists, albums, db_playtime, db_update) =
                if let Some(pool) = state.db_pool.clone() {
                    // Pool checkout and the aggregate query are blocking
                    // SQLite work: keep them off the async runtime threads.
                    tokio::task::spawn_blocking(move || {
                        match rmpd_library::Database::from_pool(&pool) {
                            Ok(db) => db.get_stats().unwrap_or((0, 0, 0, 0, 0)),
                            Err(_) => (0, 0, 0, 0, 0),
                        }
                    })
                    .await
                    .unwrap_or((0, 0, 0, 0, 0))
                } else {
                    (0, 0, 0, 0, 0)
                };

            // Calculate uptime in seconds
            let uptime = state.start_time.elapsed().as_secs();

            // Audio actually played since startup (MPD `total_play_time`),
            // rounded to whole seconds like `std::lround` in Stats.cxx.
            let playtime = state
                .engine
                .read()
                .await
                .total_play_time()
                .as_secs_f64()
                .round() as u64;

            let stats = Stats {
                artists,
                albums,
                songs,
                uptime,
                db_playtime,
                db_update,
                playtime,
            };

            let mut resp = ResponseBuilder::new();
            resp.stats(&stats);
            resp.ok()
        }
        Command::ClearError => {
            // Clear the error field in status
            state.status.write().await.error = None;
            ResponseBuilder::new().ok()
        }
        Command::Update { path } => {
            database::handle_update_command(state, path.as_deref(), false).await
        }
        Command::Rescan { path } => {
            database::handle_update_command(state, path.as_deref(), true).await
        }
        Command::Find {
            filters,
            sort,
            window,
        } => database::handle_find_command(state, &filters, sort.as_deref(), window).await,
        Command::Search {
            filters,
            sort,
            window,
        } => database::handle_search_command(state, &filters, sort.as_deref(), window).await,
        Command::List {
            tag,
            filters,
            groups,
            window,
        } => database::handle_list_command(state, &tag, &filters, &groups, window).await,
        Command::Count { filters, group } => {
            database::handle_count_command(state, &filters, group.as_deref()).await
        }
        Command::ListAll { path } => database::handle_listall_command(state, path.as_deref()).await,
        Command::ListAllInfo { path } => {
            database::handle_listallinfo_command(state, path.as_deref()).await
        }
        Command::LsInfo { path } => database::handle_lsinfo_command(state, path.as_deref()).await,
        Command::CurrentSong => database::handle_currentsong_command(state).await,
        Command::PlaylistInfo { range } => queue::handle_playlistinfo_command(state, range).await,
        Command::Playlist => {
            // Deprecated, same as playlistinfo without range
            queue::handle_playlistinfo_command(state, None).await
        }
        Command::PlChanges { version, range } => {
            queue::handle_plchanges_command(state, version, range).await
        }
        Command::PlChangesPosId { version, range } => {
            queue::handle_plchangesposid_command(state, version, range).await
        }
        Command::PlaylistFind {
            filters,
            sort,
            window,
        } => queue::handle_playlistfind_command(state, &filters, sort.as_deref(), window).await,
        Command::PlaylistSearch {
            filters,
            sort,
            window,
        } => queue::handle_playlistsearch_command(state, &filters, sort.as_deref(), window).await,
        // Playback commands
        Command::Play { position } => playback::handle_play_command(state, position).await,
        Command::Pause { state: pause_state } => {
            playback::handle_pause_command(state, pause_state).await
        }
        Command::Stop => playback::handle_stop_command(state).await,
        Command::Next => playback::handle_next_command(state).await,
        Command::Previous => playback::handle_previous_command(state).await,
        Command::Seek { position, time } => {
            playback::handle_seek_command(state, position, time).await
        }
        Command::SeekId { id, time } => playback::handle_seekid_command(state, id, time).await,
        Command::SeekCur { time, relative } => {
            playback::handle_seekcur_command(state, time, relative).await
        }
        Command::SetVol { volume } => options::handle_setvol_command(state, volume).await,
        Command::Add { uri, position } => queue::handle_add_command(state, &uri, position).await,
        Command::Clear => queue::handle_clear_command(state).await,
        Command::Delete { target } => queue::handle_delete_command(state, target).await,
        Command::DeleteId { id } => queue::handle_deleteid_command(state, id).await,
        Command::AddId { uri, position } => {
            queue::handle_addid_command(state, &uri, position).await
        }
        Command::PlayId { id } => queue::handle_playid_command(state, id).await,
        Command::MoveId { id, to } => queue::handle_moveid_command(state, id, to).await,
        Command::Swap { pos1, pos2 } => queue::handle_swap_command(state, pos1, pos2).await,
        Command::SwapId { id1, id2 } => queue::handle_swapid_command(state, id1, id2).await,
        Command::Move { from, to } => queue::handle_move_command(state, from, to).await,
        Command::Shuffle { range } => queue::handle_shuffle_command(state, range).await,
        Command::PlaylistId { id } => queue::handle_playlistid_command(state, id).await,
        Command::Password { password } => {
            connection::handle_password_command(state, conn_state, &password).await
        }
        Command::AlbumArt { .. } | Command::ReadPicture { .. } => {
            // Already handled at the beginning of the function
            unreachable!()
        }
        Command::Unknown(cmd) => ResponseBuilder::error(
            ACK_ERROR_UNKNOWN,
            0,
            "",
            &format!("unknown command {:?}", cmd),
        ),
        Command::UnknownSubcmd(main_cmd, _sub) => ResponseBuilder::error(
            crate::commands::utils::ACK_ERROR_ARG,
            0,
            &main_cmd,
            "Unknown sub command",
        ),
        Command::ArgError(cmd, msg, _raw) => {
            ResponseBuilder::error(crate::commands::utils::ACK_ERROR_ARG, 0, &cmd, &msg)
        }
        Command::Repeat { enabled } => options::handle_repeat_command(state, enabled).await,
        Command::Random { enabled } => options::handle_random_command(state, enabled).await,
        Command::Single { mode } => options::handle_single_command(state, &mode).await,
        Command::Consume { mode } => options::handle_consume_command(state, &mode).await,
        Command::Crossfade { seconds } => options::handle_crossfade_command(state, seconds).await,
        Command::Volume { change } => options::handle_volume_command(state, change).await,
        Command::GetVol => {
            let mut resp = ResponseBuilder::new();
            if let Some(volume) = options::current_volume(state).await {
                resp.field("volume", volume.to_string());
            }
            resp.ok()
        }
        Command::ReplayGainMode { mode } => {
            options::handle_replaygain_mode_command(state, &mode).await
        }
        Command::ReplayGainStatus => options::handle_replaygain_status_command(state).await,
        Command::BinaryLimit { size } => {
            // MPD (ClientCommands.cxx handle_binary_limit): rejects sizes
            // below 64 bytes with "Value too small".
            if size < 64 {
                ResponseBuilder::error(ACK_ERROR_ARG, 0, "binarylimit", "Value too small")
            } else {
                conn_state.binary_limit = size;
                ResponseBuilder::new().ok()
            }
        }
        Command::Protocol { subcommand } => {
            reflection::handle_protocol_command(conn_state, subcommand).await
        }
        // Stored playlists
        Command::Save { name, mode } => playlists::handle_save_command(state, &name, mode).await,
        Command::Load {
            name,
            range,
            position,
        } => playlists::handle_load_command(state, &name, range, position).await,
        Command::ListPlaylists => playlists::handle_listplaylists_command(state).await,
        Command::ListPlaylist { name, range } => {
            playlists::handle_listplaylist_command(state, &name, range).await
        }
        Command::ListPlaylistInfo { name, range } => {
            playlists::handle_listplaylistinfo_command(state, &name, range).await
        }
        Command::PlaylistAdd {
            name,
            uri,
            position,
        } => playlists::handle_playlistadd_command(state, &name, &uri, position).await,
        Command::PlaylistClear { name } => {
            playlists::handle_playlistclear_command(state, &name).await
        }
        Command::PlaylistDelete { name, range } => {
            playlists::handle_playlistdelete_command(state, &name, range).await
        }
        Command::PlaylistMove { name, from, to } => {
            playlists::handle_playlistmove_command(state, &name, from, to).await
        }
        Command::Rm { name } => playlists::handle_rm_command(state, &name).await,
        Command::Rename { from, to } => playlists::handle_rename_command(state, &from, &to).await,
        Command::SearchPlaylist {
            name,
            filters,
            window,
        } => playlists::handle_searchplaylist_command(state, &name, &filters, window).await,
        Command::PlaylistLength { name } => {
            playlists::handle_playlistlength_command(state, &name).await
        }
        // Output control
        Command::Outputs => {
            outputs::handle_outputs_command(state, &conn_state.current_partition).await
        }
        Command::EnableOutput { id } => {
            outputs::handle_enableoutput_command(state, &conn_state.current_partition, id).await
        }
        Command::DisableOutput { id } => {
            outputs::handle_disableoutput_command(state, &conn_state.current_partition, id).await
        }
        Command::ToggleOutput { id } => {
            outputs::handle_toggleoutput_command(state, &conn_state.current_partition, id).await
        }
        Command::OutputSet { id, name, value } => {
            outputs::handle_outputset_command(
                state,
                &conn_state.current_partition,
                id,
                &name,
                &value,
            )
            .await
        }
        // Advanced database
        Command::SearchAdd {
            filters,
            sort,
            window,
            position,
        } => {
            database::handle_searchadd_command(state, &filters, sort.as_deref(), window, position)
                .await
        }
        Command::SearchAddPl {
            name,
            filters,
            sort,
            window,
            position,
        } => {
            playlists::handle_searchaddpl_command(
                state,
                &name,
                &filters,
                sort.as_deref(),
                window,
                position,
            )
            .await
        }
        Command::FindAdd {
            filters,
            sort,
            window,
            position,
        } => {
            database::handle_findadd_command(state, &filters, sort.as_deref(), window, position)
                .await
        }
        Command::ListFiles { uri } => {
            database::handle_listfiles_command(state, uri.as_deref()).await
        }
        Command::SearchCount { filters, group } => {
            database::handle_searchcount_command(state, &filters, group.as_deref()).await
        }
        Command::GetFingerprint { uri } => {
            fingerprint::handle_getfingerprint_command(state, &uri).await
        }
        Command::ReadComments { uri } => database::handle_readcomments_command(state, &uri).await,
        // Stickers
        Command::StickerGet {
            sticker_type,
            uri,
            name,
        } => stickers::handle_sticker_get_command(state, &sticker_type, &uri, &name).await,
        Command::StickerSet {
            sticker_type,
            uri,
            name,
            value,
        } => stickers::handle_sticker_set_command(state, &sticker_type, &uri, &name, &value).await,
        Command::StickerDelete {
            sticker_type,
            uri,
            name,
        } => {
            stickers::handle_sticker_delete_command(state, &sticker_type, &uri, name.as_deref())
                .await
        }
        Command::StickerList { sticker_type, uri } => {
            stickers::handle_sticker_list_command(state, &sticker_type, &uri).await
        }
        Command::StickerFind {
            sticker_type,
            uri,
            name,
            value,
            sort,
            window,
        } => {
            stickers::handle_sticker_find_command(
                state,
                &sticker_type,
                &uri,
                &name,
                value.as_deref(),
                sort.as_deref(),
                window,
            )
            .await
        }
        Command::StickerInc {
            sticker_type,
            uri,
            name,
            delta,
        } => stickers::handle_sticker_inc_command(state, &sticker_type, &uri, &name, delta).await,
        Command::StickerDec {
            sticker_type,
            uri,
            name,
            delta,
        } => stickers::handle_sticker_dec_command(state, &sticker_type, &uri, &name, delta).await,
        Command::StickerInvalid { sticker_type } => {
            stickers::handle_sticker_invalid_command(&sticker_type)
        }
        Command::StickerNames => stickers::handle_sticker_names_command(state).await,
        Command::StickerTypes => stickers::handle_sticker_types_command().await,
        Command::StickerNamesTypes { sticker_type } => {
            stickers::handle_sticker_namestypes_command(state, sticker_type.as_deref()).await
        }
        // Partitions
        Command::Partition { name } => {
            partition::handle_partition_command(state, conn_state, &name).await
        }
        Command::ListPartitions => partition::handle_listpartitions_command(state).await,
        Command::NewPartition { name } => {
            partition::handle_newpartition_command(state, &name).await
        }
        Command::DelPartition { name } => {
            partition::handle_delpartition_command(state, &name).await
        }
        Command::MoveOutput { name } => {
            partition::handle_moveoutput_command(state, conn_state, &name).await
        }
        // Mounts
        Command::Mount { path, uri } => storage::handle_mount_command(state, &path, &uri).await,
        Command::Unmount { path } => storage::handle_unmount_command(state, &path).await,
        Command::ListMounts => storage::handle_listmounts_command(state).await,
        Command::ListNeighbors => storage::handle_listneighbors_command(state).await,
        // Client messaging
        Command::Subscribe { channel } => {
            messaging::handle_subscribe_command(state, conn_state, &channel).await
        }
        Command::Unsubscribe { channel } => {
            messaging::handle_unsubscribe_command(state, conn_state, &channel).await
        }
        Command::Channels => messaging::handle_channels_command(state).await,
        Command::ReadMessages => messaging::handle_readmessages_command(state, conn_state).await,
        Command::SendMessage { channel, message } => {
            messaging::handle_sendmessage_command(state, &channel, &message).await
        }
        // Advanced queue
        Command::Prio { priority, ranges } => {
            queue::handle_prio_command(state, priority, &ranges).await
        }
        Command::PrioId { priority, ids } => {
            queue::handle_prioid_command(state, priority, &ids).await
        }
        Command::RangeId { id, range } => queue::handle_rangeid_command(state, id, range).await,
        Command::AddTagId { id, tag, value } => {
            queue::handle_addtagid_command(state, id, &tag, &value).await
        }
        Command::ClearTagId { id, tag } => {
            queue::handle_cleartagid_command(state, id, tag.as_deref()).await
        }
        // Miscellaneous
        Command::Config => connection::handle_config_command(state, conn_state).await,
        Command::Kill => connection::handle_kill_command(state).await,
        Command::MixRampDb { decibels } => options::handle_mixrampdb_command(state, decibels).await,
        Command::MixRampDelay { seconds } => {
            options::handle_mixrampdelay_command(state, seconds).await
        }
        _ => {
            // Unimplemented commands
            ResponseBuilder::error(ACK_ERROR_UNKNOWN, 0, "command", "not yet implemented")
        }
    };

    match &conn_state.enabled_tags {
        Some(enabled) if prints_songs => {
            Response::Text(crate::response::filter_song_tags(&response_str, enabled))
        }
        _ => Response::Text(response_str),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn bind_unix_socket_is_owner_only_and_leaves_no_staging_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rmpd.sock");
        let _listener = bind_unix_socket(path.to_str().unwrap()).await.unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "only the socket should remain");
        // The socket is reachable at its final path.
        tokio::net::UnixStream::connect(&path).await.unwrap();
    }

    #[tokio::test]
    async fn bind_unix_socket_refuses_a_live_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rmpd.sock");
        let _first = bind_unix_socket(path.to_str().unwrap()).await.unwrap();

        let err = bind_unix_socket(path.to_str().unwrap()).await.unwrap_err();
        assert!(
            matches!(&err, RmpdError::Io(e) if e.kind() == std::io::ErrorKind::AddrInUse),
            "{err:?}"
        );
        // The first instance's socket is still there and connectable.
        tokio::net::UnixStream::connect(&path).await.unwrap();
    }

    #[tokio::test]
    async fn bind_unix_socket_replaces_a_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rmpd.sock");
        // A bound-then-dropped listener leaves its socket file behind.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());

        let _listener = bind_unix_socket(path.to_str().unwrap()).await.unwrap();
        tokio::net::UnixStream::connect(&path).await.unwrap();
    }

    #[tokio::test]
    async fn bind_unix_socket_never_removes_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("precious");
        std::fs::write(&path, "data").unwrap();

        assert!(bind_unix_socket(path.to_str().unwrap()).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "data");
    }

    /// A peer that never reads must not hold the connection forever.
    #[tokio::test]
    async fn write_response_times_out_on_a_stalled_reader() {
        let (mut writer, _reader_never_reads) = tokio::io::duplex(16);
        let big = vec![b'x'; 1 << 20];
        let err = write_response(&mut writer, &big, std::time::Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, RmpdError::Io(e) if e.kind() == std::io::ErrorKind::TimedOut),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn write_response_delivers_to_a_reading_peer() {
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        write_response(&mut writer, b"OK\n", std::time::Duration::from_secs(1))
            .await
            .unwrap();
        let mut buf = [0u8; 3];
        reader.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"OK\n");
    }

    /// Drive one client session over an in-memory pipe: send `input`, then
    /// EOF, and return everything the server wrote before it closed.
    async fn run_session(state: AppState, input: &str) -> String {
        run_session_bytes(state, input.as_bytes()).await
    }

    async fn run_session_bytes(state: AppState, input: &[u8]) -> String {
        let (mut client, server) = tokio::io::duplex(1 << 20);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(handle_client_inner(
            tokio::io::BufReader::new(r),
            w,
            state,
            std::time::Duration::from_secs(5),
            true,
            None,
        ));
        // The server may already have closed (that is what several tests
        // exercise), so a failed write/shutdown is not an error here.
        let _ = client.write_all(input).await;
        let _ = client.shutdown().await;
        let mut out = Vec::new();
        client.read_to_end(&mut out).await.unwrap();
        task.await.unwrap().unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn oversized_command_list_acks_and_closes_without_running_the_rest() {
        let mut state = AppState::new();
        state.set_max_command_list_size(10);
        // 4 + 4 bytes fit; the third `ping` overflows. The lines after it
        // must not run as standalone commands.
        let out = run_session(
            state,
            "command_list_begin\nping\nping\nping\nping\ncommand_list_end\nping\n",
        )
        .await;
        assert_eq!(out, "ACK [2@0] {command_list} command list too large\n");
    }

    #[tokio::test]
    async fn command_list_output_is_capped_and_closes_the_connection() {
        let mut state = AppState::new();
        state.set_max_output_buffer_size(20);
        // Each `list_OK\n` is 8 bytes: the third pushes the accumulated
        // response past the cap, so nothing at all is sent.
        let out = run_session(
            state,
            "command_list_ok_begin\nping\nping\nping\nping\ncommand_list_end\nping\n",
        )
        .await;
        assert_eq!(out, "");
    }

    #[tokio::test]
    async fn command_list_within_the_cap_still_completes() {
        let mut state = AppState::new();
        state.set_max_output_buffer_size(1024);
        let out = run_session(
            state,
            "command_list_ok_begin\nping\nping\ncommand_list_end\n",
        )
        .await;
        assert_eq!(out, "list_OK\nlist_OK\nOK\n");
    }

    #[tokio::test]
    async fn permission_is_checked_before_arity() {
        let mut state = AppState::new();
        state.password = Some("secret".to_string());
        // Unauthenticated: `setvol` with no argument is a permission error,
        // not an arity error; an unknown command is still unknown.
        let out = run_session(state, "setvol\nnosuchcommand\n").await;
        assert_eq!(
            out,
            "ACK [4@0] {setvol} you don't have permission for \"setvol\"\n\
             ACK [5@0] {} unknown command \"nosuchcommand\"\n"
        );
    }

    #[tokio::test]
    async fn invalid_utf8_line_gets_an_ack_and_the_connection_survives() {
        let out = run_session_bytes(AppState::new(), b"\x70\xff\xfe\nping\n").await;
        assert_eq!(out, "ACK [2@0] {} invalid UTF-8 in command line\nOK\n");
    }

    #[test]
    fn message_wakes_only_subscribed_channels() {
        use rmpd_core::event::{Event, Subsystem};
        let channels = vec!["mine".to_string()];
        let mut pending = Vec::new();
        note_event(
            &mut pending,
            &channels,
            Ok(Event::MessageReceived("other".into())),
        );
        assert!(pending.is_empty());
        note_event(
            &mut pending,
            &channels,
            Ok(Event::MessageReceived("mine".into())),
        );
        assert_eq!(pending, vec![Subsystem::Message]);
    }

    #[tokio::test]
    async fn permission_is_checked_before_subcommand_errors() {
        let mut state = AppState::new();
        state.password = Some("secret".to_string());
        let out = run_session(state, "partition\n").await;
        assert!(out.contains("you don't have permission"), "got: {out}");
    }
}
