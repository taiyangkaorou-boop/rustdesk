//! Minimal RFC 5389 STUN Binding client and NAT classification helper.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::TransportError;

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_HEADER_LEN: usize = 20;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Coarse NAT behavior classification used to select P2P hole punch vs. UDP relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatType {
    /// Same reflexive address observed across distinct STUN servers (hole-punch friendly).
    DirectOrCone,
    /// Distinct external ports allocated per destination (requires relay fallback).
    Symmetric,
    /// Could not determine NAT behavior from STUN probes.
    Unknown,
}

/// Encodes a 20-byte RFC 5389 STUN Binding Request.
#[must_use]
pub fn encode_binding_request(tx_id: [u8; 12]) -> [u8; STUN_HEADER_LEN] {
    let mut pkt = [0u8; STUN_HEADER_LEN];
    pkt[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt[8..20].copy_from_slice(&tx_id);
    pkt
}

/// Decodes a STUN Binding Success Response, verifying `expected_tx_id` and extracting
/// `XOR-MAPPED-ADDRESS` (preferred) or `MAPPED-ADDRESS`.
///
/// # Errors
/// Returns [`TransportError::Io`] on malformed packets or transaction ID mismatch.
pub fn decode_binding_response(
    pkt: &[u8],
    expected_tx_id: [u8; 12],
) -> Result<SocketAddr, TransportError> {
    if pkt.len() < STUN_HEADER_LEN {
        return Err(TransportError::Io {
            context: "STUN response shorter than header",
        });
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let msg_len = usize::from(u16::from_be_bytes([pkt[2], pkt[3]]));
    let cookie = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if msg_type != STUN_BINDING_SUCCESS
        || cookie != STUN_MAGIC_COOKIE
        || pkt[8..20] != expected_tx_id
        || pkt.len() < STUN_HEADER_LEN + msg_len
    {
        return Err(TransportError::Io {
            context: "invalid STUN binding response header",
        });
    }

    let mut pos = STUN_HEADER_LEN;
    let end = STUN_HEADER_LEN + msg_len;
    let mut fallback = None;
    while pos + 4 <= end {
        let attr_type = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([pkt[pos + 2], pkt[pos + 3]]));
        pos += 4;
        if pos + attr_len > end {
            return Err(TransportError::Io {
                context: "truncated STUN attribute",
            });
        }
        let val = &pkt[pos..pos + attr_len];
        if attr_type == ATTR_XOR_MAPPED_ADDRESS {
            return parse_mapped_addr(val, true, expected_tx_id);
        }
        if attr_type == ATTR_MAPPED_ADDRESS && fallback.is_none() {
            fallback = parse_mapped_addr(val, false, expected_tx_id).ok();
        }
        pos += (attr_len + 3) & !3;
    }
    fallback.ok_or(TransportError::Io {
        context: "STUN response missing mapped address",
    })
}

/// Encodes a minimal STUN Binding Success Response with `XOR-MAPPED-ADDRESS` (used by tests and
/// embedded STUN responders).
#[must_use]
pub fn encode_binding_response(tx_id: [u8; 12], mapped: SocketAddr) -> Vec<u8> {
    let mut body = Vec::with_capacity(24);
    body.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    let xor_port = mapped.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    match mapped.ip() {
        IpAddr::V4(v4) => {
            body.extend_from_slice(&8u16.to_be_bytes());
            body.push(0);
            body.push(0x01);
            body.extend_from_slice(&xor_port.to_be_bytes());
            let raw = u32::from(v4) ^ STUN_MAGIC_COOKIE;
            body.extend_from_slice(&raw.to_be_bytes());
        }
        IpAddr::V6(v6) => {
            body.extend_from_slice(&20u16.to_be_bytes());
            body.push(0);
            body.push(0x02);
            body.extend_from_slice(&xor_port.to_be_bytes());
            let mask = ipv6_xor_mask(tx_id);
            let mut octets = v6.octets();
            for (b, m) in octets.iter_mut().zip(mask) {
                *b ^= m;
            }
            body.extend_from_slice(&octets);
        }
    }
    let mut pkt = Vec::with_capacity(STUN_HEADER_LEN + body.len());
    pkt.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
    pkt.extend_from_slice(&(body.len() as u16).to_be_bytes());
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(&tx_id);
    pkt.extend_from_slice(&body);
    pkt
}

/// Discovers the external reflexive UDP address seen by `stun_server`.
///
/// # Errors
/// Returns [`TransportError`] on timeout or malformed STUN response.
pub fn discover_reflexive_addr(
    socket: &UdpSocket,
    stun_server: SocketAddr,
    timeout: Duration,
) -> Result<SocketAddr, TransportError> {
    let tx_id = generate_tx_id();
    let req = encode_binding_request(tx_id);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(100)));
    socket
        .send_to(&req, stun_server)
        .map_err(|_| TransportError::Io {
            context: "STUN send_to",
        })?;
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 256];
    while Instant::now() < deadline {
        if let Ok((n, _)) = socket.recv_from(&mut buf)
            && let Ok(addr) = decode_binding_response(&buf[..n], tx_id)
        {
            return Ok(addr);
        }
    }
    Err(TransportError::Timeout)
}

