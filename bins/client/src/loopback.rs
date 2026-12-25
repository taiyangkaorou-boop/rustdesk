//! Local zero-copy GPU loopback pipeline: DXGI Capture -> NV12 -> MF Encode -> MF Decode -> D3D11.

use protocol::VideoCodec;
use render::PresentMode;

/// Parsed CLI options for the client binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopbackOptions {
    /// Run local GPU loopback mode instead of network client mode.
    pub enabled: bool,
    /// Preferred video codec (`Hevc` with automatic `H264` fallback).
    pub codec: VideoCodec,
    /// Target encoder bitrate in kilobits per second.
    pub bitrate_kbps: u32,
    /// Target frame rate in frames per second.
    pub target_fps: u32,
    /// DXGI monitor output index.
    pub output_index: u32,
    /// Presentation sync strategy.
    pub present_mode: PresentMode,
}

impl Default for LoopbackOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            codec: VideoCodec::Hevc,
            bitrate_kbps: 8_000,
            target_fps: 60,
            output_index: 0,
            present_mode: PresentMode::LowLatencyTearing,
        }
    }
}

#[cfg(target_os = "windows")]
mod runner {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::thread;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use capture::{
        CaptureError, CaptureEvent, ComMtaGuard, DxgiCapturer, DxgiCapturerConfig, MmcssGuard,
        ScreenCapturer,
    };
    use codec::{
        ColorConverter, D3d11ColorConverter, DecodedGpuTexture, DecoderConfig, EncodeInput,
        EncodedFrame, EncoderConfig, MfVideoDecoder, MfVideoEncoder, VideoDecoder, VideoEncoder,
    };
    use protocol::{BoundedFrameQueue, FrameTimings, LatestSlot, VideoCodec, monotonic_now_us};
    use render::{
        ColorSpace, RenderConfig, RenderFrame, RenderWindowConfig, RenderWindowHandle,
        run_render_window,
    };
    use windows::Win32::Graphics::Direct3D11::ID3D11Device;

    use super::LoopbackOptions;
    use crate::d3d11_init::create_shared_d3d11_device;

    struct EncodedQueue {
        queue: Mutex<BoundedFrameQueue<EncodedFrame>>,
        ready: Condvar,
        closed: AtomicBool,
    }

    impl EncodedQueue {
        fn new() -> Result<Self> {
            let queue =
                BoundedFrameQueue::new(2).map_err(|err| anyhow::anyhow!("queue init: {err}"))?;
            Ok(Self {
                queue: Mutex::new(queue),
                ready: Condvar::new(),
                closed: AtomicBool::new(false),
            })
        }

        fn push(&self, frame: EncodedFrame) -> bool {
            let is_idr = frame.is_keyframe();
            let mut guard = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            let outcome = guard.push_frame(frame, is_idr);
            self.ready.notify_one();
            outcome.needs_pli
        }

        fn pop_wait(&self, timeout: Duration) -> Option<EncodedFrame> {
            let guard = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            let (mut guard, _) = self
                .ready
                .wait_timeout_while(guard, timeout, |q| {
                    q.is_empty() && !self.closed.load(Ordering::Acquire)
                })
                .unwrap_or_else(PoisonError::into_inner);
            guard.pop_front()
        }

        fn close(&self) {
            self.closed.store(true, Ordering::Release);
            self.ready.notify_all();
        }
    }

    struct CaptureThreadCtx {
        device: ID3D11Device,
        options: LoopbackOptions,
        encoded_queue: Arc<EncodedQueue>,
        pli_flag: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
    }

    struct DecodeThreadCtx {
        device: ID3D11Device,
        codec: VideoCodec,
        width: u32,
        height: u32,
        encoded_queue: Arc<EncodedQueue>,
        render_slot: Arc<LatestSlot<RenderFrame<DecodedGpuTexture>>>,
        pli_flag: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
        window: RenderWindowHandle,
    }

