//! Unreliable media-plane datagram header and zero-copy payload container.

use bytes::{BufMut, Bytes, BytesMut};

use crate::wire::ByteReader;
use crate::{CURRENT_PROTOCOL_VERSION, PROTOCOL_MAGIC, ProtocolError};

/// Fixed byte length of the big-endian media datagram header.
pub const MEDIA_HEADER_LEN: usize = 32;

/// MTU-safe maximum payload bytes carried by a single media datagram.
pub const MAX_DATAGRAM_PAYLOAD: usize = 1150;

/// Per-datagram flags describing frame role and shard type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MediaFlags(u8);

impl MediaFlags {
    /// Shard belongs to an IDR / keyframe.
    pub const KEYFRAME: Self = Self(1 << 0);
    /// Frame uses periodic Intra-Refresh instead of full IDR refresh.
    pub const INTRA_REFRESH: Self = Self(1 << 1);
    /// Shard carries FEC parity data rather than source media bytes.
    pub const FEC_PARITY: Self = Self(1 << 2);
    /// Last source shard of the logical frame.
    pub const END_OF_FRAME: Self = Self(1 << 3);

    /// Returns an empty flag set.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Wraps raw flag bits.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Returns the raw flag byte.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns the union of two flag sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns `true` if this shard belongs to a keyframe.
    #[must_use]
    pub const fn is_keyframe(self) -> bool {
        (self.0 & Self::KEYFRAME.0) != 0
    }

    /// Returns `true` if this shard belongs to an Intra-Refresh frame.
    #[must_use]
    pub const fn is_intra_refresh(self) -> bool {
        (self.0 & Self::INTRA_REFRESH.0) != 0
    }

    /// Returns `true` if this shard carries FEC parity data.
    #[must_use]
    pub const fn is_fec_parity(self) -> bool {
        (self.0 & Self::FEC_PARITY.0) != 0
    }

    /// Returns `true` if this shard marks the end of a frame.
    #[must_use]
    pub const fn is_end_of_frame(self) -> bool {
        (self.0 & Self::END_OF_FRAME.0) != 0
    }
}

/// Payload type identifier for unreliable media-plane datagrams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MediaPayloadType {
    /// HEVC (H.265) Annex-B encoded video shard.
    VideoHevc = 1,
    /// AV1 encoded video shard.
    VideoAv1 = 2,
    /// H.264 (AVC) Annex-B encoded video shard.
    VideoH264 = 3,
    /// Low-latency cursor position update datagram.
    CursorPosition = 16,
    /// Opus encoded audio packet (reserved for milestone M5).
    AudioOpus = 32,
}

impl MediaPayloadType {
    /// Returns the wire-format tag byte.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire-format tag byte into a [`MediaPayloadType`].
    ///
    /// # Errors
    /// Returns [`ProtocolError::UnknownCodecId`] when `id` is unrecognized.
    pub const fn try_from_u8(id: u8) -> Result<Self, ProtocolError> {
        match id {
            1 => Ok(Self::VideoHevc),
            2 => Ok(Self::VideoAv1),
            3 => Ok(Self::VideoH264),
            16 => Ok(Self::CursorPosition),
            32 => Ok(Self::AudioOpus),
            _ => Err(ProtocolError::UnknownCodecId { id }),
        }
    }
}

/// Fixed 32-byte header prefixing every unreliable media datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaHeader {
    /// Protocol major version (must match [`CURRENT_PROTOCOL_VERSION`]).
    pub version_major: u16,
    /// Per-datagram flags.
    pub flags: MediaFlags,
    /// Encoded payload type.
    pub payload_type: MediaPayloadType,
    /// Monotonically increasing logical frame identifier.
    pub frame_id: u32,
    /// Zero-based shard index inside the frame (`data_shards..total` for FEC parity).
    pub shard_index: u16,
    /// Number of source data shards in this frame (must be `>= 1`).
    pub data_shards: u16,
    /// Number of FEC parity shards attached to this frame (`0` when FEC is disabled).
    pub parity_shards: u16,
    /// Exact payload length in bytes (`<= MAX_DATAGRAM_PAYLOAD`).
    pub payload_len: u16,
    /// Host monotonic capture timestamp in microseconds.
    pub capture_ts_us: u64,
}

