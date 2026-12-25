//! Lightweight UDP rendezvous signaling server and client for P2P address exchange.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bytes::{BufMut, BytesMut};

use crate::TransportError;

const SIG_MAGIC: &[u8; 4] = b"RDSG";
const MSG_REGISTER_HOST: u8 = 1;
const MSG_LOOKUP_PEER: u8 = 2;
const MSG_REGISTER_ACK: u8 = 3;
const MSG_PEER_READY: u8 = 4;

/// Peer discovery payload exchanged via [`RendezvousServer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerMatch {
    /// Host UDP candidate addresses.
    pub host_candidates: Vec<SocketAddr>,
    /// Host SHA-256 certificate fingerprint for automatic TLS pinning.
    pub cert_fingerprint: [u8; 32],
    /// Optional relay address provided by the rendezvous server.
    pub relay_addr: Option<SocketAddr>,
}

/// Embeddable UDP rendezvous server pairing hosts and clients by `peer_id`.
pub struct RendezvousServer {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

struct RegisteredHost {
    candidates: Vec<SocketAddr>,
    cert_fingerprint: [u8; 32],
}

impl RendezvousServer {
    /// Binds and starts a rendezvous signaling loop on `bind_addr`.
    ///
    /// # Errors
    /// Returns [`TransportError::Io`] if binding or spawning fails.
    pub fn bind(
        bind_addr: SocketAddr,
        relay_addr: Option<SocketAddr>,
    ) -> Result<Self, TransportError> {
        let socket = UdpSocket::bind(bind_addr).map_err(|_| TransportError::Io {
            context: "RendezvousServer::bind",
        })?;
        let local_addr = socket.local_addr().map_err(|_| TransportError::Io {
            context: "RendezvousServer::local_addr",
        })?;
        let _ = socket.set_read_timeout(Some(Duration::from_millis(50)));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("rdx-rendezvous".to_owned())
            .spawn(move || run_rendezvous_loop(socket, relay_addr, stop_ref))
            .map_err(|_| TransportError::Io {
                context: "spawn rdx-rendezvous",
            })?;
        Ok(Self {
            local_addr,
            stop,
            handle: Some(handle),
        })
    }

    /// Returns the local UDP socket address bound by this rendezvous server.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for RendezvousServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Registers a host `peer_id`, candidate addresses, and certificate fingerprint.
///
/// # Errors
/// Returns [`TransportError`] on timeout or malformed server acknowledgement.
pub fn rendezvous_register_host(
    server_addr: SocketAddr,
    peer_id: &str,
    candidates: &[SocketAddr],
    cert_fingerprint: [u8; 32],
    timeout: Duration,
) -> Result<(), TransportError> {
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|_| TransportError::Io {
        context: "rendezvous client bind",
    })?;
    let _ = sock.set_read_timeout(Some(timeout));
    let mut buf = BytesMut::with_capacity(128);
    buf.put_slice(SIG_MAGIC);
    buf.put_u8(MSG_REGISTER_HOST);
    write_str(&mut buf, peer_id)?;
    buf.put_slice(&cert_fingerprint);
    write_addrs(&mut buf, candidates)?;
    sock.send_to(&buf, server_addr)
        .map_err(|_| TransportError::Io {
            context: "rendezvous register send_to",
        })?;
    let mut ack = [0u8; 16];
    let (n, _) = sock
        .recv_from(&mut ack)
        .map_err(|_| TransportError::Timeout)?;
    if n >= 5 && &ack[0..4] == SIG_MAGIC && ack[4] == MSG_REGISTER_ACK {
        Ok(())
    } else {
        Err(TransportError::Io {
            context: "invalid rendezvous register ack",
        })
    }
}

/// Looks up a registered host by `peer_id`.
///
/// # Errors
/// Returns [`TransportError`] if the peer is unknown, timed out, or malformed.
pub fn rendezvous_lookup_peer(
    server_addr: SocketAddr,
    peer_id: &str,
    timeout: Duration,
) -> Result<PeerMatch, TransportError> {
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|_| TransportError::Io {
        context: "rendezvous lookup bind",
    })?;
    let _ = sock.set_read_timeout(Some(timeout));
    let mut buf = BytesMut::with_capacity(64);
    buf.put_slice(SIG_MAGIC);
    buf.put_u8(MSG_LOOKUP_PEER);
    write_str(&mut buf, peer_id)?;
    sock.send_to(&buf, server_addr)
        .map_err(|_| TransportError::Io {
            context: "rendezvous lookup send_to",
        })?;
    let mut resp = [0u8; 1024];
    let (n, _) = sock
        .recv_from(&mut resp)
        .map_err(|_| TransportError::Timeout)?;
    decode_peer_ready(&resp[..n])
}

