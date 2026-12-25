//! Reliable ordered control-plane messages and stream deframing.

use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::display::{decode_monitor_list, encode_monitor_list};
use crate::wire::ByteReader;
use crate::{
    CursorShape, FeatureFlags, InputEvent, MonitorInfo, PROTOCOL_MAGIC, ProtocolError,
    ProtocolVersion, VideoCodec,
};

/// Fixed length of a control frame header (`magic: 4B` + `body_len: u32` + `kind: u8`).
pub const CONTROL_FRAME_HEADER_LEN: usize = 9;

/// Maximum permitted control message body length (4 MiB).
pub const MAX_CONTROL_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum permitted authentication token length during handshake.
pub const MAX_AUTH_TOKEN_BYTES: usize = 256;

/// Maximum number of codecs advertised in a single handshake message.
pub const MAX_CODEC_LIST_LEN: usize = 16;

/// Maximum UTF-8 byte length of a session error description.
pub const MAX_ERROR_MESSAGE_BYTES: usize = 512;

/// Reason a client requested an immediate IDR keyframe (PLI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PliReason {
    /// Initial frame request immediately after session handshake.
    Initial = 1,
    /// Unrecoverable packet loss broke the reference chain.
    PacketLoss = 2,
    /// Hardware decoder reported a bitstream error.
    DecodeError = 3,
    /// Remote display geometry or resolution changed.
    DisplayChanged = 4,
}

impl PliReason {
    const fn as_u8(self) -> u8 {
        self as u8
    }

    const fn try_from_u8(tag: u8) -> Result<Self, ProtocolError> {
        match tag {
            1 => Ok(Self::Initial),
            2 => Ok(Self::PacketLoss),
            3 => Ok(Self::DecodeError),
            4 => Ok(Self::DisplayChanged),
            _ => Err(ProtocolError::UnknownEnumTag {
                field: "pli_reason",
                tag,
            }),
        }
    }
}

/// High-level session error codes reported over the control stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SessionErrorCode {
    /// Incompatible protocol versions.
    VersionMismatch = 1,
    /// No mutually supported video codec was found.
    NoCommonCodec = 2,
    /// Authentication token was rejected.
    Unauthorized = 3,
    /// Internal host or client pipeline failure.
    Internal = 4,
}

impl SessionErrorCode {
    const fn as_u8(self) -> u8 {
        self as u8
    }

    const fn try_from_u8(tag: u8) -> Result<Self, ProtocolError> {
        match tag {
            1 => Ok(Self::VersionMismatch),
            2 => Ok(Self::NoCommonCodec),
            3 => Ok(Self::Unauthorized),
            4 => Ok(Self::Internal),
            _ => Err(ProtocolError::UnknownEnumTag {
                field: "session_error_code",
                tag,
            }),
        }
    }
}

/// Active display geometry and DPI reported by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayConfig {
    /// Logical monitor index.
    pub monitor_id: u32,
    /// Capture width in physical pixels.
    pub width: u32,
    /// Capture height in physical pixels.
    pub height: u32,
    /// Horizontal DPI (96 = 100%).
    pub dpi_x: u16,
    /// Vertical DPI (96 = 100%).
    pub dpi_y: u16,
    /// Display refresh rate in Hertz.
    pub refresh_hz: u16,
}

/// Client-to-host session handshake request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloMessage {
    /// Minimum protocol version supported by the client.
    pub min_version: ProtocolVersion,
    /// Maximum protocol version supported by the client.
    pub max_version: ProtocolVersion,
    /// Ordered list of client-preferred video codecs.
    pub preferred_codecs: Vec<VideoCodec>,
    /// Optional features supported by the client.
    pub features: FeatureFlags,
    /// Desired initial display geometry hint.
    pub display: DisplayConfig,
    /// Session authentication token.
    pub auth_token: String,
}

/// Host-to-client handshake acceptance response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAckMessage {
    /// Negotiated protocol version.
    pub selected_version: ProtocolVersion,
    /// Negotiated video codec.
    pub selected_codec: VideoCodec,
    /// Negotiated feature flag intersection.
    pub features: FeatureFlags,
    /// Authoritative host display configuration.
    pub display: DisplayConfig,
}

