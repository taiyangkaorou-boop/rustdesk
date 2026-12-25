//! Error types for media-plane and control-plane transport.

use protocol::{ProtocolError, SessionErrorCode};
use thiserror::Error;

/// Errors produced by a [`crate::PacketTransport`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransportError {
    /// Wire-protocol encoding or decoding failed.
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    /// Remote peer closed or reset the transport connection.
    #[error("transport connection closed")]
    ConnectionClosed,

    /// Network operation timed out.
    #[error("transport operation timed out")]
    Timeout,

    /// Datagram exceeded the maximum MTU-safe payload limit.
    #[error("datagram too large: {size} bytes (max {max})")]
    DatagramTooLarge {
        /// Actual datagram payload bytes.
        size: usize,
        /// Configured maximum payload bytes.
        max: usize,
    },

    /// Underlying socket or QUIC stack error.
    #[error("transport I/O error: {context}")]
    Io {
        /// Static operation context.
        context: &'static str,
    },

    /// Invalid transport configuration supplied by the caller.
    #[error("invalid transport config: {reason}")]
    InvalidConfig {
        /// Description of the invalid configuration.
        reason: String,
    },

    /// TLS certificate generation, parsing, or verification failed.
    #[error("TLS error: {context}")]
    Tls {
        /// Static operation context.
        context: &'static str,
    },

    /// Remote host rejected the session handshake.
    #[error("handshake rejected ({code:?}): {message}")]
    HandshakeRejected {
        /// Machine-readable rejection code.
        code: SessionErrorCode,
        /// Human-readable rejection reason.
        message: String,
    },

    /// Received an unexpected control message during handshake.
    #[error("unexpected control message: expected {expected}")]
    UnexpectedMessage {
        /// Expected message description.
        expected: &'static str,
    },
}
