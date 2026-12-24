//! Strong-typed error definitions for wire protocol encoding and decoding.

use thiserror::Error;

/// Errors produced when validating, encoding, or decoding protocol messages.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtocolError {
    /// Input buffer ended before the expected number of bytes could be read.
    #[error("unexpected end of input: needed {needed} bytes, only {remaining} available")]
    UnexpectedEof {
        /// Bytes required by the next field or header.
        needed: usize,
        /// Bytes remaining in the buffer.
        remaining: usize,
    },

    /// Magic bytes did not match [`crate::PROTOCOL_MAGIC`].
    #[error("invalid protocol magic: {found:02x?}")]
    InvalidMagic {
        /// Actual 4-byte magic sequence encountered.
        found: [u8; 4],
    },

    /// Protocol version is incompatible with this implementation.
    #[error("unsupported protocol version: {major}.{minor}")]
    UnsupportedVersion {
        /// Major version number.
        major: u16,
        /// Minor version number.
        minor: u16,
    },

    /// Payload or declared frame size exceeds the allowed safety limit.
    #[error("payload too large: {size} bytes (max {max})")]
    PayloadTooLarge {
        /// Declared or actual byte size.
        size: usize,
        /// Maximum allowed byte size.
        max: usize,
    },

    /// Control message kind tag is not recognized.
    #[error("unknown control message kind: {kind}")]
    UnknownMessageKind {
        /// Raw kind tag byte.
        kind: u8,
    },

    /// Media payload type or video codec identifier is not recognized.
    #[error("unknown codec or media payload id: {id}")]
    UnknownCodecId {
        /// Raw codec/payload type byte.
        id: u8,
    },

    /// Enum tag byte for a protocol field is not recognized.
    #[error("unknown tag {tag} for field '{field}'")]
    UnknownEnumTag {
        /// Protocol field name.
        field: &'static str,
        /// Raw tag byte.
        tag: u8,
    },

    /// Header invariants failed validation.
    #[error("invalid header: {reason}")]
    InvalidHeader {
        /// Static description of the violated invariant.
        reason: &'static str,
    },

    /// String field did not contain valid UTF-8.
    #[error("invalid UTF-8 in field '{field}'")]
    InvalidUtf8 {
        /// Protocol field name.
        field: &'static str,
    },

    /// Unconsumed trailing bytes remained after decoding a complete frame.
    #[error("unexpected trailing bytes: {remaining}")]
    TrailingBytes {
        /// Number of extra unconsumed bytes.
        remaining: usize,
    },
}