    pub(super) fn run(options: LoopbackOptions) -> Result<()> {
        let device = create_shared_d3d11_device()?;
        let (tx_meta, rx_meta) = std::sync::mpsc::channel::<Result<(VideoCodec, u32, u32)>>();

        let encoded_queue = Arc::new(EncodedQueue::new()?);
        let render_slot = Arc::new(LatestSlot::<RenderFrame<DecodedGpuTexture>>::new());
        let pli_flag = Arc::new(AtomicBool::new(true));
        let shutdown = Arc::new(AtomicBool::new(false));

        let cap_ctx = CaptureThreadCtx {
            device: device.clone(),
            options,
            encoded_queue: Arc::clone(&encoded_queue),
            pli_flag: Arc::clone(&pli_flag),
            shutdown: Arc::clone(&shutdown),
        };
        let capture_thread = thread::Builder::new()
            .name("rdx-capture-encode".to_owned())
            .spawn(move || run_capture_encode(cap_ctx, tx_meta))
            .context("spawn rdx-capture-encode thread")?;

        let (active_codec, width, height) = rx_meta
            .recv()
            .context("capture-encode thread exited before reporting output info")??;

        let render_cfg = RenderWindowConfig {
            title: format!("RustDesk-Next M2 Loopback ({active_codec:?} {width}x{height})"),
            render: RenderConfig {
                width,
                height,
                present_mode: options.present_mode,
                color_space: ColorSpace::Bt709Limited,
            },
            hide_local_cursor: false,
        };

        let decode_handle_slot: Arc<Mutex<Option<thread::JoinHandle<()>>>> =
            Arc::new(Mutex::new(None));
        let dec_handle_ref = Arc::clone(&decode_handle_slot);
        let enc_q_ref = Arc::clone(&encoded_queue);
        let ren_slot_ref = Arc::clone(&render_slot);
        let pli_ref = Arc::clone(&pli_flag);
        let shut_ref = Arc::clone(&shutdown);
        let dev_ref = device.clone();

        let ui_result = run_render_window(
            device,
            render_cfg,
            Arc::clone(&render_slot),
            Arc::clone(&shutdown),
            move |window_handle| {
                let dec_ctx = DecodeThreadCtx {
                    device: dev_ref,
                    codec: active_codec,
                    width,
                    height,
                    encoded_queue: enc_q_ref,
                    render_slot: ren_slot_ref,
                    pli_flag: pli_ref,
                    shutdown: shut_ref,
                    window: window_handle,
                };
                if let Ok(handle) = thread::Builder::new()
                    .name("rdx-decode".to_owned())
                    .spawn(move || run_decode(dec_ctx))
                {
                    let mut slot = dec_handle_ref
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *slot = Some(handle);
                }
            },
        );

        shutdown.store(true, Ordering::Release);
        encoded_queue.close();
        render_slot.close();
        if let Some(handle) = decode_handle_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
        let _ = capture_thread.join();
        ui_result.context("render window loop failed")
    }

    fn resolve_loopback_codec(preferred: VideoCodec) -> VideoCodec {
        if preferred == VideoCodec::Hevc
            && !codec::probe_hardware_decoders().contains(&VideoCodec::Hevc)
        {
            tracing::info!("HEVC DXVA decoder unavailable; using H.264 for loopback");
            return VideoCodec::H264;
        }
        preferred
    }

    fn run_capture_encode(
        ctx: CaptureThreadCtx,
        tx_meta: std::sync::mpsc::Sender<Result<(VideoCodec, u32, u32)>>,
    ) {
        let Ok(_com) = ComMtaGuard::new() else {
            let _ = tx_meta.send(Err(anyhow::anyhow!("COM MTA init failed")));
            return;
        };
        let _mmcss = MmcssGuard::register();

        let init = (|| -> Result<(DxgiCapturer, D3d11ColorConverter, MfVideoEncoder, VideoCodec)> {
            let capturer = DxgiCapturer::new(
                ctx.device.clone(),
                DxgiCapturerConfig {
                    output_index: ctx.options.output_index,
                    pool_size: 3,
                },
            )?;
            let info = capturer.output_info();
            let converter = D3d11ColorConverter::new(ctx.device.clone(), info.width, info.height, 3)?;
            let enc_cfg = EncoderConfig {
                codec: resolve_loopback_codec(ctx.options.codec),
                width: converter.output_width(),
                height: converter.output_height(),
                target_fps: ctx.options.target_fps,
                bitrate_kbps: ctx.options.bitrate_kbps,
                intra_refresh: true,
            };
            let (encoder, selected) = MfVideoEncoder::new_with_fallback(ctx.device.clone(), enc_cfg)?;
            Ok((capturer, converter, encoder, selected))
        })();

        let (mut capturer, mut converter, mut encoder, selected) = match init {
            Ok(parts) => parts,
            Err(err) => {
                let _ = tx_meta.send(Err(err));
                return;
            }
        };
        let info = capturer.output_info();
        let _ = tx_meta.send(Ok((selected, info.width, info.height)));
        let timeout_ms = (1_000 / ctx.options.target_fps.max(1)).max(8);
        while !ctx.shutdown.load(Ordering::Acquire) {
            let force_refresh = ctx.pli_flag.swap(false, Ordering::AcqRel);
            let step = CaptureStepState {
                ctx: &ctx,
                capturer: &mut capturer,
                converter: &mut converter,
                encoder: &mut encoder,
            };
            if !run_capture_step(step, timeout_ms, force_refresh) {
                break;
            }
        }
    }

