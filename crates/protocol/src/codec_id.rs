//! Protocol versioning, magic bytes, video codec identifiers, and capability flags.

use crate::ProtocolError;

/// Four-byte magic prefix for both media datagrams and control frames (`"RDX1"`).
pub const PROTOCOL_MAGIC: [u8; 4] = *b"RDX1";

/// Default codec negotiation preference: HEVC first, AV1 reserved, H.264 fallback.
pub const DEFAULT_CODEC_PREFERENCE: [VideoCodec; 3] =
    [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264];

/// Protocol semantic version (major must match for wire compatibility).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolVersion {
    /// Breaking wire-format major version.
    pub major: u16,
    /// Backwards-compatible minor version.
    pub minor: u16,
}

impl ProtocolVersion {
    /// Creates a new protocol version.
    #[must_use]
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// Returns `true` when `other` shares the same major version.
    #[must_use]
    pub const fn is_compatible_with(self, other: Self) -> bool {
        self.major == other.major
    }
}

/// Current wire protocol version implemented by this workspace.
pub const CURRENT_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(1, 0);

/// Negotiable video codec identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VideoCodec {
    /// HEVC (H.265) — default preferred low-bandwidth codec.
    Hevc = 1,
    /// AV1 — reserved for hardware encoders/decoders supporting AV1.
    Av1 = 2,
    /// H.264 (AVC) — automatic fallback for older GPUs without HEVC support.
    H264 = 3,
}

impl VideoCodec {
    /// Returns the wire-format tag byte for this codec.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire-format tag byte into a [`VideoCodec`].
    ///
    /// # Errors
    /// Returns [`ProtocolError::UnknownCodecId`] if `id` is not a known codec.
    pub const fn try_from_u8(id: u8) -> Result<Self, ProtocolError> {
        match id {
            1 => Ok(Self::Hevc),
            2 => Ok(Self::Av1),
            3 => Ok(Self::H264),
            _ => Err(ProtocolError::UnknownCodecId { id }),
        }
    }
}

/// Selects the highest-priority codec preferred by the client that the host supports.
///
/// # Examples
/// ```
/// use protocol::{VideoCodec, negotiate_video_codec};
///
/// let client = [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264];
/// let host_hevc = [VideoCodec::Hevc, VideoCodec::H264];
/// assert_eq!(negotiate_video_codec(&host_hevc, &client), Some(VideoCodec::Hevc));
///
/// let host_legacy = [VideoCodec::H264];
/// assert_eq!(negotiate_video_codec(&host_legacy, &client), Some(VideoCodec::H264));
/// ```
#[must_use]
pub fn negotiate_video_codec(
    host_supported: &[VideoCodec],
    client_preferred: &[VideoCodec],
) -> Option<VideoCodec> {
    client_preferred
        .iter()
        .copied()
        .find(|codec| host_supported.contains(codec))
}

/// Bitmask of optional protocol capabilities exchanged during session handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FeatureFlags(u32);

impl FeatureFlags {
    /// Supports periodic Intra-Refresh instead of periodic full IDR spikes.
    pub const INTRA_REFRESH: Self = Self(1 << 0);
    /// Supports forward error correction parity shards on media datagrams.
    pub const FEC: Self = Self(1 << 1);
    /// Supports separate cursor shape bitmaps over the reliable control channel.
    pub const CURSOR_SHAPE: Self = Self(1 << 2);
    /// Supports Opus audio streaming (reserved for milestone M5).
    pub const AUDIO_OPUS: Self = Self(1 << 3);
    /// Supports dynamic multi-monitor enumeration and switching.
    pub const MULTI_MONITOR: Self = Self(1 << 4);

    /// Returns an empty feature flag set.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Wraps raw bit representation.
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// Returns the raw bit representation.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns the union of two flag sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns the intersection of two flag sets.
    #[must_use]
    pub const fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_codec_negotiation_prefers_hevc_and_falls_back_to_h264() {
        let host_modern = [VideoCodec::H264, VideoCodec::Hevc];
        assert_eq!(
            negotiate_video_codec(&host_modern, &DEFAULT_CODEC_PREFERENCE),
            Some(VideoCodec::Hevc)
        );

        let host_legacy = [VideoCodec::H264];
        assert_eq!(
            negotiate_video_codec(&host_legacy, &DEFAULT_CODEC_PREFERENCE),
            Some(VideoCodec::H264)
        );

        let host_empty: [VideoCodec; 0] = [];
        assert_eq!(
            negotiate_video_codec(&host_empty, &DEFAULT_CODEC_PREFERENCE),
            None
        );
    }

    #[test]
    fn protocol_version_compatibility_checks_major_only() {
        let v1_0 = ProtocolVersion::new(1, 0);
        let v1_5 = ProtocolVersion::new(1, 5);
        let v2_0 = ProtocolVersion::new(2, 0);
        assert!(v1_0.is_compatible_with(v1_5));
        assert!(!v1_0.is_compatible_with(v2_0));
    }

    #[test]
    fn feature_flags_bitwise_ops_work_as_expected() {
        let combined = FeatureFlags::INTRA_REFRESH.union(FeatureFlags::FEC);
        assert!(combined.contains(FeatureFlags::INTRA_REFRESH));
        assert!(combined.contains(FeatureFlags::FEC));
        assert!(!combined.contains(FeatureFlags::CURSOR_SHAPE));
        assert_eq!(
            combined.intersect(FeatureFlags::FEC.union(FeatureFlags::AUDIO_OPUS)),
            FeatureFlags::FEC
        );
    }
}
