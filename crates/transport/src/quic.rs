//! QUIC (`quinn`) dual-plane transport running I/O on a dedicated background Tokio runtime.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::BytesMut;
use protocol::{
    ControlMessage, MAX_CONTROL_MESSAGE_BYTES, MAX_DATAGRAM_PAYLOAD, MEDIA_HEADER_LEN,
    MediaDatagram,
};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc;

use crate::handshake::{
    ClientHandshakeConfig, HostHandshakeConfig, NegotiatedSession, build_hello, evaluate_hello,
    validate_hello_ack,
};
use crate::quic_queue::{AtomicStats, BoundedRxQueue, PushOutcome};
use crate::tls::{SelfSignedCert, TlsVerificationMode, build_client_config, build_server_config};
use crate::{PacketTransport, TransportError, TransportStats};

const MEDIA_RX_CAPACITY: usize = 2048;
const CONTROL_QUEUE_CAPACITY: usize = 2048;
const CONTROL_READ_CHUNK: usize = 8 * 1024;

/// Configuration used by [`QuicTransport::connect`].
#[derive(Debug, Clone)]
pub struct QuicClientConfig {
    /// Remote host UDP address and port.
    pub server_addr: SocketAddr,
    /// TLS server name hint (e.g. `"rustdesk-host"` or IP string).
    pub server_name: String,
    /// Certificate verification mode (pinned SHA-256 or explicit LAN dev skip).
    pub tls_mode: TlsVerificationMode,
    /// Maximum wait time for QUIC handshake and control-stream creation.
    pub connect_timeout: Duration,
}

enum ControlWriteItem {
    Message(ControlMessage),
    Flush(std::sync::mpsc::SyncSender<()>),
}

/// Cloneable handle for sending unreliable media datagrams from a dedicated OS thread.
#[derive(Clone)]
pub struct QuicMediaSender {
    conn: quinn::Connection,
    stats: Arc<AtomicStats>,
    scratch: Arc<Mutex<BytesMut>>,
}

impl QuicMediaSender {
    /// Returns the maximum payload bytes accepted by the active QUIC path MTU.
    #[must_use]
    pub fn max_datagram_payload(&self) -> usize {
        self.conn
            .max_datagram_size()
            .and_then(|mtu| mtu.checked_sub(MEDIA_HEADER_LEN))
            .map_or(MAX_DATAGRAM_PAYLOAD, |avail| {
                avail.clamp(1, MAX_DATAGRAM_PAYLOAD)
            })
    }

