//! Color conversion, hardware video encoder, decoder, ABR, and PLI recovery abstractions.
//!
//! Low-latency defaults enforce `b_frames = 0` and prefer HEVC with H.264 fallback.
//!
//! # Examples
//! ```
//! use codec::{AbrConfig, AbrController};
//! use protocol::QosFeedback;
//!
//! let mut abr = AbrController::new(AbrConfig::default())?;
//! let initial = abr.current_bitrate_kbps();
//! let decision = abr.on_feedback(
//!     &QosFeedback {
//!         rtt_us: 10_000,
//!         loss_rate_ppm: 100_000,
//!         recv_bitrate_kbps: 5_000,
//!         decode_time_us: 2_000,
//!         jitter_us: 500,
//!         last_rendered_frame_id: 1,
//!     },
//!     1_000_000,
//! );
//! assert!(decision.target_bitrate_kbps < initial);
//! # Ok::<(), codec::CodecError>(())
//! ```

mod abr;
mod error;
mod nalu;
mod recovery;
#[cfg(target_os = "windows")]
mod win32;

pub use abr::{AbrConfig, AbrController, AbrDecision};
use bytes::Bytes;
pub use error::CodecError;
pub use nalu::{
    NaluSlice, align_even_dimension, has_parameter_sets, is_keyframe_bitstream, parse_annex_b_nalus,
};
use protocol::VideoCodec;
pub use recovery::{RecoveryConfig, RecoveryController};
#[cfg(target_os = "windows")]
pub use win32::{
    D3d11ColorConverter, DecodedGpuTexture, MfSessionGuard, MfVideoDecoder, MfVideoEncoder,
    probe_hardware_decoders, probe_hardware_encoders,
};

/// Configuration for low-latency hardware video encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Selected video codec (defaults to HEVC with H.264 fallback during negotiation).
    pub codec: VideoCodec,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Target frame rate in frames per second.
    pub target_fps: u32,
    /// Initial target bitrate in kilobits per second.
    pub bitrate_kbps: u32,
    /// Enables periodic Intra-Refresh instead of periodic full IDR spikes.
    pub intra_refresh: bool,
}

impl EncoderConfig {
    /// Validates geometry, frame rate, and bitrate invariants.
    ///
    /// # Errors
    /// Returns [`CodecError::InvalidConfig`] when any required field is zero.
    pub fn validate(&self) -> Result<(), CodecError> {
        if self.width == 0 || self.height == 0 {
            return Err(CodecError::InvalidConfig {
                reason: "width and height must be non-zero".to_owned(),
            });
        }
        if self.target_fps == 0 {
            return Err(CodecError::InvalidConfig {
                reason: "target_fps must be non-zero".to_owned(),
            });
        }
        if self.bitrate_kbps == 0 {
            return Err(CodecError::InvalidConfig {
                reason: "bitrate_kbps must be non-zero".to_owned(),
            });
        }
        Ok(())
    }
}

/// Configuration for low-latency hardware video decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecoderConfig {
    /// Negotiated video codec.
    pub codec: VideoCodec,
    /// Expected stream width in pixels.
    pub width: u32,
    /// Expected stream height in pixels.
    pub height: u32,
}

impl DecoderConfig {
    /// Validates decoder dimensions.
    ///
    /// # Errors
    /// Returns [`CodecError::InvalidConfig`] if width or height is zero.
    pub fn validate(&self) -> Result<(), CodecError> {
        if self.width == 0 || self.height == 0 {
            return Err(CodecError::InvalidConfig {
                reason: "decoder width and height must be non-zero".to_owned(),
            });
        }
        Ok(())
    }
}

/// Input frame passed to a [`VideoEncoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeInput<T> {
    /// Monotonic host capture timestamp in microseconds.
    pub capture_ts_us: u64,
    /// Requests an immediate IDR frame (e.g. on session start or PLI).
    pub force_keyframe: bool,
    /// NV12 GPU texture handle (or mock payload in tests).
    pub texture: T,
}

/// Encoded bitstream frame produced by a [`VideoEncoder`] and consumed by a [`VideoDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    /// Codec used to produce `payload`.
    pub codec: VideoCodec,
    /// Monotonic host frame identifier.
    pub frame_id: u32,
    /// Monotonic host capture timestamp in microseconds.
    pub capture_ts_us: u64,
    /// Monotonic timestamp when encoding finished in microseconds.
    pub encode_done_ts_us: u64,
    /// `true` when this frame is an IDR / keyframe.
    pub is_keyframe: bool,
    /// `true` when this frame participates in an Intra-Refresh cycle.
    pub is_intra_refresh: bool,
    /// Encoded Annex-B / elementary stream bytes backed by zero-copy [`Bytes`].
    pub payload: Bytes,
}

impl EncodedFrame {
    /// Returns `true` when this frame is an IDR keyframe.
    #[must_use]
    pub const fn is_keyframe(&self) -> bool {
        self.is_keyframe
    }

    /// Returns `true` when this frame uses Intra-Refresh.
    #[must_use]
    pub const fn is_intra_refresh(&self) -> bool {
        self.is_intra_refresh
    }

    /// Returns the encoded payload bytes.
    #[must_use]
    pub const fn payload(&self) -> &Bytes {
        &self.payload
    }
}

/// Decoded NV12 video frame carrying both texture handle and array subresource index.
///
/// DXVA hardware decoders commonly output slices inside a `Texture2DArray`, so keeping
/// `subresource_index` explicit allows zero-copy HLSL shader rendering in milestone M2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrame<T> {
    /// Frame identifier matching the source encoded frame.
    pub frame_id: u32,
    /// Monotonic host capture timestamp in microseconds.
    pub capture_ts_us: u64,
    /// Monotonic client timestamp when decoding finished in microseconds.
    pub decode_done_ts_us: u64,
    /// Texture array slice index containing the decoded NV12 frame.
    pub subresource_index: u32,
    /// GPU texture handle (or mock payload in tests).
    pub texture: T,
}

