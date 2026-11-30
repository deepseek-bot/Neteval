use crate::log_sink;
use futures_util::{SinkExt, StreamExt};
use protocol::{
    validate_room_code, ClientSignalMsg, ProbeError, ServerSignalMsg, SignalErrorMsg,
    StartPunchMsg, WaitingForPeerMsg, DEFAULT_PUNCH_START_DELAY_MS, DEFAULT_PUNCH_TIMEOUT_MS,
    MAX_ROOMS, PUNCH_ROOM_GRACE_MS, ROOM_WAIT_TTL_SECS,
};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::Utf8Bytes;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{accept_async_with_config, WebSocketStream};
use tokio_util::sync::CancellationToken;

const LOG_MODULE: &str = "s1";
const DEFAULT_SIGNALING_WS_PORT: u16 = 34780;
const MAX_WS_MESSAGE_BYTES: usize = 64 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const JOIN_MESSAGE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_WAIT_MS: u64 = 50;

enum ServerStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl AsyncRead for ServerStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(&mut **s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ServerStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(&mut **s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(&mut **s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(&mut **s).poll_shutdown(cx),
        }
    }
}

type ServerWsStream = WebSocketStream<ServerStream>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalingTlsConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalingServerConfig {
    pub bind_ws: Option<SocketAddr>,
    pub bind_ws_v6: Option<SocketAddr>,
    pub bind_ws_v6_best_effort: bool,
    pub bind_wss: Option<SocketAddr>,
    pub bind_wss_v6: Option<SocketAddr>,
    pub bind_wss_v6_best_effort: bool,
    pub tls: Option<SignalingTlsConfig>,
    pub access_token: Option<String>,
    pub wait_ttl: Duration,
    pub start_delay_ms: u32,
    pub punch_duration_ms: u32,
}