    /// Encodes and transmits a media datagram without blocking.
    ///
    /// # Errors
    /// Returns [`TransportError`] if encoding fails, the datagram exceeds MTU, or the connection
    /// is closed.
    pub fn send_media(&self, datagram: MediaDatagram) -> Result<(), TransportError> {
        let mut buf = self.scratch.lock().unwrap_or_else(PoisonError::into_inner);
        buf.clear();
        datagram.encode_into(&mut buf)?;
        let encoded_len = buf.len();
        if let Some(max_size) = self.conn.max_datagram_size()
            && encoded_len > max_size
        {
            return Err(TransportError::DatagramTooLarge {
                size: encoded_len,
                max: max_size,
            });
        }
        let bytes = buf.split().freeze();
        drop(buf);
        self.conn.send_datagram(bytes).map_err(|err| match err {
            quinn::SendDatagramError::TooLarge => TransportError::DatagramTooLarge {
                size: encoded_len,
                max: self.conn.max_datagram_size().unwrap_or(0),
            },
            quinn::SendDatagramError::UnsupportedByPeer | quinn::SendDatagramError::Disabled => {
                TransportError::InvalidConfig {
                    reason: "QUIC datagrams disabled or unsupported by peer".to_owned(),
                }
            }
            quinn::SendDatagramError::ConnectionLost(_) => TransportError::ConnectionClosed,
        })?;
        self.stats.media_sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// Cloneable handle for enqueueing reliable control messages from any OS thread.
#[derive(Clone)]
pub struct QuicControlSender {
    tx: mpsc::Sender<ControlWriteItem>,
    stats: Arc<AtomicStats>,
}

impl QuicControlSender {
    /// Attempts to enqueue a reliable control message without blocking.
    ///
    /// # Errors
    /// Returns [`TransportError::Io`] if the bounded control queue is full or
    /// [`TransportError::ConnectionClosed`] if the control writer task stopped.
    pub fn try_send_control(&self, message: ControlMessage) -> Result<(), TransportError> {
        match self.tx.try_send(ControlWriteItem::Message(message)) {
            Ok(()) => {
                self.stats.control_sent.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => Err(TransportError::Io {
                context: "control send queue full",
            }),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(TransportError::ConnectionClosed),
        }
    }

    /// Enqueues a reliable control message, waiting briefly if the bounded queue is full.
    ///
    /// # Errors
    /// Returns [`TransportError`] if the connection closes before the message is accepted.
    pub fn send_control(&self, message: ControlMessage) -> Result<(), TransportError> {
        self.tx
            .blocking_send(ControlWriteItem::Message(message))
            .map_err(|_| TransportError::ConnectionClosed)?;
        self.stats.control_sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Waits up to `timeout` for all previously queued control messages to be written to QUIC.
    pub fn flush(&self, timeout: Duration) {
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel::<()>(1);
        if self.tx.try_send(ControlWriteItem::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(timeout);
        }
    }
}

/// QUIC-backed [`PacketTransport`] separating unreliable media datagrams from a reliable
/// bidirectional control stream.
pub struct QuicTransport {
    // Keeps the background Tokio I/O runtime alive for the lifetime of this transport.
    _runtime: Arc<Runtime>,
    conn: quinn::Connection,
    _endpoint: Option<quinn::Endpoint>,
    media_tx: QuicMediaSender,
    control_tx: QuicControlSender,
    media_rx: Arc<BoundedRxQueue<MediaDatagram>>,
    control_rx: Arc<BoundedRxQueue<ControlMessage>>,
    stats: Arc<AtomicStats>,
    closed: Arc<AtomicBool>,
}

impl QuicTransport {
    /// Connects to a remote [`QuicServerEndpoint`] and opens the bidirectional control stream.
    ///
    /// # Errors
    /// Returns [`TransportError`] if TLS configuration, socket binding, connection, or timeout
    /// fails.
    pub fn connect(config: QuicClientConfig) -> Result<Self, TransportError> {
        let bind_addr: SocketAddr = if config.server_addr.is_ipv4() {
            "0.0.0.0:0"
                .parse()
                .map_err(|_| TransportError::InvalidConfig {
                    reason: "invalid IPv4 bind address".to_owned(),
                })?
        } else {
            "[::]:0"
                .parse()
                .map_err(|_| TransportError::InvalidConfig {
                    reason: "invalid IPv6 bind address".to_owned(),
                })?
        };
        let socket = std::net::UdpSocket::bind(bind_addr).map_err(|_| TransportError::Io {
            context: "quinn client UdpSocket::bind",
        })?;
        Self::connect_with_udp_socket(socket, config)
    }

    /// Connects to a remote peer reusing an already-bound (e.g. STUN/hole-punched) [`std::net::UdpSocket`].
    ///
    /// # Errors
    /// Returns [`TransportError`] if TLS configuration, endpoint creation, or handshake fails.
    pub fn connect_with_udp_socket(
        socket: std::net::UdpSocket,
        config: QuicClientConfig,
    ) -> Result<Self, TransportError> {
        let runtime = build_io_runtime()?;
        let client_cfg = build_client_config(config.tls_mode)?;
        let (endpoint, conn, send, recv) = runtime.block_on(async {
            let mut endpoint = quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                None,
                socket,
                Arc::new(quinn::TokioRuntime),
            )
            .map_err(|_| TransportError::Io {
                context: "quinn client endpoint from socket",
            })?;
            endpoint.set_default_client_config(client_cfg);
            let connecting = endpoint
                .connect(config.server_addr, &config.server_name)
                .map_err(|_| TransportError::Io {
                    context: "quinn endpoint connect",
                })?;
            let conn = tokio::time::timeout(config.connect_timeout, connecting)
                .await
                .map_err(|_| TransportError::Timeout)?
                .map_err(|_| TransportError::Tls {
                    context: "QUIC client handshake",
                })?;
            let (send, recv) = tokio::time::timeout(config.connect_timeout, conn.open_bi())
                .await
                .map_err(|_| TransportError::Timeout)?
                .map_err(|_| TransportError::ConnectionClosed)?;
            Ok::<_, TransportError>((endpoint, conn, send, recv))
        })?;
        Ok(Self::from_parts(runtime, Some(endpoint), conn, send, recv))
    }

    fn from_parts(
        runtime: Arc<Runtime>,
        endpoint: Option<quinn::Endpoint>,
        conn: quinn::Connection,
        send_stream: quinn::SendStream,
        recv_stream: quinn::RecvStream,
    ) -> Self {
        let stats = Arc::new(AtomicStats::default());
        let media_rx = Arc::new(BoundedRxQueue::new(MEDIA_RX_CAPACITY, true));
        let control_rx = Arc::new(BoundedRxQueue::new(CONTROL_QUEUE_CAPACITY, false));
        let closed = Arc::new(AtomicBool::new(false));
        let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlWriteItem>(CONTROL_QUEUE_CAPACITY);

        spawn_io_tasks(
            &runtime,
            IoTaskArgs {
                conn: conn.clone(),
                send_stream,
                recv_stream,
                ctrl_rx,
                media_rx: Arc::clone(&media_rx),
                control_rx: Arc::clone(&control_rx),
                stats: Arc::clone(&stats),
                closed: Arc::clone(&closed),
            },
        );

        let media_tx = QuicMediaSender {
            conn: conn.clone(),
            stats: Arc::clone(&stats),
            scratch: Arc::new(Mutex::new(BytesMut::with_capacity(
                MEDIA_HEADER_LEN + MAX_DATAGRAM_PAYLOAD,
            ))),
        };
        let control_tx = QuicControlSender {
            tx: ctrl_tx,
            stats: Arc::clone(&stats),
        };

        Self {
            _runtime: runtime,
            conn,
            _endpoint: endpoint,
            media_tx,
            control_tx,
            media_rx,
            control_rx,
            stats,
            closed,
        }
    }

    /// Returns a cloneable sender handle for the unreliable media plane.
    #[must_use]
    pub fn media_sender(&self) -> QuicMediaSender {
        self.media_tx.clone()
    }

    /// Returns a cloneable sender handle for the reliable control plane.
    #[must_use]
    pub fn control_sender(&self) -> QuicControlSender {
        self.control_tx.clone()
    }

    /// Waits up to `timeout` for all queued control messages to be written to the QUIC stream.
    pub fn flush_control(&self, timeout: Duration) {
        self.control_tx.flush(timeout);
    }

    /// Receives the next media datagram, waiting up to `timeout`.
    ///
    /// # Errors
    /// Returns [`TransportError::ConnectionClosed`] when the peer disconnects.
    pub fn recv_media_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<MediaDatagram>, TransportError> {
        self.media_rx.pop_timeout(timeout)
    }

    /// Receives the next control message, waiting up to `timeout`.
    ///
    /// # Errors
    /// Returns [`TransportError::ConnectionClosed`] when the peer disconnects.
    pub fn recv_control_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<ControlMessage>, TransportError> {
        self.control_rx.pop_timeout(timeout)
    }

    /// Executes the client-side `Hello` / `HelloAck` control handshake.
    ///
    /// # Errors
    /// Returns [`TransportError`] on timeout, rejection, or unexpected control message.
    pub fn perform_client_handshake(
        &mut self,
        cfg: &ClientHandshakeConfig,
        timeout: Duration,
    ) -> Result<NegotiatedSession, TransportError> {
        self.send_control(ControlMessage::Hello(build_hello(cfg)))?;
        let Some(reply) = self.recv_control_timeout(timeout)? else {
            return Err(TransportError::Timeout);
        };
        match reply {
            ControlMessage::HelloAck(ack) => validate_hello_ack(&ack, cfg),
            ControlMessage::SessionError { code, message } => {
                Err(TransportError::HandshakeRejected { code, message })
            }
            _ => Err(TransportError::UnexpectedMessage {
                expected: "ControlMessage::HelloAck",
            }),
        }
    }

    /// Executes the host-side `Hello` / `HelloAck` control handshake.
    ///
    /// # Errors
    /// Returns [`TransportError`] on timeout, invalid handshake, or unexpected control message.
    pub fn perform_host_handshake(
        &mut self,
        cfg: &HostHandshakeConfig,
        timeout: Duration,
    ) -> Result<NegotiatedSession, TransportError> {
        let Some(msg) = self.recv_control_timeout(timeout)? else {
            return Err(TransportError::Timeout);
        };
        let ControlMessage::Hello(hello) = msg else {
            return Err(TransportError::UnexpectedMessage {
                expected: "ControlMessage::Hello",
            });
        };
        match evaluate_hello(&hello, cfg) {
            Ok(ack) => {
                let session = NegotiatedSession {
                    version: ack.selected_version,
                    codec: ack.selected_codec,
                    features: ack.features,
                    display: ack.display,
                };
                self.send_control(ControlMessage::HelloAck(ack))?;
                Ok(session)
            }
            Err((code, message)) => {
                let _ = self
                    .control_tx
                    .try_send_control(ControlMessage::SessionError {
                        code,
                        message: message.clone(),
                    });
                self.flush_control(Duration::from_millis(200));
                Err(TransportError::HandshakeRejected { code, message })
            }
        }
    }

    /// Gracefully closes the QUIC connection and wakes any waiting receivers.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.conn.close(0u32.into(), b"bye");
            self.media_rx.close();
            self.control_rx.close();
        }
    }

    /// Returns `true` if this transport connection has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

impl Drop for QuicTransport {
    fn drop(&mut self) {
        self.close();
    }
}

impl PacketTransport for QuicTransport {
    fn send_media(&mut self, datagram: MediaDatagram) -> Result<(), TransportError> {
        self.media_tx.send_media(datagram)
    }

    fn try_recv_media(&mut self) -> Result<Option<MediaDatagram>, TransportError> {
        self.media_rx.try_pop()
    }

    fn send_control(&mut self, message: ControlMessage) -> Result<(), TransportError> {
        self.control_tx.send_control(message)
    }

    fn try_recv_control(&mut self) -> Result<Option<ControlMessage>, TransportError> {
        self.control_rx.try_pop()
    }

    fn stats(&self) -> TransportStats {
        self.stats.snapshot(&self.conn)
    }
}

/// Host-side QUIC listener owning a self-signed certificate and background Tokio runtime.
pub struct QuicServerEndpoint {
    runtime: Arc<Runtime>,
    endpoint: quinn::Endpoint,
    cert: SelfSignedCert,
}

impl QuicServerEndpoint {
    /// Generates a self-signed TLS certificate and binds a QUIC UDP listener to `addr`.
    ///
    /// # Errors
    /// Returns [`TransportError`] if certificate generation or socket binding fails.
    pub fn bind(addr: SocketAddr) -> Result<Self, TransportError> {
        let socket = std::net::UdpSocket::bind(addr).map_err(|_| TransportError::Io {
            context: "quinn server UdpSocket::bind",
        })?;
        Self::from_udp_socket(socket)
    }

    /// Creates a QUIC server endpoint reusing an existing (e.g. hole-punched) [`std::net::UdpSocket`].
    ///
    /// # Errors
    /// Returns [`TransportError`] if certificate generation or endpoint creation fails.
    pub fn from_udp_socket(socket: std::net::UdpSocket) -> Result<Self, TransportError> {
        let runtime = build_io_runtime()?;
        let cert = SelfSignedCert::generate(&["localhost", "rustdesk-host"])?;
        let server_cfg = build_server_config(&cert)?;
        let endpoint = runtime.block_on(async {
            quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(server_cfg),
                socket,
                Arc::new(quinn::TokioRuntime),
            )
            .map_err(|_| TransportError::Io {
                context: "quinn server endpoint from socket",
            })
        })?;
        Ok(Self {
            runtime,
            endpoint,
            cert,
        })
    }

    /// Returns the local UDP socket address bound by this listener.
    ///
    /// # Errors
    /// Returns [`TransportError::Io`] if querying the OS socket address fails.
    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        self.endpoint.local_addr().map_err(|_| TransportError::Io {
            context: "quinn endpoint local_addr",
        })
    }

