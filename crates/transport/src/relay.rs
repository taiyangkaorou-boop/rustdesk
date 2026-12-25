//! Lightweight UDP relay fallback forwarding encrypted QUIC datagrams for Symmetric NATs.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::TransportError;

const RELAY_MAGIC: &[u8; 4] = b"RDRL";
const ROLE_HOST: u8 = 1;
const ROLE_CLIENT: u8 = 2;
const RELAY_ACK: &[u8; 4] = b"RDRO";

/// Registers `socket` with a [`UdpRelayServer`] for `session_id` before starting QUIC traffic.
///
/// # Errors
/// Returns [`TransportError`] if registration times out or socket I/O fails.
pub fn register_relay_peer(
    socket: &UdpSocket,
    relay_addr: SocketAddr,
    session_id: u64,
    is_host: bool,
    timeout: Duration,
) -> Result<(), TransportError> {
    let mut pkt = [0u8; 13];
    pkt[0..4].copy_from_slice(RELAY_MAGIC);
    pkt[4] = if is_host { ROLE_HOST } else { ROLE_CLIENT };
    pkt[5..13].copy_from_slice(&session_id.to_be_bytes());
    let _ = socket.set_read_timeout(Some(timeout));
    socket
        .send_to(&pkt, relay_addr)
        .map_err(|_| TransportError::Io {
            context: "relay register send_to",
        })?;
    let mut ack = [0u8; 16];
    let (n, _) = socket
        .recv_from(&mut ack)
        .map_err(|_| TransportError::Timeout)?;
    if n == 4 && &ack[..4] == RELAY_ACK {
        Ok(())
    } else {
        Err(TransportError::Io {
            context: "unexpected relay register ack",
        })
    }
}

#[derive(Default)]
struct RelayPair {
    host: Option<SocketAddr>,
    client: Option<SocketAddr>,
}

/// Embeddable UDP packet relay pairing host/client sockets by `session_id` without decrypting
/// end-to-end QUIC TLS 1.3 payloads.
pub struct UdpRelayServer {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl UdpRelayServer {
    /// Binds and spawns a relay forwarding thread on `bind_addr`.
    ///
    /// # Errors
    /// Returns [`TransportError::Io`] if binding or spawning fails.
    pub fn bind(bind_addr: SocketAddr) -> Result<Self, TransportError> {
        let socket = UdpSocket::bind(bind_addr).map_err(|_| TransportError::Io {
            context: "UdpRelayServer::bind",
        })?;
        let local_addr = socket.local_addr().map_err(|_| TransportError::Io {
            context: "UdpRelayServer::local_addr",
        })?;
        let _ = socket.set_read_timeout(Some(Duration::from_millis(50)));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("rdx-udp-relay".to_owned())
            .spawn(move || run_relay_loop(socket, stop_ref))
            .map_err(|_| TransportError::Io {
                context: "spawn rdx-udp-relay",
            })?;
        Ok(Self {
            local_addr,
            stop,
            handle: Some(handle),
        })
    }

    /// Returns the UDP address clients and hosts should register against.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for UdpRelayServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_relay_loop(socket: UdpSocket, stop: Arc<AtomicBool>) {
    let mut pairs: HashMap<u64, RelayPair> = HashMap::new();
    let mut peers: HashMap<SocketAddr, u64> = HashMap::new();
    let mut buf = [0u8; 2048];

    while !stop.load(Ordering::Acquire) {
        let Ok((n, src)) = socket.recv_from(&mut buf) else {
            continue;
        };
        if n == 13 && &buf[0..4] == RELAY_MAGIC {
            let role = buf[4];
            let session_id = u64::from_be_bytes([
                buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11], buf[12],
            ]);
            let entry = pairs.entry(session_id).or_default();
            if role == ROLE_HOST {
                entry.host = Some(src);
            } else {
                entry.client = Some(src);
            }
            peers.insert(src, session_id);
            let _ = socket.send_to(RELAY_ACK, src);
            continue;
        }
        let Some(&session_id) = peers.get(&src) else {
            continue;
        };
        let Some(pair) = pairs.get(&session_id) else {
            continue;
        };
        let dst = if pair.host == Some(src) {
            pair.client
        } else {
            pair.host
        };
        if let Some(target) = dst {
            let _ = socket.send_to(&buf[..n], target);
        }
    }
}
