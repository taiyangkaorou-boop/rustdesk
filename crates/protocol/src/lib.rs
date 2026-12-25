//! Pure wire protocol, latency telemetry, and bounded media-queue primitives.
//!
//! This crate intentionally carries zero OS, GPU, networking, or async runtime dependencies
//! so it can be shared cleanly across every crate in the workspace.
//!
//! # Examples
//! ```
//! use bytes::Bytes;
//! use protocol::{
//!     CURRENT_PROTOCOL_VERSION, MediaDatagram, MediaFlags, MediaHeader, MediaPayloadType,
//!     VideoCodec, negotiate_video_codec,
//! };
//!
//! let codec = negotiate_video_codec(
//!     &[VideoCodec::H264, VideoCodec::Hevc],
//!     &protocol::DEFAULT_CODEC_PREFERENCE,
//! );
//! assert_eq!(codec, Some(VideoCodec::Hevc));
//!
//! let payload = Bytes::from_static(b"\x00\x00\x00\x01");
//! let header = MediaHeader {
//!     version_major: CURRENT_PROTOCOL_VERSION.major,
//!     flags: MediaFlags::KEYFRAME.union(MediaFlags::END_OF_FRAME),
//!     payload_type: MediaPayloadType::VideoHevc,
//!     frame_id: 1,
//!     shard_index: 0,
//!     data_shards: 1,
//!     parity_shards: 0,
//!     payload_len: payload.len() as u16,
//!     capture_ts_us: 42,
//! };
//! let wire = MediaDatagram::new(header, payload)?.encode()?;
//! let parsed = MediaDatagram::decode(wire)?;
//! assert_eq!(parsed.header().frame_id, 1);
//! # Ok::<(), protocol::ProtocolError>(())
//! ```

mod codec_id;
mod control;
mod cursor;
mod display;
mod error;
mod input;
mod media;
mod queue;
mod telemetry;
mod wire;

pub use codec_id::{
    CURRENT_PROTOCOL_VERSION, DEFAULT_CODEC_PREFERENCE, FeatureFlags, PROTOCOL_MAGIC,
    ProtocolVersion, VideoCodec, negotiate_video_codec,
};
pub use control::{
    CONTROL_FRAME_HEADER_LEN, ControlMessage, DisplayConfig, HelloAckMessage, HelloMessage,
    KeyFrameRequest, MAX_AUTH_TOKEN_BYTES, MAX_CODEC_LIST_LEN, MAX_CONTROL_MESSAGE_BYTES,
    MAX_ERROR_MESSAGE_BYTES, PingMessage, PliReason, PongMessage, QosFeedback, SessionErrorCode,
};
pub use cursor::{
    CURSOR_POSITION_WIRE_LEN, CursorPixelFormat, CursorPosition, CursorShape,
    CursorShapeDescriptor, MAX_CURSOR_BITMAP_BYTES, compute_cursor_shape_hash,
};
pub use display::{MAX_MONITOR_NAME_BYTES, MAX_MONITORS, MonitorInfo};
pub use error::ProtocolError;
pub use input::{InputEvent, MouseButton};
pub use media::{
    MAX_DATAGRAM_PAYLOAD, MEDIA_HEADER_LEN, MediaDatagram, MediaFlags, MediaHeader,
    MediaPayloadType,
};
pub use queue::{BoundedFrameQueue, LatestSlot, MAX_MEDIA_QUEUE_CAPACITY, PushOutcome};
pub use telemetry::{FrameTimings, LatencySummary, LatencyWindow, monotonic_now_us};
