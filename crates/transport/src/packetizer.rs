//! Zero-copy video frame and cursor position packetization into MTU-safe media datagrams.

use bytes::{Bytes, BytesMut};
use protocol::{
    CURRENT_PROTOCOL_VERSION, CURSOR_POSITION_WIRE_LEN, CursorPosition, MAX_DATAGRAM_PAYLOAD,
    MediaDatagram, MediaFlags, MediaHeader, MediaPayloadType, VideoCodec,
};

use crate::TransportError;

/// Metadata attached to every shard of a packetized encoded video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPacketMetadata {
    /// Codec used to encode the frame.
    pub codec: VideoCodec,
    /// Monotonically increasing frame identifier.
    pub frame_id: u32,
    /// Host monotonic capture timestamp in microseconds.
    pub capture_ts_us: u64,
    /// `true` when this frame is an IDR keyframe.
    pub is_keyframe: bool,
    /// `true` when this frame participates in an Intra-Refresh cycle.
    pub is_intra_refresh: bool,
}

/// Maps a [`VideoCodec`] to its corresponding [`MediaPayloadType`].
#[must_use]
pub const fn codec_to_payload_type(codec: VideoCodec) -> MediaPayloadType {
    match codec {
        VideoCodec::Hevc => MediaPayloadType::VideoHevc,
        VideoCodec::Av1 => MediaPayloadType::VideoAv1,
        VideoCodec::H264 => MediaPayloadType::VideoH264,
    }
}

/// Maps a video [`MediaPayloadType`] back to a [`VideoCodec`].
#[must_use]
pub const fn payload_type_to_codec(payload_type: MediaPayloadType) -> Option<VideoCodec> {
    match payload_type {
        MediaPayloadType::VideoHevc => Some(VideoCodec::Hevc),
        MediaPayloadType::VideoAv1 => Some(VideoCodec::Av1),
        MediaPayloadType::VideoH264 => Some(VideoCodec::H264),
        MediaPayloadType::CursorPosition | MediaPayloadType::AudioOpus => None,
    }
}

/// Splits encoded video frames into zero-copy [`MediaDatagram`] shards and encodes cursor updates.
pub struct MediaPacketizer {
    max_payload: usize,
    cursor_scratch: BytesMut,
}

impl Default for MediaPacketizer {
    fn default() -> Self {
        Self::new(MAX_DATAGRAM_PAYLOAD)
    }
}

impl MediaPacketizer {
    /// Creates a packetizer clamping `max_payload` into `1..=MAX_DATAGRAM_PAYLOAD`.
    #[must_use]
    pub fn new(max_payload: usize) -> Self {
        Self {
            max_payload: max_payload.clamp(1, MAX_DATAGRAM_PAYLOAD),
            cursor_scratch: BytesMut::with_capacity(CURSOR_POSITION_WIRE_LEN),
        }
    }

    /// Returns the active maximum payload bytes per shard.
    #[must_use]
    pub const fn max_payload(&self) -> usize {
        self.max_payload
    }

    /// Updates the maximum payload bytes per shard (clamped to `1..=MAX_DATAGRAM_PAYLOAD`).
    pub fn set_max_payload(&mut self, max_payload: usize) {
        self.max_payload = max_payload.clamp(1, MAX_DATAGRAM_PAYLOAD);
    }

    /// Packetizes an encoded video bitstream into zero-copy shards appended into `out`.
    ///
    /// Clears `out` first so callers can reuse the backing allocation across frames.
    ///
    /// # Errors
    /// Returns [`TransportError::DatagramTooLarge`] if the frame is empty or requires more than
    /// `u16::MAX` shards.
    pub fn packetize_video(
        &self,
        meta: VideoPacketMetadata,
        payload: Bytes,
        out: &mut Vec<MediaDatagram>,
    ) -> Result<(), TransportError> {
        out.clear();
        if payload.is_empty() {
            return Err(TransportError::InvalidConfig {
                reason: "video frame payload must not be empty".to_owned(),
            });
        }
        let shard_count = payload.len().div_ceil(self.max_payload);
        let data_shards =
            u16::try_from(shard_count).map_err(|_| TransportError::DatagramTooLarge {
                size: payload.len(),
                max: usize::from(u16::MAX) * self.max_payload,
            })?;

        let mut base_flags = MediaFlags::empty();
        if meta.is_keyframe {
            base_flags = base_flags.union(MediaFlags::KEYFRAME);
        }
        if meta.is_intra_refresh {
            base_flags = base_flags.union(MediaFlags::INTRA_REFRESH);
        }

        let payload_type = codec_to_payload_type(meta.codec);
        out.reserve(shard_count);
        for shard_idx in 0..shard_count {
            let start = shard_idx * self.max_payload;
            let end = (start + self.max_payload).min(payload.len());
            let slice = payload.slice(start..end);
            let is_last = shard_idx + 1 == shard_count;
            let flags = if is_last {
                base_flags.union(MediaFlags::END_OF_FRAME)
            } else {
                base_flags
            };
            let payload_len =
                u16::try_from(slice.len()).map_err(|_| TransportError::DatagramTooLarge {
                    size: slice.len(),
                    max: self.max_payload,
                })?;
            let header = MediaHeader {
                version_major: CURRENT_PROTOCOL_VERSION.major,
                flags,
                payload_type,
                frame_id: meta.frame_id,
                shard_index: u16::try_from(shard_idx).unwrap_or(u16::MAX),
                data_shards,
                parity_shards: 0,
                payload_len,
                capture_ts_us: meta.capture_ts_us,
            };
            out.push(MediaDatagram::new(header, slice)?);
        }
        Ok(())
    }

