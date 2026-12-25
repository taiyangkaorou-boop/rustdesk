//! Self-signed TLS certificate generation and SHA-256 fingerprint pinning for QUIC.

use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use ring::digest::{SHA256, digest};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};

use crate::TransportError;

/// ALPN protocol identifier advertised by both host and client.
pub const ALPN_PROTOCOL: &[u8] = b"rdx1";

/// Bounded QUIC datagram send/receive buffer size (2 MiB) so large IDR keyframes never truncate.
const DATAGRAM_BUFFER_BYTES: usize = 2 * 1024 * 1024;

/// Client-side TLS certificate verification policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsVerificationMode {
    /// Rejects any host certificate whose SHA-256 fingerprint does not match.
    PinnedFingerprint([u8; 32]),
    /// Skips certificate verification (explicit opt-in for local LAN development only).
    InsecureSkipVerify,
}

/// Self-signed TLS certificate and PKCS#8 private key generated at host startup.
pub struct SelfSignedCert {
    cert_der: CertificateDer<'static>,
    key_der: PrivatePkcs8KeyDer<'static>,
    fingerprint: [u8; 32],
}

impl SelfSignedCert {
    /// Generates a fresh self-signed certificate covering `subject_alt_names`.
    ///
    /// # Errors
    /// Returns [`TransportError::Tls`] if certificate generation fails.
    pub fn generate(subject_alt_names: &[&str]) -> Result<Self, TransportError> {
        let names: Vec<String> = subject_alt_names.iter().map(|s| (*s).to_owned()).collect();
        let certified =
            rcgen::generate_simple_self_signed(names).map_err(|_| TransportError::Tls {
                context: "rcgen::generate_simple_self_signed",
            })?;
        let cert_bytes = certified.cert.der().to_vec();
        let fingerprint = sha256_array(&cert_bytes);
        let key_bytes = certified.key_pair.serialize_der();
        Ok(Self {
            cert_der: CertificateDer::from(cert_bytes),
            key_der: PrivatePkcs8KeyDer::from(key_bytes),
            fingerprint,
        })
    }

    /// Returns the raw 32-byte SHA-256 fingerprint of the certificate DER.
    #[must_use]
    pub const fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    /// Returns the lowercase hexadecimal SHA-256 fingerprint string.
    #[must_use]
    pub fn fingerprint_hex(&self) -> String {
        format_fingerprint_hex(&self.fingerprint)
    }
}

/// Formats a 32-byte SHA-256 digest as a 64-character lowercase hex string.
#[must_use]
pub fn format_fingerprint_hex(digest_bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest_bytes {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0F)] as char);
    }
    out
}

/// Parses a SHA-256 hex fingerprint (allowing optional `:` separators and mixed case).
///
/// # Errors
/// Returns [`TransportError::InvalidConfig`] if `input` is not exactly 32 hex-encoded bytes.
pub fn parse_fingerprint_hex(input: &str) -> Result<[u8; 32], TransportError> {
    let cleaned: String = input
        .chars()
        .filter(|c| *c != ':' && !c.is_whitespace())
        .collect();
    if cleaned.len() != 64 {
        return Err(TransportError::InvalidConfig {
            reason: format!(
                "SHA-256 cert fingerprint must be 64 hex chars, got {}",
                cleaned.len()
            ),
        });
    }
    let bytes = cleaned.as_bytes();
    let mut out = [0u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = decode_hex_nibble(bytes[idx * 2])?;
        let lo = decode_hex_nibble(bytes[idx * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_hex_nibble(byte: u8) -> Result<u8, TransportError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(TransportError::InvalidConfig {
            reason: "SHA-256 cert fingerprint contains non-hex character".to_owned(),
        }),
    }
}

fn sha256_array(data: &[u8]) -> [u8; 32] {
    let computed = digest(&SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(computed.as_ref());
    out
}

fn shared_transport_config() -> Result<Arc<quinn::TransportConfig>, TransportError> {
    let mut cfg = quinn::TransportConfig::default();
    cfg.keep_alive_interval(Some(Duration::from_secs(2)));
    let idle = Duration::from_secs(10)
        .try_into()
        .map_err(|_| TransportError::InvalidConfig {
            reason: "invalid idle timeout".to_owned(),
        })?;
    cfg.max_idle_timeout(Some(idle));
    cfg.datagram_receive_buffer_size(Some(DATAGRAM_BUFFER_BYTES));
    cfg.datagram_send_buffer_size(DATAGRAM_BUFFER_BYTES);
    cfg.initial_rtt(Duration::from_millis(20));
    Ok(Arc::new(cfg))
}

fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    // Deliberately use the pure-Rust/C `ring` provider instead of `aws-lc-rs` so builds do not
    // require CMake/NASM on Windows.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

pub(crate) fn build_server_config(
    cert: &SelfSignedCert,
) -> Result<quinn::ServerConfig, TransportError> {
    let provider = ring_crypto_provider();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| TransportError::Tls {
            context: "server TLS protocol versions",
        })?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert_der.clone()],
            PrivateKeyDer::Pkcs8(cert.key_der.clone_key()),
        )
        .map_err(|_| TransportError::Tls {
            context: "server TLS certificate",
        })?;
    tls.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];
    let quic_tls = QuicServerConfig::try_from(tls).map_err(|_| TransportError::Tls {
        context: "QuicServerConfig::try_from",
    })?;
    let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_tls));
    server_cfg.transport_config(shared_transport_config()?);
    Ok(server_cfg)
}

pub(crate) fn build_client_config(
    mode: TlsVerificationMode,
) -> Result<quinn::ClientConfig, TransportError> {
    let provider = ring_crypto_provider();
    let verifier = Arc::new(PinnedCertVerifier {
        mode,
        provider: Arc::clone(&provider),
    });
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| TransportError::Tls {
            context: "client TLS protocol versions",
        })?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];
    let quic_tls = QuicClientConfig::try_from(tls).map_err(|_| TransportError::Tls {
        context: "QuicClientConfig::try_from",
    })?;
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_tls));
    client_cfg.transport_config(shared_transport_config()?);
    Ok(client_cfg)
}

#[derive(Debug)]
struct PinnedCertVerifier {
    mode: TlsVerificationMode,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self.mode {
            TlsVerificationMode::InsecureSkipVerify => Ok(ServerCertVerified::assertion()),
            TlsVerificationMode::PinnedFingerprint(expected) => {
                let actual = sha256_array(end_entity.as_ref());
                if actual == expected {
                    Ok(ServerCertVerified::assertion())
                } else {
                    Err(rustls::Error::General(
                        "server certificate SHA-256 fingerprint mismatch".to_owned(),
                    ))
                }
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cert_fingerprint_round_trips_and_rejects_malformed_hex() {
        let cert = SelfSignedCert::generate(&["localhost"]).unwrap();
        let hex = cert.fingerprint_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(parse_fingerprint_hex(&hex).unwrap(), cert.fingerprint());

        let colon_upper: String = hex
            .to_ascii_uppercase()
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join(":");
        assert_eq!(
            parse_fingerprint_hex(&colon_upper).unwrap(),
            cert.fingerprint()
        );

        assert!(parse_fingerprint_hex("abcd").is_err());
        assert!(parse_fingerprint_hex(&"z".repeat(64)).is_err());
    }
}