/// Classifies NAT type by comparing reflexive addresses returned by two distinct STUN servers.
///
/// # Errors
/// Returns [`TransportError`] if the primary STUN query fails.
pub fn classify_nat(
    socket: &UdpSocket,
    stun_primary: SocketAddr,
    stun_secondary: SocketAddr,
    timeout: Duration,
) -> Result<(SocketAddr, NatType), TransportError> {
    let first = discover_reflexive_addr(socket, stun_primary, timeout)?;
    let Ok(second) = discover_reflexive_addr(socket, stun_secondary, timeout) else {
        return Ok((first, NatType::Unknown));
    };
    let nat = if first == second {
        NatType::DirectOrCone
    } else {
        NatType::Symmetric
    };
    Ok((first, nat))
}

fn parse_mapped_addr(
    val: &[u8],
    is_xor: bool,
    tx_id: [u8; 12],
) -> Result<SocketAddr, TransportError> {
    if val.len() < 4 {
        return Err(TransportError::Io {
            context: "STUN mapped address too short",
        });
    }
    let family = val[1];
    let raw_port = u16::from_be_bytes([val[2], val[3]]);
    let port = if is_xor {
        raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    match family {
        0x01 if val.len() >= 8 => {
            let mut raw = u32::from_be_bytes([val[4], val[5], val[6], val[7]]);
            if is_xor {
                raw ^= STUN_MAGIC_COOKIE;
            }
            Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(raw)), port))
        }
        0x02 if val.len() >= 20 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&val[4..20]);
            if is_xor {
                for (b, m) in octets.iter_mut().zip(ipv6_xor_mask(tx_id)) {
                    *b ^= m;
                }
            }
            Ok(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => Err(TransportError::Io {
            context: "unsupported STUN address family",
        }),
    }
}

fn ipv6_xor_mask(tx_id: [u8; 12]) -> [u8; 16] {
    let mut mask = [0u8; 16];
    mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    mask[4..16].copy_from_slice(&tx_id);
    mask
}

fn generate_tx_id() -> [u8; 12] {
    let now = protocol::monotonic_now_us();
    let mut tx = [0u8; 12];
    tx[0..8].copy_from_slice(&now.to_be_bytes());
    tx[8..12].copy_from_slice(&std::process::id().to_be_bytes());
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_xor_mapped_address_round_trips_v4_and_v6() {
        let tx = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let v4: SocketAddr = "203.0.113.42:51234".parse().unwrap();
        let pkt4 = encode_binding_response(tx, v4);
        assert_eq!(decode_binding_response(&pkt4, tx).unwrap(), v4);
        assert!(decode_binding_response(&pkt4, [0u8; 12]).is_err());

        let v6: SocketAddr = "[2001:db8::7]:4433".parse().unwrap();
        let pkt6 = encode_binding_response(tx, v6);
        assert_eq!(decode_binding_response(&pkt6, tx).unwrap(), v6);
    }
}