/// Picture Loss Indication requesting an immediate IDR keyframe from the host encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyFrameRequest {
    /// Reason triggering the keyframe request.
    pub reason: PliReason,
    /// Most recent completely decoded frame identifier.
    pub last_good_frame_id: u32,
}

/// Periodic receiver QoS feedback driving host ABR bitrate control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QosFeedback {
    /// Estimated smoothed round-trip time in microseconds.
    pub rtt_us: u32,
    /// Packet loss ratio in parts per million (`1_000_000` = 100%).
    pub loss_rate_ppm: u32,
    /// Observed media receive rate in kilobits per second.
    pub recv_bitrate_kbps: u32,
    /// Recent average hardware decode time in microseconds.
    pub decode_time_us: u32,
    /// Observed inter-arrival jitter in microseconds.
    pub jitter_us: u32,
    /// Most recent frame rendered to the swap chain.
    pub last_rendered_frame_id: u32,
}

/// Latency measurement ping sent on the control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingMessage {
    /// Caller-assigned sequence identifier.
    pub seq: u64,
    /// Sender monotonic timestamp in microseconds.
    pub sent_ts_us: u64,
}

/// Echo reply for [`PingMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PongMessage {
    /// Sequence identifier echoed from the ping.
    pub seq: u64,
    /// Original sender timestamp echoed from the ping.
    pub echoed_sent_ts_us: u64,
    /// Responder monotonic timestamp in microseconds.
    pub responder_ts_us: u64,
}

/// Reliable ordered control-plane message envelope.
///
/// # Examples
/// ```
/// use bytes::BytesMut;
/// use protocol::{ControlMessage, InputEvent};
///
/// let msg = ControlMessage::Input(InputEvent::Keyboard {
///     scancode: 0x1E,
///     extended: false,
///     pressed: true,
/// });
/// let wire = msg.encode()?;
/// let mut stream = BytesMut::from(wire.as_ref());
/// assert_eq!(ControlMessage::try_decode_stream(&mut stream)?, Some(msg));
/// assert!(stream.is_empty());
/// # Ok::<(), protocol::ProtocolError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    /// Client handshake request.
    Hello(HelloMessage),
    /// Host handshake acceptance.
    HelloAck(HelloAckMessage),
    /// Host display geometry or DPI change notification.
    DisplayConfig(DisplayConfig),
    /// Independent cursor bitmap update.
    CursorShape(CursorShape),
    /// Keyboard or mouse input event.
    Input(InputEvent),
    /// Client keyframe request (PLI).
    KeyFrameRequest(KeyFrameRequest),
    /// Client QoS telemetry report for ABR.
    QosFeedback(QosFeedback),
    /// RTT measurement ping.
    Ping(PingMessage),
    /// RTT measurement pong.
    Pong(PongMessage),
    /// Session-level fatal or negotiation error.
    SessionError {
        /// Machine-readable error code.
        code: SessionErrorCode,
        /// Human-readable error context.
        message: String,
    },
    /// Graceful session shutdown signal.
    Disconnect,
    /// Authoritative list of host display outputs for multi-monitor switching.
    MonitorList(Vec<MonitorInfo>),
    /// Client request to switch the active host capture monitor.
    SelectMonitor {
        /// Zero-based DXGI output identifier.
        monitor_id: u32,
    },
}

impl ControlMessage {
    /// Returns the wire kind byte for this message variant.
    #[must_use]
    pub const fn kind_byte(&self) -> u8 {
        match self {
            Self::Hello(_) => 1,
            Self::HelloAck(_) => 2,
            Self::DisplayConfig(_) => 3,
            Self::CursorShape(_) => 4,
            Self::Input(_) => 5,
            Self::KeyFrameRequest(_) => 6,
            Self::QosFeedback(_) => 7,
            Self::Ping(_) => 8,
            Self::Pong(_) => 9,
            Self::SessionError { .. } => 10,
            Self::Disconnect => 11,
            Self::MonitorList(_) => 12,
            Self::SelectMonitor { .. } => 13,
        }
    }