impl MediaHeader {
    /// Validates all header invariants before encoding or after decoding.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if version, shard range, or payload length is invalid.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.version_major != CURRENT_PROTOCOL_VERSION.major {
            return Err(ProtocolError::UnsupportedVersion {
                major: self.version_major,
                minor: 0,
            });
        }
        let payload_len = usize::from(self.payload_len);
        if payload_len > MAX_DATAGRAM_PAYLOAD {
            return Err(ProtocolError::PayloadTooLarge {
                size: payload_len,
                max: MAX_DATAGRAM_PAYLOAD,
            });
        }
        self.validate_shards()
    }

    fn validate_shards(&self) -> Result<(), ProtocolError> {
        if self.data_shards == 0 {
            return Err(ProtocolError::InvalidHeader {
                reason: "data_shards must be at least 1",
            });
        }
        let total = self.data_shards.checked_add(self.parity_shards).ok_or(
            ProtocolError::InvalidHeader {
                reason: "data_shards + parity_shards overflow",
            },
        )?;
        if self.flags.is_fec_parity() {
            if self.shard_index < self.data_shards || self.shard_index >= total {
                return Err(ProtocolError::InvalidHeader {
                    reason: "parity shard_index out of range",
                });
            }
        } else if self.shard_index >= self.data_shards {
            return Err(ProtocolError::InvalidHeader {
                reason: "data shard_index out of range",
            });
        }
        Ok(())
    }

    fn encode_into(&self, dst: &mut BytesMut) {
        dst.put_slice(&PROTOCOL_MAGIC);
        dst.put_u16(self.version_major);
        dst.put_u8(self.flags.bits());
        dst.put_u8(self.payload_type.as_u8());
        dst.put_u32(self.frame_id);
        dst.put_u16(self.shard_index);
        dst.put_u16(self.data_shards);
        dst.put_u16(self.parity_shards);
        dst.put_u16(self.payload_len);
        dst.put_u64(self.capture_ts_us);
        dst.put_u32(0); // reserved
    }

    fn decode(reader: &mut ByteReader<'_>) -> Result<Self, ProtocolError> {
        let magic = reader.read_array::<4>()?;
        if magic != PROTOCOL_MAGIC {
            return Err(ProtocolError::InvalidMagic { found: magic });
        }
        let version_major = reader.read_u16()?;
        let flags = MediaFlags::from_bits(reader.read_u8()?);
        let payload_type = MediaPayloadType::try_from_u8(reader.read_u8()?)?;
        let frame_id = reader.read_u32()?;
        let shard_index = reader.read_u16()?;
        let data_shards = reader.read_u16()?;
        let parity_shards = reader.read_u16()?;
        let payload_len = reader.read_u16()?;
        let capture_ts_us = reader.read_u64()?;
        let reserved = reader.read_u32()?;
        if reserved != 0 {
            return Err(ProtocolError::InvalidHeader {
                reason: "reserved header bytes must be zero",
            });
        }
        let header = Self {
            version_major,
            flags,
            payload_type,
            frame_id,
            shard_index,
            data_shards,
            parity_shards,
            payload_len,
            capture_ts_us,
        };
        header.validate()?;
        Ok(header)
    }
}

/// Complete media-plane datagram containing a validated [`MediaHeader`] and zero-copy payload.
///
/// # Examples
/// ```
/// use bytes::Bytes;
/// use protocol::{
///     CURRENT_PROTOCOL_VERSION, MediaDatagram, MediaFlags, MediaHeader, MediaPayloadType,
/// };
///
/// let payload = Bytes::from_static(b"\x00\x00\x00\x01\x26\x01");
/// let header = MediaHeader {
///     version_major: CURRENT_PROTOCOL_VERSION.major,
///     flags: MediaFlags::KEYFRAME.union(MediaFlags::END_OF_FRAME),
///     payload_type: MediaPayloadType::VideoHevc,
///     frame_id: 7,
///     shard_index: 0,
///     data_shards: 1,
///     parity_shards: 0,
///     payload_len: payload.len() as u16,
///     capture_ts_us: 123_456,
/// };
/// let encoded = MediaDatagram::new(header, payload.clone())?.encode()?;
/// let decoded = MediaDatagram::decode(encoded)?;
/// assert_eq!(decoded.header().frame_id, 7);
/// assert_eq!(decoded.payload(), &payload);
/// # Ok::<(), protocol::ProtocolError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaDatagram {
    header: MediaHeader,
    payload: Bytes,
}

impl MediaDatagram {
    /// Constructs a validated datagram ensuring `header.payload_len` matches `payload.len()`.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if the header is invalid or the payload length disagrees.
    pub fn new(header: MediaHeader, payload: Bytes) -> Result<Self, ProtocolError> {
        header.validate()?;
        if usize::from(header.payload_len) != payload.len() {
            return Err(ProtocolError::InvalidHeader {
                reason: "header payload_len does not match payload bytes length",
            });
        }
        Ok(Self { header, payload })
    }

    /// Returns the validated header.
    #[must_use]
    pub const fn header(&self) -> &MediaHeader {
        &self.header
    }