    /// Encodes a low-latency cursor position update into a single-shard [`MediaDatagram`].
    ///
    /// # Errors
    /// Returns [`TransportError`] if the datagram exceeds the configured maximum payload size.
    pub fn packetize_cursor(
        &mut self,
        frame_id: u32,
        capture_ts_us: u64,
        pos: CursorPosition,
    ) -> Result<MediaDatagram, TransportError> {
        if CURSOR_POSITION_WIRE_LEN > self.max_payload {
            return Err(TransportError::DatagramTooLarge {
                size: CURSOR_POSITION_WIRE_LEN,
                max: self.max_payload,
            });
        }
        self.cursor_scratch.clear();
        pos.encode_into(&mut self.cursor_scratch);
        let payload = self.cursor_scratch.split().freeze();
        let header = MediaHeader {
            version_major: CURRENT_PROTOCOL_VERSION.major,
            flags: MediaFlags::END_OF_FRAME,
            payload_type: MediaPayloadType::CursorPosition,
            frame_id,
            shard_index: 0,
            data_shards: 1,
            parity_shards: 0,
            payload_len: CURSOR_POSITION_WIRE_LEN as u16,
            capture_ts_us,
        };
        Ok(MediaDatagram::new(header, payload)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packetizer_splits_video_exact_and_remainder_zero_copy() {
        let packetizer = MediaPacketizer::new(4);
        let payload = Bytes::from_static(b"0123456789");
        let meta = VideoPacketMetadata {
            codec: VideoCodec::Hevc,
            frame_id: 7,
            capture_ts_us: 100,
            is_keyframe: true,
            is_intra_refresh: false,
        };
        let mut shards = Vec::new();
        packetizer
            .packetize_video(meta, payload.clone(), &mut shards)
            .unwrap();

        assert_eq!(shards.len(), 3);
        assert_eq!(shards[0].header().data_shards, 3);
        assert_eq!(shards[0].header().shard_index, 0);
        assert!(!shards[0].header().flags.is_end_of_frame());
        assert!(shards[0].header().flags.is_keyframe());
        assert_eq!(shards[0].payload().as_ref(), b"0123");
        assert_eq!(shards[1].payload().as_ref(), b"4567");
        assert!(shards[2].header().flags.is_end_of_frame());
        assert_eq!(shards[2].payload().as_ref(), b"89");

        // Exact multiple check.
        let exact = Bytes::from_static(b"abcdefgh");
        packetizer
            .packetize_video(meta, exact, &mut shards)
            .unwrap();
        assert_eq!(shards.len(), 2);
        assert!(shards[1].header().flags.is_end_of_frame());
    }

    #[test]
    fn packetizer_rejects_empty_and_too_many_shards() {
        let packetizer = MediaPacketizer::new(1);
        let meta = VideoPacketMetadata {
            codec: VideoCodec::H264,
            frame_id: 1,
            capture_ts_us: 0,
            is_keyframe: false,
            is_intra_refresh: true,
        };
        let mut shards = Vec::new();
        assert!(
            packetizer
                .packetize_video(meta, Bytes::new(), &mut shards)
                .is_err()
        );
        let huge = Bytes::from(vec![0u8; usize::from(u16::MAX) + 1]);
        assert!(matches!(
            packetizer.packetize_video(meta, huge, &mut shards),
            Err(TransportError::DatagramTooLarge { .. })
        ));
    }

    #[test]
    fn packetizer_cursor_round_trips_wire_bytes() {
        let mut packetizer = MediaPacketizer::default();
        let pos = CursorPosition {
            x_norm: 12_345,
            y_norm: 54_321,
            visible: true,
            shape_hash: 0xDEAD_BEEF,
        };
        let dg = packetizer.packetize_cursor(9, 555, pos).unwrap();
        assert_eq!(dg.header().payload_type, MediaPayloadType::CursorPosition);
        assert_eq!(CursorPosition::decode(dg.payload()).unwrap(), pos);
    }
}