    /// Encodes the message into a reusable [`BytesMut`] buffer.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if any field exceeds its protocol size bound.
    pub fn encode_into(&self, dst: &mut BytesMut) -> Result<(), ProtocolError> {
        let mut body = BytesMut::new();
        self.encode_body(&mut body)?;
        if body.len() > MAX_CONTROL_MESSAGE_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                size: body.len(),
                max: MAX_CONTROL_MESSAGE_BYTES,
            });
        }
        let body_len = u32::try_from(body.len()).map_err(|_| ProtocolError::PayloadTooLarge {
            size: body.len(),
            max: MAX_CONTROL_MESSAGE_BYTES,
        })?;
        dst.reserve(CONTROL_FRAME_HEADER_LEN + body.len());
        dst.put_slice(&PROTOCOL_MAGIC);
        dst.put_u32(body_len);
        dst.put_u8(self.kind_byte());
        dst.put_slice(&body);
        Ok(())
    }

    /// Encodes the message into an immutable [`Bytes`] buffer.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if any field exceeds its protocol size bound.
    pub fn encode(&self) -> Result<Bytes, ProtocolError> {
        let mut buf = BytesMut::new();
        self.encode_into(&mut buf)?;
        Ok(buf.freeze())
    }

    /// Decodes exactly one complete control message from `buf`.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if `buf` is truncated, malformed, or has trailing bytes.
    pub fn decode(buf: &[u8]) -> Result<Self, ProtocolError> {
        let (kind, body_len) = parse_frame_header(buf)?;
        let total_len = CONTROL_FRAME_HEADER_LEN + body_len;
        if buf.len() < total_len {
            return Err(ProtocolError::UnexpectedEof {
                needed: total_len,
                remaining: buf.len(),
            });
        }
        if buf.len() > total_len {
            return Err(ProtocolError::TrailingBytes {
                remaining: buf.len() - total_len,
            });
        }
        decode_body(kind, &buf[CONTROL_FRAME_HEADER_LEN..total_len])
    }

    /// Attempts to deframe one complete control message from a streaming buffer.
    ///
    /// Validates magic and `MAX_CONTROL_MESSAGE_BYTES` as soon as the 9-byte header is
    /// available so malformed peers cannot force unbounded buffering.
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if the header or body is invalid.
    pub fn try_decode_stream(buf: &mut BytesMut) -> Result<Option<Self>, ProtocolError> {
        if buf.len() < CONTROL_FRAME_HEADER_LEN {
            return Ok(None);
        }
        let (kind, body_len) = parse_frame_header(&buf[..CONTROL_FRAME_HEADER_LEN])?;
        let total_len = CONTROL_FRAME_HEADER_LEN + body_len;
        if buf.len() < total_len {
            return Ok(None);
        }
        let msg = decode_body(kind, &buf[CONTROL_FRAME_HEADER_LEN..total_len])?;
        buf.advance(total_len);
        Ok(Some(msg))
    }

    fn encode_body(&self, dst: &mut BytesMut) -> Result<(), ProtocolError> {
        match self {
            Self::Hello(msg) => encode_hello(msg, dst),
            Self::HelloAck(msg) => {
                encode_hello_ack(msg, dst);
                Ok(())
            }
            Self::DisplayConfig(cfg) => {
                encode_display(cfg, dst);
                Ok(())
            }
            Self::CursorShape(shape) => shape.encode_into(dst),
            Self::Input(ev) => {
                ev.encode_into(dst);
                Ok(())
            }
            Self::KeyFrameRequest(req) => {
                dst.put_u8(req.reason.as_u8());
                dst.put_u32(req.last_good_frame_id);
                Ok(())
            }
            Self::QosFeedback(qos) => {
                encode_qos(qos, dst);
                Ok(())
            }
            Self::Ping(ping) => {
                dst.put_u64(ping.seq);
                dst.put_u64(ping.sent_ts_us);
                Ok(())
            }
            Self::Pong(pong) => {
                dst.put_u64(pong.seq);
                dst.put_u64(pong.echoed_sent_ts_us);
                dst.put_u64(pong.responder_ts_us);
                Ok(())
            }
            Self::SessionError { code, message } => encode_session_error(*code, message, dst),
            Self::Disconnect => Ok(()),
            Self::MonitorList(monitors) => encode_monitor_list(monitors, dst),
            Self::SelectMonitor { monitor_id } => {
                dst.put_u32(*monitor_id);
                Ok(())
            }
        }
    }
}

