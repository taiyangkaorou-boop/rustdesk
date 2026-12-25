//! Encoding and parsing of `rdx://` one-click remote invite URIs.

use std::net::SocketAddr;

use thiserror::Error;

/// URI scheme used by RustDesk-Next invite strings.
pub const INVITE_SCHEME: &str = "rdx://";

/// Errors returned while parsing an invite URI or direct connection target.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum InviteError {
    /// Input does not start with `rdx://`.
    #[error("invite URI must start with `rdx://`")]
    InvalidScheme,
    /// Address portion after `rdx://` is empty.
    #[error("missing host address in invite URI")]
    MissingAddress,
    /// Address could not be parsed as `ip:port`.
    #[error("invalid socket address: {0}")]
    InvalidAddress(String),
    /// Required `token` query parameter is missing or empty.
    #[error("missing `token` parameter in invite URI")]
    MissingToken,
    /// SHA-256 fingerprint is not 64 hex characters after stripping separators.
    #[error("invalid TLS SHA-256 fingerprint (expected 64 hex chars)")]
    InvalidFingerprint,
    /// Query parameter is malformed or contains an invalid percent escape.
    #[error("invalid query parameter: {0}")]
    InvalidQueryParam(String),
}

/// Structured representation of an `rdx://<host:port>?token=...` invite string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteUri {
    /// Host QUIC endpoint address (`ip:port`).
    pub addr: SocketAddr,
    /// Shared session authentication token.
    pub token: String,
    /// Optional lowercase 64-hex SHA-256 TLS certificate fingerprint.
    pub cert_fingerprint: Option<String>,
    /// Optional rendezvous server address.
    pub rendezvous: Option<SocketAddr>,
    /// Optional peer identifier registered on the rendezvous server.
    pub peer_id: Option<String>,
    /// Optional UDP relay server address.
    pub relay: Option<SocketAddr>,
}

/// Result of parsing the smart connection input box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedConnectInput {
    /// Full `rdx://` invite URI containing address and optional token/fingerprint.
    Invite(InviteUri),
    /// Plain `ip:port` socket address.
    DirectAddr(SocketAddr),
}

impl InviteUri {
    /// Encodes this invite into a shareable `rdx://` URI string.
    #[must_use]
    pub fn format(&self) -> String {
        let mut out = format!(
            "{INVITE_SCHEME}{}?token={}",
            self.addr,
            pct_encode(&self.token)
        );
        if let Some(fp) = &self.cert_fingerprint
            && let Ok(norm) = normalize_fingerprint_hex(fp)
        {
            out.push_str("&fp=");
            out.push_str(&norm);
        }
        if let Some(rdv) = self.rendezvous {
            out.push_str("&rdv=");
            out.push_str(&rdv.to_string());
        }
        if let Some(peer) = &self.peer_id
            && !peer.trim().is_empty()
        {
            out.push_str("&peer=");
            out.push_str(&pct_encode(peer.trim()));
        }
        if let Some(relay) = self.relay {
            out.push_str("&relay=");
            out.push_str(&relay.to_string());
        }
        out
    }

    /// Parses an `rdx://` invite URI string into an [`InviteUri`].
    ///
    /// # Errors
    /// Returns [`InviteError`] if the scheme, address, token, or optional fields are invalid.
    pub fn parse(raw: &str) -> Result<Self, InviteError> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix(INVITE_SCHEME)
            .ok_or(InviteError::InvalidScheme)?;
        let (addr_part, query_part) = match rest.split_once('?') {
            Some((a, q)) => (a.trim(), q),
            None => (rest.trim(), ""),
        };
        if addr_part.is_empty() {
            return Err(InviteError::MissingAddress);
        }
        let addr: SocketAddr = addr_part
            .parse()
            .map_err(|_| InviteError::InvalidAddress(addr_part.to_owned()))?;
        let mut out = Self {
            addr,
            token: String::new(),
            cert_fingerprint: None,
            rendezvous: None,
            peer_id: None,
            relay: None,
        };
        apply_query(&mut out, query_part)?;
        if out.token.is_empty() {
            return Err(InviteError::MissingToken);
        }
        Ok(out)
    }
}

/// Parses either a full `rdx://` invite URI or a plain `ip:port` socket address.
///
/// # Errors
/// Returns [`InviteError`] when input matches neither format validly.
pub fn parse_connect_input(raw: &str) -> Result<ParsedConnectInput, InviteError> {
    let trimmed = raw.trim();
    if trimmed.starts_with(INVITE_SCHEME) {
        return InviteUri::parse(trimmed).map(ParsedConnectInput::Invite);
    }
    let addr: SocketAddr = trimmed
        .parse()
        .map_err(|_| InviteError::InvalidAddress(trimmed.to_owned()))?;
    Ok(ParsedConnectInput::DirectAddr(addr))
}