impl Default for SignalingServerConfig {
    fn default() -> Self {
        Self {
            bind_ws: Some(SocketAddr::from(([0, 0, 0, 0], DEFAULT_SIGNALING_WS_PORT))),
            bind_ws_v6: None,
            bind_ws_v6_best_effort: false,
            bind_wss: None,
            bind_wss_v6: None,
            bind_wss_v6_best_effort: false,
            tls: None,
            access_token: None,
            wait_ttl: Duration::from_secs(ROOM_WAIT_TTL_SECS),
            start_delay_ms: DEFAULT_PUNCH_START_DELAY_MS,
            punch_duration_ms: DEFAULT_PUNCH_TIMEOUT_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalingServerBound {
    pub ws_addr: Option<SocketAddr>,
    pub ws_v6_addr: Option<SocketAddr>,
    pub wss_addr: Option<SocketAddr>,
    pub wss_v6_addr: Option<SocketAddr>,
}

struct ServerState {
    config: SignalingServerConfig,
    rooms: Mutex<HashMap<String, RoomEntry>>,
    next_id: AtomicU64,
}

impl ServerState {
    fn next_unique_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

struct WaitingRoom {
    peer1_id: u64,
    peer1_label: String,
    peer1_candidates: Vec<protocol::Candidate>,
    peer1_tx: mpsc::UnboundedSender<OutboundSignal>,
    expires_at: Instant,
}

struct PairedRoom {
    session_id: String,
    peer1_id: u64,
    peer1_tx: Option<mpsc::UnboundedSender<OutboundSignal>>,
    peer2_id: u64,
    peer2_tx: Option<mpsc::UnboundedSender<OutboundSignal>>,
    expires_at: Instant,
}

enum RoomEntry {
    Waiting(WaitingRoom),
    Paired(PairedRoom),
}

impl RoomEntry {
    fn expires_at(&self) -> Instant {
        match self {
            Self::Waiting(w) => w.expires_at,
            Self::Paired(p) => p.expires_at,
        }
    }
}

#[derive(Debug)]
enum OutboundSignal {
    StartPunch {
        msg: StartPunchMsg,
        expires_at: Instant,
    },
    TimeoutClose,
    PeerLeftClose,
    GraceExpiredClose,
}

enum JoinOutcome {
    Waiting {
        room_code: String,
        expires_at: Instant,
        sig_rx: mpsc::UnboundedReceiver<OutboundSignal>,
    },
    Paired {
        room_code: String,
        session_id: String,
        expires_at: Instant,
        sig_rx: mpsc::UnboundedReceiver<OutboundSignal>,
    },
    Rejected,
}

enum PeerPhase {
    Waiting,
    Paired { session_id: String },
}

fn bind_tcp_listener(
    role_label: &str,
    addr: SocketAddr,
) -> std::io::Result<(TcpListener, SocketAddr)> {
    let std_listener: std::net::TcpListener = (|| {
        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        #[cfg(unix)]
        socket.set_reuse_address(true)?;
        if addr.is_ipv6() {
            socket.set_only_v6(true)?;
        }
        socket.set_nonblocking(true)?;
        socket.bind(&SockAddr::from(addr))?;
        socket.listen(1024)?;
        Ok::<std::net::TcpListener, std::io::Error>(socket.into())
    })()
    .map_err(|err| {
        log_sink::error(
            LOG_MODULE,
            format!("failed to bind {role_label} socket on {addr}: {err}"),
        );
        err
    })?;

    let listener = TcpListener::from_std(std_listener).map_err(|err| {
        log_sink::error(
            LOG_MODULE,
            format!("failed to register {role_label} socket on {addr}: {err}"),
        );
        err
    })?;

    let local = listener.local_addr().map_err(|err| {
        log_sink::error(
            LOG_MODULE,
            format!("failed to read local_addr for {role_label} socket: {err}"),
        );
        err
    })?;

    log_sink::info(LOG_MODULE, format!("bound {role_label} socket on {local}"));
    Ok((listener, local))
}

fn load_tls_acceptor(tls: &SignalingTlsConfig) -> std::io::Result<TlsAcceptor> {
    let cert_iter = CertificateDer::pem_file_iter(&tls.cert_path).map_err(|err| {
        let msg = format!(
            "failed to read TLS certificate PEM {}: {err}",
            tls.cert_path.display()
        );
        log_sink::error(LOG_MODULE, &msg);
        std::io::Error::new(ErrorKind::InvalidInput, msg)
    })?;
    let mut certs = Vec::new();
    for item in cert_iter {
        let cert = item.map_err(|err| {
            let msg = format!(
                "failed to parse TLS certificate PEM {}: {err}",
                tls.cert_path.display()
            );
            log_sink::error(LOG_MODULE, &msg);
            std::io::Error::new(ErrorKind::InvalidInput, msg)
        })?;
        certs.push(cert);
    }
    if certs.is_empty() {
        let msg = format!(
            "no PEM certificate entries found in {}",
            tls.cert_path.display()
        );
        log_sink::error(LOG_MODULE, &msg);
        return Err(std::io::Error::new(ErrorKind::InvalidInput, msg));
    }

    let key = PrivateKeyDer::from_pem_file(&tls.key_path).map_err(|err| {
        let msg = format!(
            "failed to read/parse TLS private key PEM {}: {err}",
            tls.key_path.display()
        );
        log_sink::error(LOG_MODULE, &msg);
        std::io::Error::new(ErrorKind::InvalidInput, msg)
    })?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| std::io::Error::new(ErrorKind::InvalidInput, err.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|err| {
            let msg = format!("invalid TLS certificate/key pair: {err}");
            log_sink::error(LOG_MODULE, &msg);
            std::io::Error::new(ErrorKind::InvalidInput, msg)
        })?;

    Ok(TlsAcceptor::from(Arc::new(server_cfg)))
}

async fn bind_optional_v6_listener(
    label: &str,
    addr_opt: Option<SocketAddr>,
    best_effort: bool,
) -> std::io::Result<(Option<TcpListener>, Option<SocketAddr>)> {
    match addr_opt {
        Some(v6_addr) => match bind_tcp_listener(label, v6_addr) {
            Ok((listener, local)) => Ok((Some(listener), Some(local))),
            Err(err) if best_effort => {
                log_sink::warn(
                    LOG_MODULE,
                    format!(
                        "optional IPv6 {label} socket {v6_addr} unavailable ({err}); continuing without it"
                    ),
                );
                Ok((None, None))
            }
            Err(err) => Err(err),
        },
        None => Ok((None, None)),
    }
}

pub async fn start_signaling_server(
    config: SignalingServerConfig,
    cancel: CancellationToken,
) -> std::io::Result<(SignalingServerBound, JoinHandle<()>)> {
    let has_ws = config.bind_ws.is_some() || config.bind_ws_v6.is_some();
    let has_wss = config.bind_wss.is_some() || config.bind_wss_v6.is_some();
    if !has_ws && !has_wss {
        let msg = "signaling server requires at least one ws or wss listener";
        log_sink::error(LOG_MODULE, msg);
        return Err(std::io::Error::new(ErrorKind::InvalidInput, msg));
    }

    let tls_acceptor = if has_wss {
        let tls = config.tls.as_ref().ok_or_else(|| {
            let msg = "wss signaling listener requires TLS cert and key paths";
            log_sink::error(LOG_MODULE, msg);
            std::io::Error::new(ErrorKind::InvalidInput, msg)
        })?;
        Some(load_tls_acceptor(tls)?)
    } else {
        None
    };

    let (listener_ws_v4, ws_addr) = match config.bind_ws {
        Some(addr) => {
            let (listener, local) = bind_tcp_listener("ws", addr)?;
            (Some(listener), Some(local))
        }
        None => (None, None),
    };
    let (listener_ws_v6, ws_v6_addr) =
        bind_optional_v6_listener("ws-v6", config.bind_ws_v6, config.bind_ws_v6_best_effort)
            .await?;

    let (listener_wss_v4, wss_addr) = match config.bind_wss {
        Some(addr) => {
            let (listener, local) = bind_tcp_listener("wss", addr)?;
            (Some(listener), Some(local))
        }
        None => (None, None),
    };
    let (listener_wss_v6, wss_v6_addr) = bind_optional_v6_listener(
        "wss-v6",
        config.bind_wss_v6,
        config.bind_wss_v6_best_effort,
    )
    .await?;

    log_sink::info(
        LOG_MODULE,
        format!(
            "signaling server started ws={ws_addr:?} ws_v6={ws_v6_addr:?} wss={wss_addr:?} wss_v6={wss_v6_addr:?} token_configured={} wait_ttl_ms={} start_delay_ms={} punch_duration_ms={}",
            config.access_token.is_some(),
            config.wait_ttl.as_millis(),
            config.start_delay_ms,
            config.punch_duration_ms
        ),
    );

    let state = Arc::new(ServerState {
        config,
        rooms: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
    });

    let bound = SignalingServerBound {
        ws_addr,
        ws_v6_addr,
        wss_addr,
        wss_v6_addr,
    };
    let handle = tokio::spawn(run_accept_loop(
        listener_ws_v4,
        listener_ws_v6,
        listener_wss_v4,
        listener_wss_v6,
        tls_acceptor,
        state,
        cancel,
    ));
    Ok((bound, handle))
}

pub async fn run_signaling_server(
    config: SignalingServerConfig,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    let (_bound, handle) = start_signaling_server(config, cancel).await?;
    handle.await.map_err(|err| {
        log_sink::error(
            LOG_MODULE,
            format!("signaling server coordinator task failed: {err}"),
        );
        std::io::Error::other(format!("signaling server coordinator task failed: {err}"))
    })
}

async fn accept_optional(listener: Option<&TcpListener>) -> std::io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(l) => l.accept().await,
        None => std::future::pending().await,
    }
}

async fn handle_accept_result(
    accept_res: std::io::Result<(TcpStream, SocketAddr)>,
    tls_acceptor: Option<TlsAcceptor>,
    join_set: &mut JoinSet<()>,
    state: &Arc<ServerState>,
    cancel: &CancellationToken,
) -> bool {
    match accept_res {
        Ok((stream, peer_addr)) => {
            let st = Arc::clone(state);
            let tok = cancel.clone();
            join_set.spawn(async move {
                handle_connection(stream, peer_addr, tls_acceptor, st, tok).await;
            });
            true
        }
        Err(err) => {
            log_sink::warn(LOG_MODULE, format!("ws accept error: {err}"));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                _ = tokio::time::sleep(Duration::from_millis(10)) => true,
            }
        }
    }
}

async fn run_accept_loop(
    listener_ws_v4: Option<TcpListener>,
    listener_ws_v6: Option<TcpListener>,
    listener_wss_v4: Option<TcpListener>,
    listener_wss_v6: Option<TcpListener>,
    tls_acceptor: Option<TlsAcceptor>,
    state: Arc<ServerState>,
    cancel: CancellationToken,
) {
    let mut join_set = JoinSet::new();

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                break;
            }
            Some(join_res) = join_set.join_next(), if !join_set.is_empty() => {
                if let Err(err) = join_res {
                    if !err.is_cancelled() {
                        log_sink::error(LOG_MODULE, format!("client connection task panicked: {err}"));
                    }
                }
            }
            accept_res = accept_optional(listener_ws_v4.as_ref()) => {
                if !handle_accept_result(accept_res, None, &mut join_set, &state, &cancel).await {
                    break;
                }
            }
            accept_res = accept_optional(listener_ws_v6.as_ref()) => {
                if !handle_accept_result(accept_res, None, &mut join_set, &state, &cancel).await {
                    break;
                }
            }
            accept_res = accept_optional(listener_wss_v4.as_ref()) => {
                if !handle_accept_result(accept_res, tls_acceptor.clone(), &mut join_set, &state, &cancel).await {
                    break;
                }
            }
            accept_res = accept_optional(listener_wss_v6.as_ref()) => {
                if !handle_accept_result(accept_res, tls_acceptor.clone(), &mut join_set, &state, &cancel).await {
                    break;
                }
            }
        }
    }

    let deadline = Instant::now() + Duration::from_millis(SHUTDOWN_WAIT_MS);
    while !join_set.is_empty() {
        tokio::select! {
            biased;
            res = join_set.join_next() => {
                if let Some(Err(err)) = res {
                    if !err.is_cancelled() {
                        log_sink::error(LOG_MODULE, format!("client connection task panicked on shutdown: {err}"));
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                log_sink::warn(
                    LOG_MODULE,
                    format!(
                        "{} connection tasks did not stop within {SHUTDOWN_WAIT_MS}ms, aborting",
                        join_set.len()
                    ),
                );
                join_set.abort_all();
                while let Some(res) = join_set.join_next().await {
                    if let Err(err) = res {
                        if !err.is_cancelled() {
                            log_sink::error(LOG_MODULE, format!("aborted task error: {err}"));
                        }
                    }
                }
                break;
            }
        }
    }

    log_sink::info(LOG_MODULE, "signaling server stopped");
}

async fn accept_ws_or_wss(
    stream: TcpStream,
    tls_acceptor: Option<TlsAcceptor>,
) -> Result<ServerWsStream, String> {
    let wrapped = match tls_acceptor {
        Some(acceptor) => {
            let tls_stream = acceptor
                .accept(stream)
                .await
                .map_err(|err| format!("TLS handshake failed: {err}"))?;
            ServerStream::Tls(Box::new(tls_stream))
        }
        None => ServerStream::Plain(stream),
    };
    accept_async_with_config(wrapped, Some(server_ws_config()))
        .await
        .map_err(|err| format!("WebSocket upgrade failed: {err}"))
}

async fn handle_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    tls_acceptor: Option<TlsAcceptor>,
    state: Arc<ServerState>,
    cancel: CancellationToken,
) {
    if let Err(err) = stream.set_nodelay(true) {
        log_sink::warn(
            LOG_MODULE,
            format!("failed to set TCP_NODELAY for {peer_addr}: {err}"),
        );
    }

    let proto = if tls_acceptor.is_some() { "wss" } else { "ws" };
    let mut ws = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            accept_ws_or_wss(stream, tls_acceptor),
        ) => {
            match res {
                Ok(Ok(ws)) => ws,
                Ok(Err(err)) => {
                    log_sink::warn(LOG_MODULE, format!("rejected {proto} handshake from {peer_addr}: {err}"));
                    return;
                }
                Err(_) => {
                    log_sink::warn(LOG_MODULE, format!("{proto} handshake timeout from {peer_addr}"));
                    return;
                }
            }
        }
    };

    let first_text = match await_first_text_message(peer_addr, &mut ws, &cancel).await {
        Some(text) => text,
        None => return,
    };

    let join = match serde_json::from_str::<ClientSignalMsg>(&first_text) {
        Ok(ClientSignalMsg::JoinRoom(join)) => join,
        Ok(ClientSignalMsg::LeaveRoom) => {
            log_sink::warn(
                LOG_MODULE,
                format!("peer {peer_addr} sent leave_room before join_room"),
            );
            send_signal_error_and_close(
                &mut ws,
                ProbeError::InvalidInput("first message must be join_room".to_string()),
                peer_addr,
            )
            .await;
            return;
        }
        Err(err) => {
            log_sink::warn(
                LOG_MODULE,
                format!("invalid initial signal json from {peer_addr}: {err}"),
            );
            send_signal_error_and_close(
                &mut ws,
                ProbeError::InvalidInput(format!("invalid client signal message: {err}")),
                peer_addr,
            )
            .await;
            return;
        }
    };

    let my_id = state.next_unique_id();
    let outcome = process_join_room(my_id, peer_addr, join, &state, &mut ws).await;

    let (room_code, mut phase, mut deadline, mut sig_rx) = match outcome {
        JoinOutcome::Waiting {
            room_code,
            expires_at,
            sig_rx,
        } => (room_code, PeerPhase::Waiting, Some(expires_at), sig_rx),
        JoinOutcome::Paired {
            room_code,
            session_id,
            expires_at,
            sig_rx,
        } => (
            room_code,
            PeerPhase::Paired { session_id },
            Some(expires_at),
            sig_rx,
        ),
        JoinOutcome::Rejected => return,
    };

    run_peer_session_loop(
        peer_addr,
        my_id,
        &room_code,
        &mut phase,
        &mut deadline,
        &mut sig_rx,
        &mut ws,
        &state,
        &cancel,
    )
    .await;
}