fn parse_frame_header(buf: &[u8]) -> Result<(u8, usize), ProtocolError> {
    let mut reader = ByteReader::new(buf);
    let magic = reader.read_array::<4>()?;
    if magic != PROTOCOL_MAGIC {
        return Err(ProtocolError::InvalidMagic { found: magic });
    }
    let raw_len = reader.read_u32()?;
    let body_len = usize::try_from(raw_len).map_err(|_| ProtocolError::PayloadTooLarge {
        size: usize::MAX,
        max: MAX_CONTROL_MESSAGE_BYTES,
    })?;
    if body_len > MAX_CONTROL_MESSAGE_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            size: body_len,
            max: MAX_CONTROL_MESSAGE_BYTES,
        });
    }
    let kind = reader.read_u8()?;
    Ok((kind, body_len))
}

fn decode_body(kind: u8, body: &[u8]) -> Result<ControlMessage, ProtocolError> {
    let mut reader = ByteReader::new(body);
    let msg = match kind {
        1 => ControlMessage::Hello(decode_hello(&mut reader)?),
        2 => ControlMessage::HelloAck(decode_hello_ack(&mut reader)?),
        3 => ControlMessage::DisplayConfig(decode_display(&mut reader)?),
        4 => ControlMessage::CursorShape(CursorShape::decode(&mut reader)?),
        5 => ControlMessage::Input(InputEvent::decode(&mut reader)?),
        6 => ControlMessage::KeyFrameRequest(KeyFrameRequest {
            reason: PliReason::try_from_u8(reader.read_u8()?)?,
            last_good_frame_id: reader.read_u32()?,
        }),
        7 => ControlMessage::QosFeedback(decode_qos(&mut reader)?),
        8 => ControlMessage::Ping(PingMessage {
            seq: reader.read_u64()?,
            sent_ts_us: reader.read_u64()?,
        }),
        9 => ControlMessage::Pong(PongMessage {
            seq: reader.read_u64()?,
            echoed_sent_ts_us: reader.read_u64()?,
            responder_ts_us: reader.read_u64()?,
        }),
        10 => decode_session_error(&mut reader)?,
        11 => ControlMessage::Disconnect,
        12 => ControlMessage::MonitorList(decode_monitor_list(&mut reader)?),
        13 => ControlMessage::SelectMonitor {
            monitor_id: reader.read_u32()?,
        },
        _ => return Err(ProtocolError::UnknownMessageKind { kind }),
    };
    reader.ensure_empty()?;
    Ok(msg)
}

fn encode_display(cfg: &DisplayConfig, dst: &mut BytesMut) {
    dst.put_u32(cfg.monitor_id);
    dst.put_u32(cfg.width);
    dst.put_u32(cfg.height);
    dst.put_u16(cfg.dpi_x);
    dst.put_u16(cfg.dpi_y);
    dst.put_u16(cfg.refresh_hz);
}

fn decode_display(reader: &mut ByteReader<'_>) -> Result<DisplayConfig, ProtocolError> {
    Ok(DisplayConfig {
        monitor_id: reader.read_u32()?,
        width: reader.read_u32()?,
        height: reader.read_u32()?,
        dpi_x: reader.read_u16()?,
        dpi_y: reader.read_u16()?,
        refresh_hz: reader.read_u16()?,
    })
}

fn encode_hello(msg: &HelloMessage, dst: &mut BytesMut) -> Result<(), ProtocolError> {
    if msg.preferred_codecs.len() > MAX_CODEC_LIST_LEN {
        return Err(ProtocolError::PayloadTooLarge {
            size: msg.preferred_codecs.len(),
            max: MAX_CODEC_LIST_LEN,
        });
    }
    if msg.auth_token.len() > MAX_AUTH_TOKEN_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            size: msg.auth_token.len(),
            max: MAX_AUTH_TOKEN_BYTES,
        });
    }
    dst.put_u16(msg.min_version.major);
    dst.put_u16(msg.min_version.minor);
    dst.put_u16(msg.max_version.major);
    dst.put_u16(msg.max_version.minor);
    dst.put_u8(msg.preferred_codecs.len() as u8);
    for codec in &msg.preferred_codecs {
        dst.put_u8(codec.as_u8());
    }
    dst.put_u32(msg.features.bits());
    encode_display(&msg.display, dst);
    dst.put_u16(msg.auth_token.len() as u16);
    dst.put_slice(msg.auth_token.as_bytes());
    Ok(())
}