    /// Returns the raw SHA-256 certificate fingerprint for client pinning.
    #[must_use]
    pub const fn cert_fingerprint(&self) -> [u8; 32] {
        self.cert.fingerprint()
    }

    /// Returns the lowercase hexadecimal SHA-256 certificate fingerprint.
    #[must_use]
    pub fn cert_fingerprint_hex(&self) -> String {
        self.cert.fingerprint_hex()
    }

    /// Waits up to `timeout` for a client connection and its bidirectional control stream.
    ///
    /// # Errors
    /// Returns [`TransportError`] if the listener is closed or accepting the stream fails.
    pub fn accept_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<QuicTransport>, TransportError> {
        let accepted = self.runtime.block_on(async {
            let incoming = match tokio::time::timeout(timeout, self.endpoint.accept()).await {
                Ok(Some(inc)) => inc,
                Ok(None) => return Err(TransportError::ConnectionClosed),
                Err(_) => return Ok(None),
            };
            let conn = tokio::time::timeout(Duration::from_secs(5), incoming)
                .await
                .map_err(|_| TransportError::Timeout)?
                .map_err(|_| TransportError::Tls {
                    context: "QUIC server handshake",
                })?;
            let (send, recv) = tokio::time::timeout(Duration::from_secs(5), conn.accept_bi())
                .await
                .map_err(|_| TransportError::Timeout)?
                .map_err(|_| TransportError::ConnectionClosed)?;
            Ok(Some((conn, send, recv)))
        })?;
        Ok(accepted.map(|(conn, send, recv)| {
            QuicTransport::from_parts(Arc::clone(&self.runtime), None, conn, send, recv)
        }))
    }