async fn await_first_text_message(
    peer_addr: SocketAddr,
    ws: &mut ServerWsStream,
    cancel: &CancellationToken,
) -> Option<String> {
    let deadline = Instant::now() + JOIN_MESSAGE_TIMEOUT;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                send_ws_close(ws, CloseCode::Away, peer_addr).await;
                return None;
            }
            _ = tokio::time::sleep_until(deadline) => {
                log_sink::warn(LOG_MODULE, format!("peer {peer_addr} timed out waiting for join_room"));
                send_signal_error_and_close(
                    ws,
                    ProbeError::InvalidInput("timed out waiting for join_room".to_string()),
                    peer_addr,
                )
                .await;
                return None;
            }
            ev = ws.next() => {
                match ev {
                    Some(Ok(Message::Ping(_))) => {
                        match tokio::time::timeout(WRITE_TIMEOUT, ws.flush()).await {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                log_sink::warn(LOG_MODULE, format!("failed to send pong to {peer_addr}: {err}"));
                                return None;
                            }
                            Err(_) => {
                                log_sink::warn(LOG_MODULE, format!("pong flush timed out for {peer_addr}"));
                                return None;
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Text(text))) => return Some(text.to_string()),
                    Some(Ok(Message::Binary(_))) => {
                        log_sink::warn(LOG_MODULE, format!("peer {peer_addr} sent unsupported binary frame"));
                        send_ws_close(ws, CloseCode::Unsupported, peer_addr).await;
                        return None;
                    }
                    Some(Ok(Message::Close(_))) => {
                        let _ = tokio::time::timeout(WRITE_TIMEOUT, ws.flush()).await;
                        return None;
                    }
                    None | Some(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) => return None,
                    Some(Err(err)) => {
                        if let Some(code) = close_code_for_ws_error(&err) {
                            log_sink::warn(LOG_MODULE, format!("ws protocol error from {peer_addr}: {err}"));
                            send_ws_close(ws, code, peer_addr).await;
                        } else {
                            log_sink::warn(LOG_MODULE, format!("ws read error from {peer_addr}: {err}"));
                        }
                        return None;
                    }
                }
            }
        }
    }
}

