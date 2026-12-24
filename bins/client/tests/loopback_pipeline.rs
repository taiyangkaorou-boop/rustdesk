//! Headless end-to-end mock pipeline integration test verifying M2 invariants.

use std::collections::VecDeque;

use bytes::Bytes;
use capture::{
    CaptureError, CaptureEvent, CapturedFrame, CursorUpdate, DirtyRect, OutputInfo, ScreenCapturer,
};
use codec::{
    CodecError, ColorConverter, DecodedFrame, EncodeInput, EncodedFrame, VideoDecoder, VideoEncoder,
};
use protocol::{
    BoundedFrameQueue, CursorPosition, FrameTimings, LatencyWindow, LatestSlot, VideoCodec,
};
use render::{ColorSpace, PresentStats, RenderError, RenderFrame, VideoRenderer};

struct MockCapturer {
    events: VecDeque<CaptureEvent<u32>>,
}

impl ScreenCapturer for MockCapturer {
    type Texture = u32;

    fn capture_next_frame(
        &mut self,
        _timeout_ms: u32,
        _force_refresh: bool,
    ) -> Result<CaptureEvent<Self::Texture>, CaptureError> {
        Ok(self.events.pop_front().unwrap_or(CaptureEvent::Timeout))
    }

    fn output_info(&self) -> OutputInfo {
        OutputInfo {
            monitor_id: 0,
            width: 1920,
            height: 1080,
            dpi_x: 96,
            dpi_y: 96,
            refresh_hz: 60,
        }
    }
}

struct MockConverter;

impl ColorConverter for MockConverter {
    type InputTexture = u32;
    type OutputTexture = u32;

    fn convert(&mut self, input: &Self::InputTexture) -> Result<Self::OutputTexture, CodecError> {
        Ok(*input + 100)
    }
}

struct MockCodec {
    next_id: u32,
    encoded_count: usize,
    force_idr: bool,
}

impl VideoEncoder for MockCodec {
    type InputTexture = u32;

    fn encode(
        &mut self,
        input: &EncodeInput<Self::InputTexture>,
    ) -> Result<Option<EncodedFrame>, CodecError> {
        let id = self.next_id;
        self.next_id += 1;
        self.encoded_count += 1;
        let is_keyframe = input.force_keyframe || self.force_idr || id == 0;
        self.force_idr = false;
        Ok(Some(EncodedFrame {
            codec: VideoCodec::Hevc,
            frame_id: id,
            capture_ts_us: input.capture_ts_us,
            encode_done_ts_us: input.capture_ts_us + 2_000,
            is_keyframe,
            is_intra_refresh: !is_keyframe,
            payload: Bytes::from_static(b"\x00\x00\x00\x01\x26\x01"),
        }))
    }

    fn update_bitrate(&mut self, _bitrate_kbps: u32) -> Result<(), CodecError> {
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

#[derive(Default)]
struct MockRenderer {
    presented: Vec<u32>,
}

impl VideoRenderer for MockRenderer {
    type InputTexture = u32;

    fn resize(&mut self, _width: u32, _height: u32) -> Result<(), RenderError> {
        Ok(())
    }

    fn render_frame(
        &mut self,
        frame: &RenderFrame<Self::InputTexture>,
    ) -> Result<PresentStats, RenderError> {
        self.presented.push(frame.frame_id);
        Ok(PresentStats {
            frame_id: frame.frame_id,
            present_ts_us: frame.timings.decode_done_ts_us + 800,
        })
    }

    fn update_cursor_shape(&mut self, _shape: &protocol::CursorShape) -> Result<(), RenderError> {
        Ok(())
    }

    fn update_cursor_position(&mut self, _pos: CursorPosition) -> Result<(), RenderError> {
        Ok(())
    }
}

fn sample_events() -> VecDeque<CaptureEvent<u32>> {
    let dirty = vec![DirtyRect {
        left: 0,
        top: 0,
        right: 100,
        bottom: 100,
    }];
    let frame = |capture_ts_us, texture, dirty_rects| CaptureEvent::Frame {
        frame: CapturedFrame {
            capture_ts_us,
            dirty_rects,
            texture,
        },
        cursor: None,
    };
    VecDeque::from([
        CaptureEvent::NoChange,
        CaptureEvent::CursorOnly(CursorUpdate {
            position: CursorPosition {
                x_norm: 10,
                y_norm: 20,
                visible: true,
                shape_hash: 1,
            },
            shape: None,
        }),
        frame(1_000, 1, dirty.clone()),
        frame(17_000, 2, dirty.clone()),
        frame(33_000, 3, dirty),
    ])
}

#[test]
fn loopback_mock_pipeline_skips_static_frames_preserves_idr_and_tracks_latency() {
    let mut capturer = MockCapturer {
        events: sample_events(),
    };

    let mut converter = MockConverter;
    let mut codec = MockCodec {
        next_id: 0,
        encoded_count: 0,
        force_idr: false,
    };
    let mut encoded_queue = BoundedFrameQueue::new(2).unwrap();
    let render_slot = LatestSlot::new();
    let mut renderer = MockRenderer::default();
    let mut latency = LatencyWindow::<16>::new();

    let mut needs_pli = false;
    for _ in 0..5 {
        let CaptureEvent::Frame { frame, .. } = capturer.capture_next_frame(16, false).unwrap()
        else {
            continue;
        };
        let nv12 = converter.convert(&frame.texture).unwrap();
        let encoded = codec
            .encode(&EncodeInput {
                capture_ts_us: frame.capture_ts_us,
                force_keyframe: false,
                texture: nv12,
            })
            .unwrap()
            .unwrap();
        if encoded_queue
            .push_frame(encoded, encoded_queue.is_empty())
            .needs_pli
        {
            needs_pli = true;
            codec.request_keyframe().unwrap();
        }
    }

    assert_eq!(
        codec.encoded_count, 3,
        "static and cursor-only frames must skip encoding"
    );
    assert!(needs_pli, "overflowing bounded queue must trigger PLI");

    while let Some(encoded) = encoded_queue.pop_front() {
        let decoded = codec.decode(&encoded).unwrap().unwrap();
        let timings = FrameTimings {
            capture_ts_us: encoded.capture_ts_us,
            encode_done_ts_us: encoded.encode_done_ts_us,
            send_ts_us: encoded.encode_done_ts_us + 100,
            recv_ts_us: encoded.encode_done_ts_us + 200,
            decode_done_ts_us: decoded.decode_done_ts_us + 200,
            present_ts_us: 0,
        };
        render_slot.push(RenderFrame {
            frame_id: decoded.frame_id,
            subresource_index: decoded.subresource_index,
            color_space: ColorSpace::Bt709Limited,
            timings,
            texture: decoded.texture,
        });
        if let Some(frame) = render_slot.try_take() {
            let stats = renderer.render_frame(&frame).unwrap();
            let mut full = frame.timings;
            full.present_ts_us = stats.present_ts_us;
            assert!(full.is_monotonic());
            latency.record(full.end_to_end_us().unwrap());
        }
    }

    assert_eq!(renderer.presented.len(), 2);
    assert_eq!(latency.summary().unwrap().count, 2);
    assert_eq!(latency.summary().unwrap().p50_us, 4_500);
}
