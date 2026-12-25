//! Simultaneous UDP hole punching performed directly on the shared QUIC UDP socket.

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::TransportError;

const PUNCH_PROBE: &[u8; 4] = b"RDXP";
const PUNCH_ACK: &[u8; 4] = b"RDXA";

/// Parameters controlling simultaneous UDP hole punching.
#[derive(Debug, Clone)]
pub struct PunchConfig {
    /// Candidate peer UDP addresses to probe concurrently.
    pub peer_candidates: Vec<SocketAddr>,
    /// Total hole-punch timeout before falling back to relay.
    pub timeout: Duration,
    /// Interval between probe bursts.
    pub probe_interval: Duration,
}

/// Performs simultaneous UDP hole punching on `socket`, returning the winning peer address.
///
/// The returned `SocketAddr` is immediately reachable on `socket`, allowing the caller to hand
/// `socket` directly into [`crate::QuicServerEndpoint::from_udp_socket`] or
/// [`crate::QuicTransport::connect_with_udp_socket`].
///
/// # Errors
/// Returns [`TransportError::Timeout`] if no candidate responds within `cfg.timeout`.
pub fn punch_udp_hole(socket: &UdpSocket, cfg: &PunchConfig) -> Result<SocketAddr, TransportError> {
    if cfg.peer_candidates.is_empty() {
        return Err(TransportError::InvalidConfig {
            reason: "hole punch requires at least one peer candidate".to_owned(),
        });
    }
    let _ = socket.set_read_timeout(Some(Duration::from_millis(25)));
    let deadline = Instant::now() + cfg.timeout;
    let mut last_send = Instant::now() - cfg.probe_interval;
    let mut buf = [0u8; 64];

    while Instant::now() < deadline {
        if last_send.elapsed() >= cfg.probe_interval {
            last_send = Instant::now();
            for &candidate in &cfg.peer_candidates {
                let _ = socket.send_to(PUNCH_PROBE, candidate);
            }
        }
        let Ok((n, peer)) = socket.recv_from(&mut buf) else {
            continue;
        };
        if n == 4 && &buf[..4] == PUNCH_PROBE {
            let _ = socket.send_to(PUNCH_ACK, peer);
            return Ok(peer);
        }
        if n == 4 && &buf[..4] == PUNCH_ACK {
            return Ok(peer);
        }
    }
    Err(TransportError::Timeout)
}