fn decode_hello(reader: &mut ByteReader<'_>) -> Result<HelloMessage, ProtocolError> {
    let min_version = ProtocolVersion::new(reader.read_u16()?, reader.read_u16()?);
    let max_version = ProtocolVersion::new(reader.read_u16()?, reader.read_u16()?);
    let codec_count = usize::from(reader.read_u8()?);
    if codec_count > MAX_CODEC_LIST_LEN {
        return Err(ProtocolError::PayloadTooLarge {
            size: codec_count,
            max: MAX_CODEC_LIST_LEN,
        });
    }
    let mut preferred_codecs = Vec::with_capacity(codec_count);
    for _ in 0..codec_count {
        preferred_codecs.push(VideoCodec::try_from_u8(reader.read_u8()?)?);
    }
    let features = FeatureFlags::from_bits(reader.read_u32()?);
    let display = decode_display(reader)?;
    let auth_token = reader.read_string_prefixed_u16("auth_token", MAX_AUTH_TOKEN_BYTES)?;
    Ok(HelloMessage {
        min_version,
        max_version,
        preferred_codecs,
        features,
        display,
        auth_token,
    })
}

fn encode_hello_ack(msg: &HelloAckMessage, dst: &mut BytesMut) {
    dst.put_u16(msg.selected_version.major);
    dst.put_u16(msg.selected_version.minor);
    dst.put_u8(msg.selected_codec.as_u8());
    dst.put_u32(msg.features.bits());
    encode_display(&msg.display, dst);
}

fn decode_hello_ack(reader: &mut ByteReader<'_>) -> Result<HelloAckMessage, ProtocolError> {
    let selected_version = ProtocolVersion::new(reader.read_u16()?, reader.read_u16()?);
    let selected_codec = VideoCodec::try_from_u8(reader.read_u8()?)?;
    let features = FeatureFlags::from_bits(reader.read_u32()?);
    let display = decode_display(reader)?;
    Ok(HelloAckMessage {
        selected_version,
        selected_codec,
        features,
        display,
    })
}

fn encode_qos(qos: &QosFeedback, dst: &mut BytesMut) {
    dst.put_u32(qos.rtt_us);
    dst.put_u32(qos.loss_rate_ppm);
    dst.put_u32(qos.recv_bitrate_kbps);
    dst.put_u32(qos.decode_time_us);
    dst.put_u32(qos.jitter_us);
    dst.put_u32(qos.last_rendered_frame_id);
}

fn decode_qos(reader: &mut ByteReader<'_>) -> Result<QosFeedback, ProtocolError> {
    Ok(QosFeedback {
        rtt_us: reader.read_u32()?,
        loss_rate_ppm: reader.read_u32()?,
        recv_bitrate_kbps: reader.read_u32()?,
        decode_time_us: reader.read_u32()?,
        jitter_us: reader.read_u32()?,
        last_rendered_frame_id: reader.read_u32()?,
    })
}

fn encode_session_error(
    code: SessionErrorCode,
    message: &str,
    dst: &mut BytesMut,
) -> Result<(), ProtocolError> {
    if message.len() > MAX_ERROR_MESSAGE_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            size: message.len(),
            max: MAX_ERROR_MESSAGE_BYTES,
        });
    }
    dst.put_u8(code.as_u8());
    dst.put_u16(message.len() as u16);
    dst.put_slice(message.as_bytes());
    Ok(())
}