    /// Closes the listener endpoint.
    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"shutdown");
    }
}

impl Drop for QuicServerEndpoint {
    fn drop(&mut self) {
        self.close();
    }
}

struct IoTaskArgs {
    conn: quinn::Connection,
    send_stream: quinn::SendStream,
    recv_stream: quinn::RecvStream,
    ctrl_rx: mpsc::Receiver<ControlWriteItem>,
    media_rx: Arc<BoundedRxQueue<MediaDatagram>>,
    control_rx: Arc<BoundedRxQueue<ControlMessage>>,
    stats: Arc<AtomicStats>,
    closed: Arc<AtomicBool>,
}

fn build_io_runtime() -> Result<Arc<Runtime>, TransportError> {
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("rdx-quic-io")
        .enable_all()
        .build()
        .map_err(|_| TransportError::Io {
            context: "build Tokio QUIC runtime",
        })?;
    Ok(Arc::new(runtime))
}

fn spawn_io_tasks(runtime: &Runtime, args: IoTaskArgs) {
    let media_conn = args.conn;
    let media_rx = args.media_rx;
    let media_stats = Arc::clone(&args.stats);
    let media_closed = Arc::clone(&args.closed);
    runtime.spawn(async move {
        while let Ok(bytes) = media_conn.read_datagram().await {
            match MediaDatagram::decode(bytes) {
                Ok(dg) => {
                    if matches!(media_rx.push(dg), PushOutcome::Enqueued) {
                        media_stats.media_received.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(err) => tracing::trace!(error = %err, "dropped malformed media datagram"),
            }
        }
        media_closed.store(true, Ordering::Release);
        media_rx.close();
    });

    let send_stream = args.send_stream;
    let ctrl_rx = args.ctrl_rx;
    runtime.spawn(async move {
        run_control_writer(send_stream, ctrl_rx).await;
    });

    let recv_stream = args.recv_stream;
    let control_rx = args.control_rx;
    let ctrl_stats = args.stats;
    let ctrl_closed = args.closed;
    runtime.spawn(async move {
        run_control_reader(recv_stream, control_rx, ctrl_stats).await;
        ctrl_closed.store(true, Ordering::Release);
    });
}

async fn run_control_writer(
    mut send_stream: quinn::SendStream,
    mut ctrl_rx: mpsc::Receiver<ControlWriteItem>,
) {
    let mut scratch = BytesMut::with_capacity(1024);
    while let Some(item) = ctrl_rx.recv().await {
        match item {
            ControlWriteItem::Message(msg) => {
                scratch.clear();
                if let Err(err) = msg.encode_into(&mut scratch) {
                    tracing::warn!(error = %err, "failed to encode control message");
                    continue;
                }
                if send_stream.write_all(&scratch).await.is_err() {
                    break;
                }
            }
            ControlWriteItem::Flush(ack) => {
                let _ = ack.send(());
            }
        }
    }
    let _ = send_stream.finish();
}

async fn enqueue_control_message(
    control_rx: &BoundedRxQueue<ControlMessage>,
    stats: &AtomicStats,
    mut msg: ControlMessage,
) -> bool {
    loop {
        match control_rx.push(msg) {
            PushOutcome::Enqueued => {
                stats.control_received.fetch_add(1, Ordering::Relaxed);
                return true;
            }
            PushOutcome::Full(returned) => {
                if control_rx.is_closed() {
                    return false;
                }
                msg = returned;
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            PushOutcome::Closed => return false,
        }
    }
}

async fn run_control_reader(
    mut recv_stream: quinn::RecvStream,
    control_rx: Arc<BoundedRxQueue<ControlMessage>>,
    stats: Arc<AtomicStats>,
) {
    let mut pending = BytesMut::with_capacity(CONTROL_READ_CHUNK);
    let mut chunk = [0u8; CONTROL_READ_CHUNK];
    loop {
        let Ok(Some(n)) = recv_stream.read(&mut chunk).await else {
            break;
        };
        if pending.len() + n > MAX_CONTROL_MESSAGE_BYTES + 1024 {
            tracing::warn!("control stream buffer exceeded safety bound");
            break;
        }
        pending.extend_from_slice(&chunk[..n]);
        loop {
            match ControlMessage::try_decode_stream(&mut pending) {
                Ok(Some(msg)) => {
                    if !enqueue_control_message(&control_rx, &stats, msg).await {
                        return;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(error = %err, "control stream decode error");
                    control_rx.close();
                    return;
                }
            }
        }
    }
    control_rx.close();
}