    /// Returns the zero-copy payload bytes.
    #[must_use]
    pub const fn payload(&self) -> &Bytes {
        &self.payload
    }

    /// Returns the host capture timestamp in microseconds.
    #[must_use]
    pub const fn capture_ts_us(&self) -> u64 {
        self.header.capture_ts_us
    }

    /// Appends the encoded datagram into an existing reusable [`BytesMut`] buffer.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if the header or payload length is invalid.
    pub fn encode_into(&self, dst: &mut BytesMut) -> Result<(), ProtocolError> {
        self.header.validate()?;
        if usize::from(self.header.payload_len) != self.payload.len() {
            return Err(ProtocolError::InvalidHeader {
                reason: "header payload_len does not match payload bytes length",
            });
        }
        dst.reserve(MEDIA_HEADER_LEN + self.payload.len());
        self.header.encode_into(dst);
        dst.put_slice(&self.payload);
        Ok(())
    }

    /// Encodes the datagram into a standalone immutable [`Bytes`] buffer.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if the header or payload length is invalid.
    pub fn encode(&self) -> Result<Bytes, ProtocolError> {
        let mut buf = BytesMut::with_capacity(MEDIA_HEADER_LEN + self.payload.len());
        self.encode_into(&mut buf)?;
        Ok(buf.freeze())
    }

    /// Decodes a datagram from `buf`, slicing the payload without copying.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if `buf` is truncated, malformed, or contains trailing bytes.
    pub fn decode(buf: Bytes) -> Result<Self, ProtocolError> {
        if buf.len() < MEDIA_HEADER_LEN {
            return Err(ProtocolError::UnexpectedEof {
                needed: MEDIA_HEADER_LEN,
                remaining: buf.len(),
            });
        }
        let mut reader = ByteReader::new(&buf[..MEDIA_HEADER_LEN]);
        let header = MediaHeader::decode(&mut reader)?;
        let payload_len = usize::from(header.payload_len);
        let available = buf.len() - MEDIA_HEADER_LEN;
        if available < payload_len {
            return Err(ProtocolError::UnexpectedEof {
                needed: payload_len,
                remaining: available,
            });
        }
        if available > payload_len {
            return Err(ProtocolError::TrailingBytes {
                remaining: available - payload_len,
            });
        }
        let payload = buf.slice(MEDIA_HEADER_LEN..MEDIA_HEADER_LEN + payload_len);
        Ok(Self { header, payload })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_header(payload_len: usize) -> MediaHeader {
        MediaHeader {
            version_major: CURRENT_PROTOCOL_VERSION.major,
            flags: MediaFlags::KEYFRAME.union(MediaFlags::END_OF_FRAME),
            payload_type: MediaPayloadType::VideoHevc,
            frame_id: 42,
            shard_index: 0,
            data_shards: 1,
            parity_shards: 0,
            payload_len: payload_len as u16,
            capture_ts_us: 1_000,
        }
    }

    #[test]
    fn media_datagram_round_trip_preserves_header_and_payload() {
        let payload = Bytes::from_static(b"hevc-nal-data");
        let datagram = MediaDatagram::new(sample_header(payload.len()), payload.clone()).unwrap();
        let encoded = datagram.encode().unwrap();
        let decoded = MediaDatagram::decode(encoded).unwrap();
        assert_eq!(decoded, datagram);
        assert_eq!(decoded.payload(), &payload);
    }

    #[test]
    fn media_header_rejects_oversized_payload_and_bad_shard_indices() {
        let mut hdr = sample_header(MAX_DATAGRAM_PAYLOAD + 1);
        assert_eq!(
            hdr.validate(),
            Err(ProtocolError::PayloadTooLarge {
                size: MAX_DATAGRAM_PAYLOAD + 1,
                max: MAX_DATAGRAM_PAYLOAD,
            })
        );

        hdr = sample_header(10);
        hdr.shard_index = 1;
        assert!(matches!(
            hdr.validate(),
            Err(ProtocolError::InvalidHeader { .. })
        ));

        hdr.flags = MediaFlags::FEC_PARITY;
        hdr.parity_shards = 1;
        assert!(hdr.validate().is_ok());
    }

    #[test]
    fn media_datagram_decode_rejects_trailing_bytes() {
        let payload = Bytes::from_static(b"abc");
        let encoded = MediaDatagram::new(sample_header(payload.len()), payload)
            .unwrap()
            .encode()
            .unwrap();
        let mut extended = BytesMut::from(encoded.as_ref());
        extended.put_u8(0xFF);
        assert_eq!(
            MediaDatagram::decode(extended.freeze()),
            Err(ProtocolError::TrailingBytes { remaining: 1 })
        );
    }
}