fn run_rendezvous_loop(socket: UdpSocket, relay_addr: Option<SocketAddr>, stop: Arc<AtomicBool>) {
    let mut hosts: HashMap<String, RegisteredHost> = HashMap::new();
    let mut buf = [0u8; 1024];

    while !stop.load(Ordering::Acquire) {
        let Ok((n, src)) = socket.recv_from(&mut buf) else {
            continue;
        };
        if n < 5 || &buf[0..4] != SIG_MAGIC {
            continue;
        }
        match buf[4] {
            MSG_REGISTER_HOST => {
                if let Ok((peer_id, host)) = decode_register_host(&buf[5..n]) {
                    hosts.insert(peer_id, host);
                    let mut ack = [0u8; 5];
                    ack[0..4].copy_from_slice(SIG_MAGIC);
                    ack[4] = MSG_REGISTER_ACK;
                    let _ = socket.send_to(&ack, src);
                }
            }
            MSG_LOOKUP_PEER => {
                let mut pos = 5;
                if let Ok(peer_id) = read_str(&buf[..n], &mut pos)
                    && let Some(host) = hosts.get(&peer_id)
                {
                    let mut out = BytesMut::with_capacity(128);
                    out.put_slice(SIG_MAGIC);
                    out.put_u8(MSG_PEER_READY);
                    out.put_slice(&host.cert_fingerprint);
                    let _ = write_addrs(&mut out, &host.candidates);
                    match relay_addr {
                        Some(addr) => {
                            out.put_u8(1);
                            let _ = write_addrs(&mut out, &[addr]);
                        }
                        None => out.put_u8(0),
                    }
                    let _ = socket.send_to(&out, src);
                }
            }
            _ => {}
        }
    }
}

fn write_str(dst: &mut BytesMut, s: &str) -> Result<(), TransportError> {
    if s.len() > 128 {
        return Err(TransportError::InvalidConfig {
            reason: "peer_id too long".to_owned(),
        });
    }
    dst.put_u8(s.len() as u8);
    dst.put_slice(s.as_bytes());
    Ok(())
}

fn read_str(src: &[u8], pos: &mut usize) -> Result<String, TransportError> {
    if *pos >= src.len() {
        return Err(TransportError::Io {
            context: "truncated rendezvous string length",
        });
    }
    let len = usize::from(src[*pos]);
    *pos += 1;
    if *pos + len > src.len() {
        return Err(TransportError::Io {
            context: "truncated rendezvous string",
        });
    }
    let s = std::str::from_utf8(&src[*pos..*pos + len]).map_err(|_| TransportError::Io {
        context: "invalid UTF-8 peer_id",
    })?;
    *pos += len;
    Ok(s.to_owned())
}

fn write_addrs(dst: &mut BytesMut, addrs: &[SocketAddr]) -> Result<(), TransportError> {
    if addrs.len() > 16 {
        return Err(TransportError::InvalidConfig {
            reason: "too many candidate addresses".to_owned(),
        });
    }
    dst.put_u8(addrs.len() as u8);
    for addr in addrs {
        let s = addr.to_string();
        write_str(dst, &s)?;
    }
    Ok(())
}

fn read_addrs(src: &[u8], pos: &mut usize) -> Result<Vec<SocketAddr>, TransportError> {
    if *pos >= src.len() {
        return Err(TransportError::Io {
            context: "truncated candidate list",
        });
    }
    let count = usize::from(src[*pos]);
    *pos += 1;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let raw = read_str(src, pos)?;
        let addr: SocketAddr = raw.parse().map_err(|_| TransportError::Io {
            context: "invalid candidate SocketAddr",
        })?;
        out.push(addr);
    }
    Ok(out)
}

fn decode_register_host(body: &[u8]) -> Result<(String, RegisteredHost), TransportError> {
    let mut pos = 0;
    let peer_id = read_str(body, &mut pos)?;
    if pos + 32 > body.len() {
        return Err(TransportError::Io {
            context: "truncated cert fingerprint",
        });
    }
    let mut cert_fingerprint = [0u8; 32];
    cert_fingerprint.copy_from_slice(&body[pos..pos + 32]);
    pos += 32;
    let candidates = read_addrs(body, &mut pos)?;
    Ok((
        peer_id,
        RegisteredHost {
            candidates,
            cert_fingerprint,
        },
    ))
}

fn decode_peer_ready(pkt: &[u8]) -> Result<PeerMatch, TransportError> {
    if pkt.len() < 37 || &pkt[0..4] != SIG_MAGIC || pkt[4] != MSG_PEER_READY {
        return Err(TransportError::Io {
            context: "invalid rendezvous peer ready response",
        });
    }
    let mut pos = 5;
    let mut cert_fingerprint = [0u8; 32];
    cert_fingerprint.copy_from_slice(&pkt[pos..pos + 32]);
    pos += 32;
    let host_candidates = read_addrs(pkt, &mut pos)?;
    let relay_addr = if pos < pkt.len() && pkt[pos] == 1 {
        pos += 1;
        read_addrs(pkt, &mut pos)?.into_iter().next()
    } else {
        None
    };
    Ok(PeerMatch {
        host_candidates,
        cert_fingerprint,
        relay_addr,
    })
}