async fn process_join_room(
    my_id: u64,
    peer_addr: SocketAddr,
    join: protocol::JoinRoomMsg,
    state: &Arc<ServerState>,
    ws: &mut ServerWsStream,
) -> JoinOutcome {
    if let Some(expected_token) = state.config.access_token.as_deref() {
        if join.token.as_deref() != Some(expected_token) {
            log_sink::warn(
                LOG_MODULE,
                format!("unauthorized join_room from {peer_addr} for room {:?}", join.room_code),
            );
            send_signal_error_and_close(ws, ProbeError::Unauthorized, peer_addr).await;
            return JoinOutcome::Rejected;
        }
    }

    if let Err(err) = validate_room_code(&join.room_code) {
        log_sink::warn(
            LOG_MODULE,
            format!("invalid room_code from {peer_addr}: {err}"),
        );
        send_signal_error_and_close(ws, err, peer_addr).await;
        return JoinOutcome::Rejected;
    }

    if join.peer_label.trim().is_empty() {
        log_sink::warn(
            LOG_MODULE,
            format!("empty peer_label from {peer_addr} for room {}", join.room_code),
        );
        send_signal_error_and_close(
            ws,
            ProbeError::InvalidInput("peer_label must not be empty".to_string()),
            peer_addr,
        )
        .await;
        return JoinOutcome::Rejected;
    }

    let room_code = join.room_code.clone();
    let now = Instant::now();

    enum LockedAction {
        BecameWaiting {
            expires_at: Instant,
            sig_rx: mpsc::UnboundedReceiver<OutboundSignal>,
        },
        PairedWithPeer1 {
            session_id: String,
            expires_at: Instant,
            start_for_peer2: StartPunchMsg,
            sig_rx: mpsc::UnboundedReceiver<OutboundSignal>,
        },
        RoomFull,
    }

    let action = {
        let mut rooms = state.rooms.lock().await;
        evict_expired_rooms(&mut rooms, now);

        match rooms.remove(&room_code) {
            None => {
                if rooms.len() >= MAX_ROOMS {
                    log_sink::warn(
                        LOG_MODULE,
                        format!(
                            "rejected join_room from {peer_addr} for room {room_code}: room capacity {MAX_ROOMS} reached"
                        ),
                    );
                    LockedAction::RoomFull
                } else {
                    let (sig_tx, sig_rx) = mpsc::unbounded_channel();
                    let expires_at = now + state.config.wait_ttl;
                    rooms.insert(
                        room_code.clone(),
                        RoomEntry::Waiting(WaitingRoom {
                            peer1_id: my_id,
                            peer1_label: join.peer_label,
                            peer1_candidates: join.candidates,
                            peer1_tx: sig_tx,
                            expires_at,
                        }),
                    );
                    log_sink::info(
                        LOG_MODULE,
                        format!("peer {peer_addr} created waiting room {room_code} (id={my_id})"),
                    );
                    LockedAction::BecameWaiting { expires_at, sig_rx }
                }
            }
            Some(RoomEntry::Paired(paired)) => {
                rooms.insert(room_code.clone(), RoomEntry::Paired(paired));
                log_sink::warn(
                    LOG_MODULE,
                    format!("rejected 3rd peer {peer_addr} for paired room {room_code}: room_full"),
                );
                LockedAction::RoomFull
            }
            Some(RoomEntry::Waiting(waiting)) => {
                let session_id = format!("p2p_{room_code}_{}", state.next_unique_id());
                let paired_expires_at = now
                    + Duration::from_millis(
                        state.config.punch_duration_ms as u64 + PUNCH_ROOM_GRACE_MS,
                    );
                let start_for_peer1 = StartPunchMsg {
                    session_id: session_id.clone(),
                    peer_label: join.peer_label.clone(),
                    peer_candidates: join.candidates.clone(),
                    start_delay_ms: state.config.start_delay_ms,
                    punch_duration_ms: state.config.punch_duration_ms,
                };
                let start_for_peer2 = StartPunchMsg {
                    session_id: session_id.clone(),
                    peer_label: waiting.peer1_label.clone(),
                    peer_candidates: waiting.peer1_candidates.clone(),
                    start_delay_ms: state.config.start_delay_ms,
                    punch_duration_ms: state.config.punch_duration_ms,
                };

                if waiting
                    .peer1_tx
                    .send(OutboundSignal::StartPunch {
                        msg: start_for_peer1,
                        expires_at: paired_expires_at,
                    })
                    .is_ok()
                {
                    let (sig_tx, sig_rx) = mpsc::unbounded_channel();
                    rooms.insert(
                        room_code.clone(),
                        RoomEntry::Paired(PairedRoom {
                            session_id: session_id.clone(),
                            peer1_id: waiting.peer1_id,
                            peer1_tx: Some(waiting.peer1_tx),
                            peer2_id: my_id,
                            peer2_tx: Some(sig_tx),
                            expires_at: paired_expires_at,
                        }),
                    );
                    log_sink::info(
                        LOG_MODULE,
                        format!(
                            "paired room {room_code} session={session_id} peer1_id={} peer2_id={my_id}",
                            waiting.peer1_id
                        ),
                    );
                    LockedAction::PairedWithPeer1 {
                        session_id,
                        expires_at: paired_expires_at,
                        start_for_peer2,
                        sig_rx,
                    }
                } else {
                    log_sink::warn(
                        LOG_MODULE,
                        format!(
                            "previous waiting peer in room {room_code} already disconnected; peer {peer_addr} (id={my_id}) taking waiting slot"
                        ),
                    );
                    let (sig_tx, sig_rx) = mpsc::unbounded_channel();
                    let expires_at = now + state.config.wait_ttl;
                    rooms.insert(
                        room_code.clone(),
                        RoomEntry::Waiting(WaitingRoom {
                            peer1_id: my_id,
                            peer1_label: join.peer_label,
                            peer1_candidates: join.candidates,
                            peer1_tx: sig_tx,
                            expires_at,
                        }),
                    );
                    LockedAction::BecameWaiting { expires_at, sig_rx }
                }
            }
        }
    };

    match action {
        LockedAction::RoomFull => {
            send_signal_error_and_close(ws, ProbeError::RoomFull, peer_addr).await;
            JoinOutcome::Rejected
        }
        LockedAction::BecameWaiting { expires_at, sig_rx } => {
            let ttl_secs = u32::try_from(state.config.wait_ttl.as_secs()).unwrap_or(u32::MAX);
            let msg = ServerSignalMsg::WaitingForPeer(WaitingForPeerMsg {
                room_code: room_code.clone(),
                ttl_secs,
            });
            if let Err(err) = send_server_msg(ws, &msg).await {
                log_sink::warn(
                    LOG_MODULE,
                    format!("failed to send waiting_for_peer to {peer_addr}: {err}"),
                );
                cleanup_on_disconnect(state, Some(&room_code), my_id).await;
                return JoinOutcome::Rejected;
            }
            JoinOutcome::Waiting {
                room_code,
                expires_at,
                sig_rx,
            }
        }
        LockedAction::PairedWithPeer1 {
            session_id,
            expires_at,
            start_for_peer2,
            sig_rx,
        } => {
            let msg = ServerSignalMsg::StartPunch(start_for_peer2);
            if let Err(err) = send_server_msg(ws, &msg).await {
                log_sink::warn(
                    LOG_MODULE,
                    format!("failed to send start_punch to peer2 {peer_addr}: {err}"),
                );
                cleanup_on_disconnect(state, Some(&room_code), my_id).await;
                return JoinOutcome::Rejected;
            }
            JoinOutcome::Paired {
                room_code,
                session_id,
                expires_at,
                sig_rx,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_peer_session_loop(
    peer_addr: SocketAddr,
    my_id: u64,
    room_code: &str,
    phase: &mut PeerPhase,
    deadline: &mut Option<Instant>,
    sig_rx: &mut mpsc::UnboundedReceiver<OutboundSignal>,
    ws: &mut ServerWsStream,
    state: &Arc<ServerState>,
    cancel: &CancellationToken,
) {
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cleanup_on_disconnect(state, Some(room_code), my_id).await;
                send_ws_close(ws, CloseCode::Away, peer_addr).await;
                break;
            }
            _ = sleep_optional(*deadline) => {
                match phase {
                    PeerPhase::Waiting => {
                        let timed_out = {
                            let mut rooms = state.rooms.lock().await;
                            match rooms.get(room_code) {
                                Some(RoomEntry::Waiting(w)) if w.peer1_id == my_id => {
                                    rooms.remove(room_code);
                                    true
                                }
                                _ => false,
                            }
                        };
                        if timed_out {
                            log_sink::info(
                                LOG_MODULE,
                                format!("waiting room {room_code} timed out (peer {peer_addr}, id={my_id})"),
                            );
                            send_signal_error_and_close(ws, ProbeError::PeerTimeout, peer_addr).await;
                            break;
                        }
                        *deadline = None;
                    }
                    PeerPhase::Paired { session_id } => {
                        {
                            let mut rooms = state.rooms.lock().await;
                            let now = Instant::now();
                            if let Some(RoomEntry::Paired(p)) = rooms.get(room_code) {
                                if p.session_id == *session_id && now >= p.expires_at {
                                    rooms.remove(room_code);
                                    log_sink::info(
                                        LOG_MODULE,
                                        format!("paired room {room_code} session={session_id} keepalive expired"),
                                    );
                                }
                            }
                        }
                        send_ws_close(ws, CloseCode::Normal, peer_addr).await;
                        break;
                    }
                }
            }
            sig = sig_rx.recv() => {
                match sig {
                    Some(OutboundSignal::StartPunch { msg, expires_at }) => {
                        let session_id = msg.session_id.clone();
                        if let Err(err) = send_server_msg(ws, &ServerSignalMsg::StartPunch(msg)).await {
                            log_sink::warn(
                                LOG_MODULE,
                                format!("failed to send start_punch to peer1 {peer_addr}: {err}"),
                            );
                            cleanup_on_disconnect(state, Some(room_code), my_id).await;
                            break;
                        }
                        *phase = PeerPhase::Paired { session_id };
                        *deadline = Some(expires_at);
                    }
                    Some(OutboundSignal::TimeoutClose) => {
                        log_sink::info(
                            LOG_MODULE,
                            format!("waiting room {room_code} expired before pairing (peer {peer_addr}, id={my_id})"),
                        );
                        send_signal_error_and_close(ws, ProbeError::PeerTimeout, peer_addr).await;
                        break;
                    }
                    Some(OutboundSignal::PeerLeftClose) => {
                        log_sink::info(
                            LOG_MODULE,
                            format!("forwarding peer_left to {peer_addr} in room {room_code}"),
                        );
                        if let Err(err) = send_server_msg(ws, &ServerSignalMsg::PeerLeft).await {
                            log_sink::warn(
                                LOG_MODULE,
                                format!("failed to forward peer_left to {peer_addr}: {err}"),
                            );
                        } else {
                            send_ws_close(ws, CloseCode::Normal, peer_addr).await;
                        }
                        break;
                    }
                    Some(OutboundSignal::GraceExpiredClose) => {
                        send_ws_close(ws, CloseCode::Normal, peer_addr).await;
                        break;
                    }
                    None => {
                        break;
                    }
                }
            }
            ws_ev = ws.next() => {
                match ws_ev {
                    Some(Ok(Message::Ping(_))) => {
                        match tokio::time::timeout(WRITE_TIMEOUT, ws.flush()).await {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                log_sink::warn(LOG_MODULE, format!("failed to send pong to {peer_addr}: {err}"));
                                cleanup_on_disconnect(state, Some(room_code), my_id).await;
                                break;
                            }
                            Err(_) => {
                                log_sink::warn(LOG_MODULE, format!("pong flush timed out for {peer_addr}"));
                                cleanup_on_disconnect(state, Some(room_code), my_id).await;
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ClientSignalMsg>(text.as_str()) {
                            Ok(ClientSignalMsg::LeaveRoom) => {
                                handle_explicit_leave(state, room_code, my_id, peer_addr).await;
                                send_ws_close(ws, CloseCode::Normal, peer_addr).await;
                                break;
                            }
                            Ok(ClientSignalMsg::JoinRoom(_)) => {
                                log_sink::warn(
                                    LOG_MODULE,
                                    format!("peer {peer_addr} sent unexpected duplicate join_room in {room_code}"),
                                );
                                cleanup_on_disconnect(state, Some(room_code), my_id).await;
                                send_signal_error_and_close(
                                    ws,
                                    ProbeError::InvalidInput("already joined room".to_string()),
                                    peer_addr,
                                )
                                .await;
                                break;
                            }
                            Err(err) => {
                                log_sink::warn(
                                    LOG_MODULE,
                                    format!("invalid signal json from {peer_addr} in {room_code}: {err}"),
                                );
                                cleanup_on_disconnect(state, Some(room_code), my_id).await;
                                send_signal_error_and_close(
                                    ws,
                                    ProbeError::InvalidInput(format!("invalid client signal message: {err}")),
                                    peer_addr,
                                )
                                .await;
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {
                        log_sink::warn(
                            LOG_MODULE,
                            format!("peer {peer_addr} sent unsupported binary frame in {room_code}"),
                        );
                        cleanup_on_disconnect(state, Some(room_code), my_id).await;
                        send_ws_close(ws, CloseCode::Unsupported, peer_addr).await;
                        break;
                    }
                    Some(Ok(Message::Close(_))) => {
                        cleanup_on_disconnect(state, Some(room_code), my_id).await;
                        let _ = tokio::time::timeout(WRITE_TIMEOUT, ws.flush()).await;
                        break;
                    }
                    None | Some(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) => {
                        cleanup_on_disconnect(state, Some(room_code), my_id).await;
                        break;
                    }
                    Some(Err(err)) => {
                        cleanup_on_disconnect(state, Some(room_code), my_id).await;
                        if let Some(code) = close_code_for_ws_error(&err) {
                            log_sink::warn(
                                LOG_MODULE,
                                format!("ws protocol error from {peer_addr} in {room_code}: {err}"),
                            );
                            send_ws_close(ws, code, peer_addr).await;
                        } else {
                            log_sink::warn(
                                LOG_MODULE,
                                format!("ws read error from {peer_addr} in {room_code}: {err}"),
                            );
                        }
                        break;
                    }
                }
            }
        }
    }
}

async fn sleep_optional(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

fn evict_expired_rooms(rooms: &mut HashMap<String, RoomEntry>, now: Instant) {
    let expired_keys: Vec<String> = rooms
        .iter()
        .filter(|(_, entry)| entry.expires_at() <= now)
        .map(|(k, _)| k.clone())
        .collect();

    for key in expired_keys {
        if let Some(entry) = rooms.remove(&key) {
            match entry {
                RoomEntry::Waiting(w) => {
                    log_sink::info(
                        LOG_MODULE,
                        format!("lazily evicted expired waiting room {key} (peer1_id={})", w.peer1_id),
                    );
                    let _ = w.peer1_tx.send(OutboundSignal::TimeoutClose);
                }
                RoomEntry::Paired(p) => {
                    log_sink::info(
                        LOG_MODULE,
                        format!("lazily evicted expired paired room {key} session={}", p.session_id),
                    );
                    if let Some(tx1) = p.peer1_tx {
                        let _ = tx1.send(OutboundSignal::GraceExpiredClose);
                    }
                    if let Some(tx2) = p.peer2_tx {
                        let _ = tx2.send(OutboundSignal::GraceExpiredClose);
                    }
                }
            }
        }
    }
}

async fn cleanup_on_disconnect(state: &Arc<ServerState>, room_code: Option<&str>, my_id: u64) {
    let Some(code) = room_code else {
        return;
    };
    let mut rooms = state.rooms.lock().await;
    match rooms.get_mut(code) {
        Some(RoomEntry::Waiting(w)) if w.peer1_id == my_id => {
            rooms.remove(code);
            log_sink::info(
                LOG_MODULE,
                format!("removed waiting room {code} after peer disconnect (id={my_id})"),
            );
        }
        Some(RoomEntry::Paired(p)) => {
            if p.peer1_id == my_id {
                p.peer1_tx = None;
            } else if p.peer2_id == my_id {
                p.peer2_tx = None;
            }
            if p.peer1_tx.is_none() && p.peer2_tx.is_none() {
                let session_id = p.session_id.clone();
                rooms.remove(code);
                log_sink::info(
                    LOG_MODULE,
                    format!("removed paired room {code} session={session_id} after both peers closed"),
                );
            }
        }
        _ => {}
    }
}

async fn handle_explicit_leave(
    state: &Arc<ServerState>,
    room_code: &str,
    my_id: u64,
    peer_addr: SocketAddr,
) {
    let partner_tx = {
        let mut rooms = state.rooms.lock().await;
        match rooms.get(room_code) {
            Some(RoomEntry::Waiting(w)) if w.peer1_id == my_id => {
                rooms.remove(room_code);
                log_sink::info(
                    LOG_MODULE,
                    format!("peer {peer_addr} left waiting room {room_code} (id={my_id})"),
                );
                None
            }
            Some(RoomEntry::Paired(p)) if p.peer1_id == my_id || p.peer2_id == my_id => {
                let Some(RoomEntry::Paired(paired)) = rooms.remove(room_code) else {
                    return;
                };
                log_sink::info(
                    LOG_MODULE,
                    format!(
                        "peer {peer_addr} sent leave_room in paired room {room_code} session={}",
                        paired.session_id
                    ),
                );
                if paired.peer1_id == my_id {
                    paired.peer2_tx
                } else {
                    paired.peer1_tx
                }
            }
            _ => None,
        }
    };

    if let Some(tx) = partner_tx {
        let _ = tx.send(OutboundSignal::PeerLeftClose);
    }
}

fn server_ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WS_MESSAGE_BYTES))
}

fn close_code_for_ws_error(err: &WsError) -> Option<CloseCode> {
    match err {
        WsError::Protocol(_) => Some(CloseCode::Protocol),
        WsError::Capacity(_) => Some(CloseCode::Size),
        WsError::Utf8(_) => Some(CloseCode::Invalid),
        _ => None,
    }
}

fn is_benign_close_error(err: &WsError) -> bool {
    match err {
        WsError::ConnectionClosed | WsError::AlreadyClosed => true,
        WsError::Io(io_err) => matches!(
            io_err.kind(),
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::UnexpectedEof
        ),
        _ => false,
    }
}

async fn send_server_msg(
    ws: &mut ServerWsStream,
    msg: &ServerSignalMsg,
) -> Result<(), String> {
    let json = serde_json::to_string(msg).map_err(|err| {
        log_sink::error(LOG_MODULE, format!("failed to serialize ServerSignalMsg: {err}"));
        format!("serialize error: {err}")
    })?;
    tokio::time::timeout(WRITE_TIMEOUT, ws.send(Message::text(json)))
        .await
        .map_err(|_| "ws message write timed out".to_string())?
        .map_err(|err| err.to_string())
}

async fn send_ws_close(ws: &mut ServerWsStream, code: CloseCode, peer_addr: SocketAddr) {
    let frame = CloseFrame {
        code,
        reason: Utf8Bytes::default(),
    };
    match tokio::time::timeout(WRITE_TIMEOUT, ws.close(Some(frame))).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) if is_benign_close_error(&err) => {}
        Ok(Err(err)) => {
            log_sink::warn(
                LOG_MODULE,
                format!("failed to send ws close to {peer_addr}: {err}"),
            );
        }
        Err(_) => {
            log_sink::warn(
                LOG_MODULE,
                format!("timed out sending ws close to {peer_addr}"),
            );
        }
    }
}

async fn send_signal_error_and_close(
    ws: &mut ServerWsStream,
    error: ProbeError,
    peer_addr: SocketAddr,
) {
    let msg = ServerSignalMsg::Error(SignalErrorMsg { error });
    if let Err(err) = send_server_msg(ws, &msg).await {
        log_sink::warn(
            LOG_MODULE,
            format!("failed to send signal error to {peer_addr}: {err}"),
        );
    }
    send_ws_close(ws, CloseCode::Normal, peer_addr).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{Candidate, CandidateKind, JoinRoomMsg};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::client_async;

    enum TestClientStream {
        Plain(TcpStream),
        Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    }

    impl AsyncRead for TestClientStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            match self.get_mut() {
                Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
                Self::Tls(s) => Pin::new(&mut **s).poll_read(cx, buf),
            }
        }
    }

    impl AsyncWrite for TestClientStream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            match self.get_mut() {
                Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
                Self::Tls(s) => Pin::new(&mut **s).poll_write(cx, buf),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            match self.get_mut() {
                Self::Plain(s) => Pin::new(s).poll_flush(cx),
                Self::Tls(s) => Pin::new(&mut **s).poll_flush(cx),
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            match self.get_mut() {
                Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
                Self::Tls(s) => Pin::new(&mut **s).poll_shutdown(cx),
            }
        }
    }

    struct TestWsClient {
        ws: WebSocketStream<TestClientStream>,
    }

    impl TestWsClient {
        async fn connect(addr: SocketAddr) -> Self {
            let stream = TcpStream::connect(addr).await.unwrap();
            let (ws, _) = client_async(format!("ws://{addr}"), TestClientStream::Plain(stream))
                .await
                .unwrap();
            Self { ws }
        }

        async fn connect_wss(addr: SocketAddr, tls_cfg: Arc<rustls::ClientConfig>) -> Self {
            let stream = TcpStream::connect(addr).await.unwrap();
            let server_name = rustls_pki_types::ServerName::from(addr.ip());
            let tls_stream = tokio_rustls::TlsConnector::from(tls_cfg)
                .connect(server_name, stream)
                .await
                .unwrap();
            let (ws, _) = client_async(
                format!("wss://{addr}"),
                TestClientStream::Tls(Box::new(tls_stream)),
            )
            .await
            .unwrap();
            Self { ws }
        }

        async fn send_signal(&mut self, msg: &ClientSignalMsg) {
            let json = serde_json::to_string(msg).unwrap();
            self.ws.send(Message::text(json)).await.unwrap();
        }

        async fn send_close(&mut self) {
            let frame = CloseFrame {
                code: CloseCode::Normal,
                reason: Utf8Bytes::default(),
            };
            self.ws.close(Some(frame)).await.unwrap();
        }

        async fn recv_msg(&mut self, timeout_ms: u64) -> Option<Message> {
            match tokio::time::timeout(Duration::from_millis(timeout_ms), self.ws.next()).await {
                Ok(Some(Ok(msg))) => Some(msg),
                _ => None,
            }
        }

        async fn recv_signal(&mut self, timeout_ms: u64) -> Option<ServerSignalMsg> {
            let msg = self.recv_msg(timeout_ms).await?;
            match msg {
                Message::Text(text) => Some(serde_json::from_str(text.as_str()).unwrap()),
                other => panic!("expected text frame, got {other:?}"),
            }
        }

        async fn expect_close(&mut self, timeout_ms: u64) {
            let msg = self.recv_msg(timeout_ms).await;
            assert!(
                matches!(msg, Some(Message::Close(_))),
                "expected Close frame, got {msg:?}"
            );
        }
    }

    fn test_config() -> SignalingServerConfig {
        SignalingServerConfig {
            bind_ws: Some("127.0.0.1:0".parse().unwrap()),
            bind_ws_v6: None,
            bind_ws_v6_best_effort: false,
            bind_wss: None,
            bind_wss_v6: None,
            bind_wss_v6_best_effort: false,
            tls: None,
            access_token: None,
            wait_ttl: Duration::from_secs(10),
            start_delay_ms: 250,
            punch_duration_ms: 3000,
        }
    }

    fn sample_join(room_code: &str, label: &str, token: Option<&str>) -> ClientSignalMsg {
        ClientSignalMsg::JoinRoom(JoinRoomMsg {
            room_code: room_code.to_string(),
            token: token.map(str::to_string),
            peer_label: label.to_string(),
            candidates: vec![Candidate {
                kind: CandidateKind::ServerReflexiveV4,
                addr: "198.51.100.10:40000".to_string(),
            }],
        })
    }

    #[tokio::test]
    async fn ws_pairing_flow_and_no_false_peer_left_on_ws_close() {
        let cancel = CancellationToken::new();
        let (bound, handle) = start_signaling_server(test_config(), cancel.clone())
            .await
            .unwrap();

        let ws_addr = bound.ws_addr.unwrap();
        let mut peer1 = TestWsClient::connect(ws_addr).await;
        peer1.send_signal(&sample_join("RoomA1", "alice", None)).await;

        match peer1.recv_signal(500).await.unwrap() {
            ServerSignalMsg::WaitingForPeer(w) => {
                assert_eq!(w.room_code, "RoomA1");
                assert_eq!(w.ttl_secs, 10);
            }
            other => panic!("expected WaitingForPeer, got {other:?}"),
        }

        let ws_addr = bound.ws_addr.unwrap();
        let mut peer2 = TestWsClient::connect(ws_addr).await;
        peer2.send_signal(&sample_join("RoomA1", "bob", None)).await;

        let s1 = match peer1.recv_signal(500).await.unwrap() {
            ServerSignalMsg::StartPunch(msg) => msg,
            other => panic!("expected StartPunch for peer1, got {other:?}"),
        };
        let s2 = match peer2.recv_signal(500).await.unwrap() {
            ServerSignalMsg::StartPunch(msg) => msg,
            other => panic!("expected StartPunch for peer2, got {other:?}"),
        };

        assert_eq!(s1.session_id, s2.session_id);
        assert_eq!(s1.peer_label, "bob");
        assert_eq!(s2.peer_label, "alice");
        assert_eq!(s1.start_delay_ms, 250);
        assert_eq!(s1.punch_duration_ms, 3000);

        // Peer 1 closes WS without sending LeaveRoom (simulating C2.close() after punch_succeeded):
        // Peer 2 must NOT receive a false PeerLeft.
        peer1.send_close().await;
        peer1.expect_close(300).await;
        assert!(peer2.recv_msg(120).await.is_none());

        let stop_start = Instant::now();
        cancel.cancel();
        handle.await.unwrap();
        assert!(stop_start.elapsed() < Duration::from_millis(150));
    }

    #[tokio::test]
    async fn unauthorized_token_and_invalid_inputs_are_rejected() {
        let cancel = CancellationToken::new();
        let mut cfg = test_config();
        cfg.access_token = Some("top-secret".to_string());
        let (bound, handle) = start_signaling_server(cfg, cancel.clone()).await.unwrap();

        let mut bad_tok = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        bad_tok
            .send_signal(&sample_join("Room01", "alice", Some("wrong")))
            .await;
        match bad_tok.recv_signal(500).await.unwrap() {
            ServerSignalMsg::Error(e) => assert_eq!(e.error, ProbeError::Unauthorized),
            other => panic!("expected Unauthorized, got {other:?}"),
        }
        bad_tok.expect_close(300).await;

        let mut missing_tok = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        missing_tok
            .send_signal(&sample_join("Room01", "alice", None))
            .await;
        match missing_tok.recv_signal(500).await.unwrap() {
            ServerSignalMsg::Error(e) => assert_eq!(e.error, ProbeError::Unauthorized),
            other => panic!("expected Unauthorized, got {other:?}"),
        }

        let mut bad_room = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        bad_room
            .send_signal(&sample_join("ab", "alice", Some("top-secret")))
            .await;
        match bad_room.recv_signal(500).await.unwrap() {
            ServerSignalMsg::Error(e) => assert!(matches!(e.error, ProbeError::InvalidInput(_))),
            other => panic!("expected InvalidInput, got {other:?}"),
        }

        let mut leave_first = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        leave_first.send_signal(&ClientSignalMsg::LeaveRoom).await;
        match leave_first.recv_signal(500).await.unwrap() {
            ServerSignalMsg::Error(e) => assert!(matches!(e.error, ProbeError::InvalidInput(_))),
            other => panic!("expected InvalidInput, got {other:?}"),
        }

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn third_peer_gets_room_full_without_disturbing_paired_peers() {
        let cancel = CancellationToken::new();
        let (bound, handle) = start_signaling_server(test_config(), cancel.clone())
            .await
            .unwrap();

        let mut p1 = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        p1.send_signal(&sample_join("Full12", "p1", None)).await;
        assert!(matches!(
            p1.recv_signal(500).await.unwrap(),
            ServerSignalMsg::WaitingForPeer(_)
        ));

        let mut p2 = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        p2.send_signal(&sample_join("Full12", "p2", None)).await;
        assert!(matches!(
            p1.recv_signal(500).await.unwrap(),
            ServerSignalMsg::StartPunch(_)
        ));
        assert!(matches!(
            p2.recv_signal(500).await.unwrap(),
            ServerSignalMsg::StartPunch(_)
        ));

        let mut p3 = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        p3.send_signal(&sample_join("Full12", "p3", None)).await;
        match p3.recv_signal(500).await.unwrap() {
            ServerSignalMsg::Error(e) => assert_eq!(e.error, ProbeError::RoomFull),
            other => panic!("expected RoomFull, got {other:?}"),
        }
        p3.expect_close(300).await;

        // Existing two peers remain undisturbed until explicitly leaving
        assert!(p1.recv_msg(80).await.is_none());
        assert!(p2.recv_msg(80).await.is_none());

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn waiting_room_emits_peer_timeout_on_short_ttl() {
        let cancel = CancellationToken::new();
        let mut cfg = test_config();
        cfg.wait_ttl = Duration::from_millis(80);
        let (bound, handle) = start_signaling_server(cfg, cancel.clone()).await.unwrap();

        let mut p1 = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        p1.send_signal(&sample_join("Ttl123", "p1", None)).await;
        assert!(matches!(
            p1.recv_signal(500).await.unwrap(),
            ServerSignalMsg::WaitingForPeer(_)
        ));

        match p1.recv_signal(500).await.unwrap() {
            ServerSignalMsg::Error(e) => assert_eq!(e.error, ProbeError::PeerTimeout),
            other => panic!("expected PeerTimeout, got {other:?}"),
        }
        p1.expect_close(300).await;

        // Room can be re-created cleanly after timeout eviction
        let mut p2 = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        p2.send_signal(&sample_join("Ttl123", "p2", None)).await;
        assert!(matches!(
            p2.recv_signal(500).await.unwrap(),
            ServerSignalMsg::WaitingForPeer(_)
        ));

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn leave_room_forwards_peer_left_during_paired_window() {
        let cancel = CancellationToken::new();
        let (bound, handle) = start_signaling_server(test_config(), cancel.clone())
            .await
            .unwrap();

        let mut p1 = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        p1.send_signal(&sample_join("Leave1", "p1", None)).await;
        assert!(matches!(
            p1.recv_signal(500).await.unwrap(),
            ServerSignalMsg::WaitingForPeer(_)
        ));

        let mut p2 = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        p2.send_signal(&sample_join("Leave1", "p2", None)).await;
        assert!(matches!(
            p1.recv_signal(500).await.unwrap(),
            ServerSignalMsg::StartPunch(_)
        ));
        assert!(matches!(
            p2.recv_signal(500).await.unwrap(),
            ServerSignalMsg::StartPunch(_)
        ));

        p1.send_signal(&ClientSignalMsg::LeaveRoom).await;
        p1.expect_close(300).await;

        match p2.recv_signal(500).await.unwrap() {
            ServerSignalMsg::PeerLeft => {}
            other => panic!("expected PeerLeft, got {other:?}"),
        }
        p2.expect_close(300).await;

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn max_rooms_limit_is_enforced() {
        let cancel = CancellationToken::new();
        let (bound, handle) = start_signaling_server(test_config(), cancel.clone())
            .await
            .unwrap();

        let mut clients = Vec::with_capacity(MAX_ROOMS);
        for idx in 0..MAX_ROOMS {
            let mut client = TestWsClient::connect(bound.ws_addr.unwrap()).await;
            let room = format!("Rm{:04}", idx);
            client.send_signal(&sample_join(&room, "host", None)).await;
            assert!(matches!(
                client.recv_signal(500).await.unwrap(),
                ServerSignalMsg::WaitingForPeer(_)
            ));
            clients.push(client);
        }

        let mut overflow = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        overflow
            .send_signal(&sample_join("Rm9999", "overflow", None))
            .await;
        match overflow.recv_signal(500).await.unwrap() {
            ServerSignalMsg::Error(e) => assert_eq!(e.error, ProbeError::RoomFull),
            other => panic!("expected RoomFull on MAX_ROOMS+1, got {other:?}"),
        }

        // Disconnecting one waiting client frees a slot for Rm9999
        drop(clients.pop());
        let mut retry = None;
        for _ in 0..10 {
            let mut c = TestWsClient::connect(bound.ws_addr.unwrap()).await;
            c.send_signal(&sample_join("Rm9999", "retry", None)).await;
            match c.recv_signal(500).await.unwrap() {
                ServerSignalMsg::WaitingForPeer(w) => {
                    assert_eq!(w.room_code, "Rm9999");
                    retry = Some(c);
                    break;
                }
                ServerSignalMsg::Error(e) if e.error == ProbeError::RoomFull => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                other => panic!("unexpected signal: {other:?}"),
            }
        }
        assert!(retry.is_some(), "expected room slot to free after peer disconnect");

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn ping_pong_and_unmasked_client_frame_rejected() {
        let cancel = CancellationToken::new();
        let (bound, handle) = start_signaling_server(test_config(), cancel.clone())
            .await
            .unwrap();

        let mut client = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        client
            .ws
            .send(Message::Ping(b"hb".to_vec().into()))
            .await
            .unwrap();
        let pong = client.recv_msg(500).await.unwrap();
        assert!(matches!(pong, Message::Pong(ref p) if p.as_ref() == b"hb"));

        client.send_signal(&sample_join("Ping12", "alice", None)).await;
        assert!(matches!(
            client.recv_signal(500).await.unwrap(),
            ServerSignalMsg::WaitingForPeer(_)
        ));

        // Unmasked client frame must be rejected by RFC 6455 with Close(1002)
        let bad_client = TestWsClient::connect(bound.ws_addr.unwrap()).await;
        let TestClientStream::Plain(mut raw_stream) = bad_client.ws.into_inner() else {
            panic!("expected plain TcpStream");
        };
        raw_stream.write_all(&[0x81, 0x02, b'{', b'}']).await.unwrap();
        raw_stream.flush().await.unwrap();
        let mut resp = [0u8; 4];
        tokio::time::timeout(Duration::from_millis(500), raw_stream.read_exact(&mut resp))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resp[0] & 0x0F, 0x8);
        assert_eq!(&resp[2..4], &1002u16.to_be_bytes());

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn bad_http_upgrade_and_oversized_headers_are_rejected() {
        let cancel = CancellationToken::new();
        let (bound, handle) = start_signaling_server(test_config(), cancel.clone())
            .await
            .unwrap();

        // Missing Upgrade: websocket header
        let mut s1 = TcpStream::connect(bound.ws_addr.unwrap()).await.unwrap();
        s1.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nSec-WebSocket-Key: abc\r\n\r\n")
            .await
            .unwrap();
        let mut resp1 = String::new();
        let _ =
            tokio::time::timeout(Duration::from_millis(500), s1.read_to_string(&mut resp1)).await;
        assert!(!resp1.starts_with("HTTP/1.1 101"));

        // Oversized (> 8 KB) handshake header
        let mut s2 = TcpStream::connect(bound.ws_addr.unwrap()).await.unwrap();
        let big_hdr = format!(
            "GET / HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(16 * 1024)
        );
        let _ = s2.write_all(big_hdr.as_bytes()).await;
        let mut resp2 = String::new();
        let _ =
            tokio::time::timeout(Duration::from_millis(500), s2.read_to_string(&mut resp2)).await;
        assert!(!resp2.starts_with("HTTP/1.1 101"));

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn ws_v4_and_v6_can_bind_same_port() {
        let Ok(probe) = TcpListener::bind("[::]:0").await else {
            return;
        };
        drop(probe);

        let mut last_err = None;
        for _ in 0..5 {
            let v4_probe = TcpListener::bind("0.0.0.0:0").await.unwrap();
            let port = v4_probe.local_addr().unwrap().port();
            drop(v4_probe);

            let cancel = CancellationToken::new();
            let mut cfg = test_config();
            cfg.bind_ws = Some(SocketAddr::from(([0, 0, 0, 0], port)));
            cfg.bind_ws_v6 = Some(format!("[::]:{port}").parse().unwrap());

            match start_signaling_server(cfg, cancel.clone()).await {
                Ok((bound, handle)) => {
                    assert_eq!(bound.ws_addr.unwrap().port(), port);
                    assert_eq!(bound.ws_v6_addr.unwrap().port(), port);

                    let mut peer_v4 =
                        TestWsClient::connect(SocketAddr::from(([127, 0, 0, 1], port))).await;
                    peer_v4
                        .send_signal(&sample_join("DualV6", "v4-peer", None))
                        .await;
                    assert!(matches!(
                        peer_v4.recv_signal(500).await.unwrap(),
                        ServerSignalMsg::WaitingForPeer(_)
                    ));

                    let mut peer_v6 =
                        TestWsClient::connect(format!("[::1]:{port}").parse().unwrap()).await;
                    peer_v6
                        .send_signal(&sample_join("DualV6", "v6-peer", None))
                        .await;

                    let s1 = match peer_v4.recv_signal(500).await.unwrap() {
                        ServerSignalMsg::StartPunch(msg) => msg,
                        other => panic!("expected StartPunch for v4 peer, got {other:?}"),
                    };
                    let s2 = match peer_v6.recv_signal(500).await.unwrap() {
                        ServerSignalMsg::StartPunch(msg) => msg,
                        other => panic!("expected StartPunch for v6 peer, got {other:?}"),
                    };
                    assert_eq!(s1.session_id, s2.session_id);
                    assert_eq!(s1.peer_label, "v6-peer");
                    assert_eq!(s2.peer_label, "v4-peer");

                    cancel.cancel();
                    handle.await.unwrap();
                    return;
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        panic!(
            "failed to bind ws 0.0.0.0 and [::] on the same ephemeral port: {:?}",
            last_err
        );
    }

    const TEST_CA_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBmjCCAUGgAwIBAgIUKDWUloPn9D5B90+P5QIabgx12HMwCgYIKoZIzj0EAwIw
GjEYMBYGA1UEAwwPTmV0RXZhbCBUZXN0IENBMCAXDTI2MTEzMDEwMjA0OVoYDzIx
MjYxMTA2MTAyMDQ5WjAaMRgwFgYDVQQDDA9OZXRFdmFsIFRlc3QgQ0EwWTATBgcq
hkjOPQIBBggqhkjOPQMBBwNCAATD3ynYMIdOzl8Jj4h04wLYWiMMSSE1LKI7hnna
32YG9pu6hG9d3z2UHlAfjXVYtXrcsDXdUfc4teq1SY7Q3Do+o2MwYTAdBgNVHQ4E
FgQUKkYc2T93JI1X4dKO431P1s59xIcwHwYDVR0jBBgwFoAUKkYc2T93JI1X4dKO
431P1s59xIcwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwCgYIKoZI
zj0EAwIDRwAwRAIgAUMm5ku3vxsoaugqJrpDEnp7gQVxNaovGxyCHYJUwjUCIGIo
hvvcr+SNcB14HyZvgq41wAOKZgsw4ji9RARxnof1
-----END CERTIFICATE-----
";

    const TEST_LEAF_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIB2DCCAX2gAwIBAgIUIAfX57p6vfhZWKpmryobs40rM8YwCgYIKoZIzj0EAwIw
GjEYMBYGA1UEAwwPTmV0RXZhbCBUZXN0IENBMCAXDTI2MTEzMDEwMjA0OVoYDzIx
MjYxMTA2MTAyMDQ5WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIB
BggqhkjOPQMBBwNCAAQHbq6YNIHDwFEIznEPiPeVOgFE5N5YSirNUDUi363dG8zK
7mfkv9KPoWAi8672NCLFfHf5qmBGC/ldMNh7gd9Yo4GkMIGhMAwGA1UdEwEB/wQC
MAAwDgYDVR0PAQH/BAQDAgeAMBMGA1UdJQQMMAoGCCsGAQUFBwMBMCwGA1UdEQQl
MCOCCWxvY2FsaG9zdIcEfwAAAYcQAAAAAAAAAAAAAAAAAAAAATAdBgNVHQ4EFgQU
U5PbEF57mvMXBjcB/lCvesrYeOkwHwYDVR0jBBgwFoAUKkYc2T93JI1X4dKO431P
1s59xIcwCgYIKoZIzj0EAwIDSQAwRgIhAO24LcBGadlM1lRZP8/lIKR5L/XB4Ix0
gPUNEEWFWvo0AiEA2eYL8tBeStEeSOVhnKTUbHWaDszBEFeotTnnWf2XEuU=
-----END CERTIFICATE-----
";

    const TEST_LEAF_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgrC3tp7ZeKt7+fJuz
3hL6tQpZ8aMMUAjNOy+eYAKtkWKhRANCAAQHbq6YNIHDwFEIznEPiPeVOgFE5N5Y
SirNUDUi363dG8zK7mfkv9KPoWAi8672NCLFfHf5qmBGC/ldMNh7gd9Y
-----END PRIVATE KEY-----
";

    struct TempTlsPemFiles {
        dir: PathBuf,
        cert_path: PathBuf,
        key_path: PathBuf,
    }

    impl TempTlsPemFiles {
        fn create() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "neteval_server_tls_test_{}_{}",
                std::process::id(),
                n
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let cert_path = dir.join("fullchain.pem");
            let key_path = dir.join("privkey.pem");
            let chain = format!("{TEST_LEAF_CERT_PEM}{TEST_CA_CERT_PEM}");
            std::fs::write(&cert_path, chain).unwrap();
            std::fs::write(&key_path, TEST_LEAF_KEY_PEM).unwrap();
            Self {
                dir,
                cert_path,
                key_path,
            }
        }

        fn tls_config(&self) -> SignalingTlsConfig {
            SignalingTlsConfig {
                cert_path: self.cert_path.clone(),
                key_path: self.key_path.clone(),
            }
        }
    }

    impl Drop for TempTlsPemFiles {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn test_client_tls_config() -> Arc<rustls::ClientConfig> {
        let mut root_store = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(TEST_CA_CERT_PEM.as_bytes()) {
            root_store.add(cert.unwrap()).unwrap();
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(root_store)
                .with_no_client_auth(),
        )
    }

    #[tokio::test]
    async fn wss_server_pairs_two_tls_clients_and_forwards_leave() {
        let pem = TempTlsPemFiles::create();
        let cancel = CancellationToken::new();
        let mut cfg = test_config();
        cfg.bind_ws = None;
        cfg.bind_wss = Some("127.0.0.1:0".parse().unwrap());
        cfg.tls = Some(pem.tls_config());

        let (bound, handle) = start_signaling_server(cfg, cancel.clone()).await.unwrap();
        assert_eq!(bound.ws_addr, None);
        let wss_addr = bound.wss_addr.unwrap();
        let client_tls = test_client_tls_config();

        let mut peer1 = TestWsClient::connect_wss(wss_addr, Arc::clone(&client_tls)).await;
        peer1
            .send_signal(&sample_join("WssSrv1", "alice", None))
            .await;
        assert!(matches!(
            peer1.recv_signal(500).await.unwrap(),
            ServerSignalMsg::WaitingForPeer(_)
        ));

        let mut peer2 = TestWsClient::connect_wss(wss_addr, client_tls).await;
        peer2
            .send_signal(&sample_join("WssSrv1", "bob", None))
            .await;

        let s1 = match peer1.recv_signal(500).await.unwrap() {
            ServerSignalMsg::StartPunch(msg) => msg,
            other => panic!("expected StartPunch for peer1, got {other:?}"),
        };
        let s2 = match peer2.recv_signal(500).await.unwrap() {
            ServerSignalMsg::StartPunch(msg) => msg,
            other => panic!("expected StartPunch for peer2, got {other:?}"),
        };
        assert_eq!(s1.session_id, s2.session_id);
        assert_eq!(s1.peer_label, "bob");
        assert_eq!(s2.peer_label, "alice");

        peer1.send_signal(&ClientSignalMsg::LeaveRoom).await;
        peer1.send_close().await;

        assert_eq!(
            peer2.recv_signal(500).await.unwrap(),
            ServerSignalMsg::PeerLeft
        );
        peer2.expect_close(500).await;

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn ws_and_wss_dual_listeners_share_rooms() {
        let pem = TempTlsPemFiles::create();
        let cancel = CancellationToken::new();
        let mut cfg = test_config();
        cfg.bind_ws = Some("127.0.0.1:0".parse().unwrap());
        cfg.bind_wss = Some("127.0.0.1:0".parse().unwrap());
        cfg.tls = Some(pem.tls_config());

        let (bound, handle) = start_signaling_server(cfg, cancel.clone()).await.unwrap();
        let ws_addr = bound.ws_addr.unwrap();
        let wss_addr = bound.wss_addr.unwrap();

        let mut peer_ws = TestWsClient::connect(ws_addr).await;
        peer_ws
            .send_signal(&sample_join("DualProto1", "ws-peer", None))
            .await;
        assert!(matches!(
            peer_ws.recv_signal(500).await.unwrap(),
            ServerSignalMsg::WaitingForPeer(_)
        ));

        let mut peer_wss = TestWsClient::connect_wss(wss_addr, test_client_tls_config()).await;
        peer_wss
            .send_signal(&sample_join("DualProto1", "wss-peer", None))
            .await;

        let s_ws = match peer_ws.recv_signal(500).await.unwrap() {
            ServerSignalMsg::StartPunch(msg) => msg,
            other => panic!("expected StartPunch for ws peer, got {other:?}"),
        };
        let s_wss = match peer_wss.recv_signal(500).await.unwrap() {
            ServerSignalMsg::StartPunch(msg) => msg,
            other => panic!("expected StartPunch for wss peer, got {other:?}"),
        };
        assert_eq!(s_ws.session_id, s_wss.session_id);
        assert_eq!(s_ws.peer_label, "wss-peer");
        assert_eq!(s_wss.peer_label, "ws-peer");

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn wss_server_requires_tls_config_and_rejects_plain_client() {
        let cancel = CancellationToken::new();
        let mut missing_tls_cfg = test_config();
        missing_tls_cfg.bind_ws = None;
        missing_tls_cfg.bind_wss = Some("127.0.0.1:0".parse().unwrap());
        missing_tls_cfg.tls = None;
        let err = start_signaling_server(missing_tls_cfg, cancel.clone())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);

        let pem = TempTlsPemFiles::create();
        let mut cfg = test_config();
        cfg.bind_ws = None;
        cfg.bind_wss = Some("127.0.0.1:0".parse().unwrap());
        cfg.tls = Some(pem.tls_config());

        let (bound, handle) = start_signaling_server(cfg, cancel.clone()).await.unwrap();
        let wss_addr = bound.wss_addr.unwrap();

        let mut plain_sock = TcpStream::connect(wss_addr).await.unwrap();
        let _ = plain_sock
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        let mut buf = Vec::new();
        let read_res =
            tokio::time::timeout(Duration::from_millis(500), plain_sock.read_to_end(&mut buf))
                .await;
        assert!(
            matches!(read_res, Ok(Ok(_)) | Ok(Err(_))),
            "expected TLS server to close connection on plain HTTP input, got {read_res:?}"
        );
        assert!(!buf.starts_with(b"HTTP/1.1 101"));

        // Subsequent valid wss client still pairs normally
        let mut valid_tls = TestWsClient::connect_wss(wss_addr, test_client_tls_config()).await;
        valid_tls
            .send_signal(&sample_join("AfterPlain", "tls-peer", None))
            .await;
        assert!(matches!(
            valid_tls.recv_signal(500).await.unwrap(),
            ServerSignalMsg::WaitingForPeer(_)
        ));

        cancel.cancel();
        handle.await.unwrap();
    }
}