    struct CaptureStepState<'a> {
        ctx: &'a CaptureThreadCtx,
        capturer: &'a mut DxgiCapturer,
        converter: &'a mut D3d11ColorConverter,
        encoder: &'a mut MfVideoEncoder,
    }

    fn run_capture_step(s: CaptureStepState<'_>, timeout_ms: u32, force_refresh: bool) -> bool {
        match s.capturer.capture_next_frame(timeout_ms, force_refresh) {
            Ok(CaptureEvent::Frame { frame, .. }) => {
                let Ok(nv12) = s.converter.convert(&frame.texture) else {
                    return true;
                };
                let input = EncodeInput {
                    capture_ts_us: frame.capture_ts_us,
                    force_keyframe: force_refresh,
                    texture: nv12,
                };
                match s.encoder.encode(&input) {
                    Ok(Some(encoded)) => {
                        if s.ctx.encoded_queue.push(encoded) {
                            s.ctx.pli_flag.store(true, Ordering::Release);
                        }
                    }
                    Ok(None) if force_refresh => {
                        s.ctx.pli_flag.store(true, Ordering::Release);
                    }
                    Ok(None) => {}
                    Err(err) => tracing::warn!(error = %err, "encoder error"),
                }
            }
            Ok(CaptureEvent::CursorOnly(_) | CaptureEvent::NoChange | CaptureEvent::Timeout)
                if force_refresh =>
            {
                s.ctx.pli_flag.store(true, Ordering::Release);
            }
            Ok(CaptureEvent::CursorOnly(_) | CaptureEvent::NoChange | CaptureEvent::Timeout) => {}
            Err(CaptureError::AccessLost) => {
                tracing::info!("DXGI access lost; recreating duplicator");
                if s.capturer.recreate().is_ok() {
                    s.ctx.pli_flag.store(true, Ordering::Release);
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "fatal capture error");
                s.ctx.shutdown.store(true, Ordering::Release);
                return false;
            }
        }
        true
    }

    fn run_decode(ctx: DecodeThreadCtx) {
        let Ok(_com) = ComMtaGuard::new() else {
            return;
        };
        let _mmcss = MmcssGuard::register();
        let mut decoder = match MfVideoDecoder::new(
            ctx.device,
            DecoderConfig {
                codec: ctx.codec,
                width: ctx.width,
                height: ctx.height,
            },
        ) {
            Ok(dec) => dec,
            Err(err) => {
                tracing::error!(error = %err, codec = ?ctx.codec, "failed to initialize hardware video decoder");
                ctx.shutdown.store(true, Ordering::Release);
                ctx.window.request_redraw();
                return;
            }
        };

        let mut decoded_any = false;
        while !ctx.shutdown.load(Ordering::Acquire) {
            let Some(mut encoded) = ctx.encoded_queue.pop_wait(Duration::from_millis(50)) else {
                continue;
            };
            let send_ts = monotonic_now_us();
            let recv_ts = send_ts;
            if encoded.is_keyframe() && decoded_any {
                let _ = decoder.reset();
            }
            encoded.payload = encoded.payload.clone();
            match decoder.decode(&encoded) {
                Ok(Some(decoded)) => {
                    decoded_any = true;
                    let timings = FrameTimings {
                        capture_ts_us: encoded.capture_ts_us,
                        encode_done_ts_us: encoded.encode_done_ts_us,
                        send_ts_us: send_ts,
                        recv_ts_us: recv_ts,
                        decode_done_ts_us: decoded.decode_done_ts_us,
                        present_ts_us: 0,
                    };
                    ctx.render_slot.push(RenderFrame {
                        frame_id: decoded.frame_id,
                        subresource_index: decoded.subresource_index,
                        color_space: ColorSpace::Bt709Limited,
                        timings,
                        texture: decoded.texture,
                    });
                    ctx.window.request_redraw();
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "decoder error; requesting PLI");
                    ctx.pli_flag.store(true, Ordering::Release);
                }
            }
        }
    }
}

/// Runs the M2 local GPU zero-copy loopback pipeline.
#[cfg(target_os = "windows")]
pub fn run_loopback(options: LoopbackOptions) -> anyhow::Result<()> {
    runner::run(options)
}