fn decode_session_error(reader: &mut ByteReader<'_>) -> Result<ControlMessage, ProtocolError> {
    let code = SessionErrorCode::try_from_u8(reader.read_u8()?)?;
    let message = reader.read_string_prefixed_u16("error_message", MAX_ERROR_MESSAGE_BYTES)?;
    Ok(ControlMessage::SessionError { code, message })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CURRENT_PROTOCOL_VERSION, CursorPixelFormat, CursorShapeDescriptor, MouseButton};

    fn sample_display() -> DisplayConfig {
        DisplayConfig {
            monitor_id: 0,
            width: 1920,
            height: 1080,
            dpi_x: 96,
            dpi_y: 96,
            refresh_hz: 60,
        }
    }

    #[test]
    fn control_message_round_trip_covers_all_variants() {
        let messages = [
            ControlMessage::Hello(HelloMessage {
                min_version: CURRENT_PROTOCOL_VERSION,
                max_version: CURRENT_PROTOCOL_VERSION,
                preferred_codecs: vec![VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264],
                features: FeatureFlags::INTRA_REFRESH.union(FeatureFlags::CURSOR_SHAPE),
                display: sample_display(),
                auth_token: "token".to_owned(),
            }),
            ControlMessage::HelloAck(HelloAckMessage {
                selected_version: CURRENT_PROTOCOL_VERSION,
                selected_codec: VideoCodec::Hevc,
                features: FeatureFlags::INTRA_REFRESH,
                display: sample_display(),
            }),
            ControlMessage::DisplayConfig(sample_display()),
            ControlMessage::CursorShape(CursorShape {
                shape_hash: 99,
                descriptor: CursorShapeDescriptor {
                    format: CursorPixelFormat::Color32Bgra,
                    width: 1,
                    height: 1,
                    hotspot_x: 0,
                    hotspot_y: 0,
                },
                bitmap: Bytes::from_static(&[1, 2, 3, 4]),
            }),
            ControlMessage::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }),
            ControlMessage::KeyFrameRequest(KeyFrameRequest {
                reason: PliReason::PacketLoss,
                last_good_frame_id: 12,
            }),
            ControlMessage::QosFeedback(QosFeedback {
                rtt_us: 3_000,
                loss_rate_ppm: 500,
                recv_bitrate_kbps: 10_000,
                decode_time_us: 2_000,
                jitter_us: 400,
                last_rendered_frame_id: 11,
            }),
            ControlMessage::Ping(PingMessage {
                seq: 1,
                sent_ts_us: 10,
            }),
            ControlMessage::Pong(PongMessage {
                seq: 1,
                echoed_sent_ts_us: 10,
                responder_ts_us: 12,
            }),
            ControlMessage::SessionError {
                code: SessionErrorCode::Unauthorized,
                message: "denied".to_owned(),
            },
            ControlMessage::Disconnect,
            ControlMessage::MonitorList(vec![MonitorInfo {
                monitor_id: 1,
                left: -1920,
                top: 0,
                width: 1920,
                height: 1080,
                dpi_x: 96,
                dpi_y: 96,
                refresh_hz: 144,
                is_primary: false,
                name: r"\\.\DISPLAY2".to_owned(),
            }]),
            ControlMessage::SelectMonitor { monitor_id: 1 },
        ];

        for msg in messages {
            let encoded = msg.encode().unwrap();
            let decoded = ControlMessage::decode(&encoded).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn control_stream_deframer_handles_partial_and_back_to_back_frames() {
        let first = ControlMessage::Ping(PingMessage {
            seq: 1,
            sent_ts_us: 100,
        });
        let second = ControlMessage::Disconnect;
        let bytes1 = first.encode().unwrap();
        let bytes2 = second.encode().unwrap();

        let mut stream = BytesMut::new();
        stream.extend_from_slice(&bytes1[..5]);
        assert_eq!(
            ControlMessage::try_decode_stream(&mut stream).unwrap(),
            None
        );

        stream.extend_from_slice(&bytes1[5..]);
        stream.extend_from_slice(&bytes2);
        assert_eq!(
            ControlMessage::try_decode_stream(&mut stream).unwrap(),
            Some(first)
        );
        assert_eq!(
            ControlMessage::try_decode_stream(&mut stream).unwrap(),
            Some(second)
        );
        assert!(stream.is_empty());
    }
}