/// Converts BGRA desktop textures into NV12 textures inside GPU memory.
pub trait ColorConverter {
    /// Source BGRA texture type.
    type InputTexture;
    /// Destination NV12 texture type.
    type OutputTexture;

    /// Performs a GPU-only BGRA-to-NV12 conversion.
    ///
    /// # Errors
    /// Returns [`CodecError`] on device loss or conversion failure.
    fn convert(&mut self, input: &Self::InputTexture) -> Result<Self::OutputTexture, CodecError>;
}

/// Boundary trait for low-latency hardware video encoders.
pub trait VideoEncoder {
    /// Input NV12 texture type.
    type InputTexture;

    /// Encodes a single frame, returning `Ok(None)` if the encoder requests more input.
    ///
    /// # Errors
    /// Returns [`CodecError`] on invalid state, device loss, or encoder failure.
    fn encode(
        &mut self,
        input: &EncodeInput<Self::InputTexture>,
    ) -> Result<Option<EncodedFrame>, CodecError>;

    /// Updates the encoder target bitrate dynamically for ABR feedback.
    ///
    /// # Errors
    /// Returns [`CodecError`] if the encoder rejects the bitrate value.
    fn update_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), CodecError>;

    /// Forces the next encoded frame to be an IDR keyframe.
    ///
    /// # Errors
    /// Returns [`CodecError`] if the encoder cannot honor the request.
    fn request_keyframe(&mut self) -> Result<(), CodecError>;
}

/// Boundary trait for low-latency hardware video decoders.
pub trait VideoDecoder {
    /// Output NV12 texture type.
    type OutputTexture;

    /// Decodes a single encoded frame into a zero-copy GPU texture.
    ///
    /// # Errors
    /// Returns [`CodecError`] on bitstream error, device loss, or decoder failure.
    fn decode(
        &mut self,
        frame: &EncodedFrame,
    ) -> Result<Option<DecodedFrame<Self::OutputTexture>>, CodecError>;

    /// Flushes and resets decoder reference state (e.g. after severe packet loss).
    ///
    /// # Errors
    /// Returns [`CodecError`] if the decoder fails to reset.
    fn reset(&mut self) -> Result<(), CodecError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockCodec {
        next_frame_id: u32,
        force_idr: bool,
        bitrate_kbps: u32,
    }

    impl VideoEncoder for MockCodec {
        type InputTexture = u32;

        fn encode(
            &mut self,
            input: &EncodeInput<Self::InputTexture>,
        ) -> Result<Option<EncodedFrame>, CodecError> {
            let is_keyframe = input.force_keyframe || self.force_idr;
            self.force_idr = false;
            let frame_id = self.next_frame_id;
            self.next_frame_id += 1;
            Ok(Some(EncodedFrame {
                codec: VideoCodec::Hevc,
                frame_id,
                capture_ts_us: input.capture_ts_us,
                encode_done_ts_us: input.capture_ts_us + 2_000,
                is_keyframe,
                is_intra_refresh: !is_keyframe,
                payload: Bytes::from_static(b"\x00\x00\x00\x01"),
            }))
        }

        fn update_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), CodecError> {
            self.bitrate_kbps = bitrate_kbps;
            Ok(())
        }

        fn request_keyframe(&mut self) -> Result<(), CodecError> {
            self.force_idr = true;
            Ok(())
        }
    }

    impl VideoDecoder for MockCodec {
        type OutputTexture = u32;

        fn decode(
            &mut self,
            frame: &EncodedFrame,
        ) -> Result<Option<DecodedFrame<Self::OutputTexture>>, CodecError> {
            Ok(Some(DecodedFrame {
                frame_id: frame.frame_id,
                capture_ts_us: frame.capture_ts_us,
                decode_done_ts_us: frame.encode_done_ts_us + 1_500,
                subresource_index: 0,
                texture: frame.frame_id,
            }))
        }

        fn reset(&mut self) -> Result<(), CodecError> {
            Ok(())
        }
    }

    #[test]
    fn encoder_config_validates_non_zero_fields() {
        let mut cfg = EncoderConfig {
            codec: VideoCodec::Hevc,
            width: 1920,
            height: 1080,
            target_fps: 60,
            bitrate_kbps: 8_000,
            intra_refresh: true,
        };
        assert!(cfg.validate().is_ok());
        cfg.bitrate_kbps = 0;
        assert!(matches!(
            cfg.validate(),
            Err(CodecError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn mock_encoder_and_decoder_round_trip_honors_keyframe_request() {
        let mut codec = MockCodec {
            next_frame_id: 1,
            force_idr: false,
            bitrate_kbps: 6_000,
        };
        codec.update_bitrate(4_000).unwrap();
        assert_eq!(codec.bitrate_kbps, 4_000);
        codec.request_keyframe().unwrap();

        let encoded = codec
            .encode(&EncodeInput {
                capture_ts_us: 100,
                force_keyframe: false,
                texture: 0,
            })
            .unwrap()
            .unwrap();
        assert!(encoded.is_keyframe());
        assert!(!encoded.is_intra_refresh());

        let decoded = codec.decode(&encoded).unwrap().unwrap();
        assert_eq!(decoded.frame_id, encoded.frame_id);
        assert_eq!(decoded.subresource_index, 0);
    }
}