/// Validates and normalizes a SHA-256 certificate fingerprint to 64 lowercase hex chars.
///
/// Accepts optional `:`, `-`, and ASCII whitespace separators.
///
/// # Errors
/// Returns [`InviteError::InvalidFingerprint`] if the stripped length is not 64 or contains
/// non-hex characters.
pub fn normalize_fingerprint_hex(raw: &str) -> Result<String, InviteError> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | ' ' | '\t' | '\r' | '\n'))
        .collect();
    if cleaned.len() != 64 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(InviteError::InvalidFingerprint);
    }
    Ok(cleaned.to_ascii_lowercase())
}

fn apply_query(out: &mut InviteUri, query: &str) -> Result<(), InviteError> {
    if query.is_empty() {
        return Ok(());
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| InviteError::InvalidQueryParam(pair.to_owned()))?;
        let decoded = pct_decode(v)?;
        match k {
            "token" => out.token = decoded,
            "fp" => {
                if !decoded.is_empty() {
                    out.cert_fingerprint = Some(normalize_fingerprint_hex(&decoded)?);
                }
            }
            "rdv" => out.rendezvous = Some(parse_socket_param("rdv", &decoded)?),
            "peer" => {
                if !decoded.is_empty() {
                    out.peer_id = Some(decoded);
                }
            }
            "relay" => out.relay = Some(parse_socket_param("relay", &decoded)?),
            _ => {}
        }
    }
    Ok(())
}

fn parse_socket_param(key: &str, value: &str) -> Result<SocketAddr, InviteError> {
    value
        .parse()
        .map_err(|_| InviteError::InvalidQueryParam(format!("{key}={value}")))
}

fn pct_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(hex_upper(byte >> 4));
            out.push(hex_upper(byte & 0x0F));
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

fn pct_decode(input: &str) -> Result<String, InviteError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err(InviteError::InvalidQueryParam(input.to_owned()));
            }
            let hi = from_hex(bytes[idx + 1])
                .ok_or_else(|| InviteError::InvalidQueryParam(input.to_owned()))?;
            let lo = from_hex(bytes[idx + 2])
                .ok_or_else(|| InviteError::InvalidQueryParam(input.to_owned()))?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).map_err(|_| InviteError::InvalidQueryParam(input.to_owned()))
}

const fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_round_trip_with_special_token_chars() {
        let invite = InviteUri {
            addr: "192.168.1.50:9443".parse().unwrap(),
            token: "p@ss+w0rd=1&2%3".to_owned(),
            cert_fingerprint: Some("ab".repeat(32)),
            rendezvous: Some("203.0.113.10:21116".parse().unwrap()),
            peer_id: Some("office pc #1".to_owned()),
            relay: Some("203.0.113.11:21117".parse().unwrap()),
        };
        let encoded = invite.format();
        let decoded = InviteUri::parse(&encoded).unwrap();
        assert_eq!(decoded, invite);
    }

    #[test]
    fn normalize_fingerprint_strips_colons_and_lowercases() {
        let raw = "AA:BB:".repeat(10) + "CC-DD-" + &"EF".repeat(10);
        let norm = normalize_fingerprint_hex(&raw).unwrap();
        assert_eq!(norm.len(), 64);
        assert!(norm.starts_with("aabb"));
        assert!(norm.ends_with("efef"));
    }

    #[test]
    fn parse_connect_input_supports_direct_addr_and_invite() {
        let direct = parse_connect_input("127.0.0.1:9443").unwrap();
        assert_eq!(
            direct,
            ParsedConnectInput::DirectAddr("127.0.0.1:9443".parse().unwrap())
        );
        let invite = parse_connect_input("rdx://127.0.0.1:9443?token=abc").unwrap();
        assert!(matches!(invite, ParsedConnectInput::Invite(_)));
    }

    #[test]
    fn parse_rejects_malformed_inputs() {
        assert_eq!(
            InviteUri::parse("http://127.0.0.1:9443?token=a"),
            Err(InviteError::InvalidScheme)
        );
        assert_eq!(
            InviteUri::parse("rdx://?token=a"),
            Err(InviteError::MissingAddress)
        );
        assert_eq!(
            InviteUri::parse("rdx://127.0.0.1:9443"),
            Err(InviteError::MissingToken)
        );
        assert_eq!(
            InviteUri::parse("rdx://127.0.0.1:9443?token=a&fp=1234"),
            Err(InviteError::InvalidFingerprint)
        );
    }
}
