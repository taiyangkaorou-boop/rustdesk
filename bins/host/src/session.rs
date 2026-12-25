//! Host QUIC session loop orchestrating DXGI capture, MF encoding, media TX, and input RX.

#[cfg(target_os = "windows")]
mod runner {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use capture::{
        CaptureError, CaptureEvent, ComMtaGuard, CursorUpdate, DxgiCapturer, DxgiCapturerConfig,
        MmcssGuard, OutputInfo, ScreenCapturer,
    };
    use codec::{
        ColorConverter, D3d11ColorConverter, EncodeInput, EncoderConfig, MfVideoEncoder,
        VideoEncoder,
    };
    use input::{InputInjector, ViewportRect, Win32InputInjector};
    use protocol::{
        ControlMessage, DisplayConfig, FeatureFlags, PongMessage, VideoCodec, monotonic_now_us,
    };
    use transport::{
        HostHandshakeConfig, MediaPacketizer, QuicControlSender, QuicMediaSender,
        QuicServerEndpoint, QuicTransport, VideoPacketMetadata,
    };
    use windows::Win32::Graphics::Direct3D11::ID3D11Device;

    use crate::cli::HostOptions;
    use crate::d3d11_init::create_shared_d3d11_device;

    type CaptureInitMeta = Result<(OutputInfo, (i32, i32))>;

    struct CaptureCtx {
        device: ID3D11Device,
        options: HostOptions,
        media_tx: QuicMediaSender,
        control_tx: QuicControlSender,
        pli_flag: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
        meta_tx: mpsc::Sender<CaptureInitMeta>,
        codec_rx: mpsc::Receiver<VideoCodec>,
        monitor_tx: mpsc::Sender<ViewportRect>,
    }

    struct ControlLoopCtx<'a> {
        conn: &'a mut QuicTransport,
        injector: &'a mut Win32InputInjector,
        monitor_rx: &'a mpsc::Receiver<ViewportRect>,
        control_tx: &'a QuicControlSender,
        pli_flag: &'a AtomicBool,
        session_stop: &'a AtomicBool,
        global_stop: &'a AtomicBool,
    }

    pub(super) fn run(
        bind_addr: SocketAddr,
        options: HostOptions,
        stop: Arc<AtomicBool>,
    ) -> Result<()> {
        let server = QuicServerEndpoint::bind(bind_addr).context("bind QUIC server endpoint")?;
        let local_addr = server.local_addr().context("query QUIC local address")?;
        let fingerprint = server.cert_fingerprint_hex();
        tracing::info!(
            addr = %local_addr,
            cert_fingerprint = %fingerprint,
            "host QUIC server listening"
        );

        let supported = resolve_supported_codecs(options.codec);
        while !stop.load(Ordering::Acquire) {
            let Some(conn) = server.accept_timeout(Duration::from_millis(500))? else {
                continue;
            };
            if let Err(err) = handle_session(conn, &options, &supported, Arc::clone(&stop)) {
                tracing::warn!(error = %err, "host session ended with error");
            }
            if options.once {
                break;
            }
        }
        server.close();
        Ok(())
    }

    fn resolve_supported_codecs(preferred: VideoCodec) -> Vec<VideoCodec> {
        let probed = codec::probe_hardware_encoders();
        let mut available = if probed.is_empty() {
            vec![VideoCodec::Hevc, VideoCodec::H264]
        } else {
            probed
        };
        if preferred == VideoCodec::H264 && available.contains(&VideoCodec::H264) {
            return vec![VideoCodec::H264];
        }
        if let Some(pos) = available.iter().position(|c| *c == preferred) {
            available.swap(0, pos);
        }
        available
    }

    fn output_to_display(info: OutputInfo) -> DisplayConfig {
        DisplayConfig {
            monitor_id: info.monitor_id,
            width: info.width,
            height: info.height,
            dpi_x: info.dpi_x,
            dpi_y: info.dpi_y,
            refresh_hz: info.refresh_hz,
        }
    }

    fn handle_session(
        mut conn: QuicTransport,
        options: &HostOptions,
        supported: &[VideoCodec],
        global_stop: Arc<AtomicBool>,
    ) -> Result<()> {
        let device = create_shared_d3d11_device()?;
        let session_stop = Arc::new(AtomicBool::new(false));
        let pli_flag = Arc::new(AtomicBool::new(true));
        let (meta_tx, meta_rx) = mpsc::channel::<CaptureInitMeta>();
        let (codec_tx, codec_rx) = mpsc::channel::<VideoCodec>();
        let (monitor_tx, monitor_rx) = mpsc::channel::<ViewportRect>();
        let control_tx = conn.control_sender();
        let cap_ctx = CaptureCtx {
            device,
            options: options.clone(),
            media_tx: conn.media_sender(),
            control_tx: control_tx.clone(),
            pli_flag: Arc::clone(&pli_flag),
            shutdown: Arc::clone(&session_stop),
            meta_tx,
            codec_rx,
            monitor_tx,
        };
        let cap_thread = thread::Builder::new()
            .name("rdx-host-capture-encode".to_owned())
            .spawn(move || run_capture_encode(cap_ctx))
            .context("spawn rdx-host-capture-encode")?;

        let (output_info, (origin_x, origin_y)) = meta_rx
            .recv()
            .context("capture thread exited before reporting display info")??;

        let hs_cfg = HostHandshakeConfig {
            auth_token: options.token.clone(),
            supported_codecs: supported.to_vec(),
            features: FeatureFlags::INTRA_REFRESH.union(FeatureFlags::CURSOR_SHAPE),
            display: output_to_display(output_info),
        };
        let negotiated = match conn.perform_host_handshake(&hs_cfg, Duration::from_secs(5)) {
            Ok(session) => session,
            Err(err) => {
                drop(codec_tx);
                session_stop.store(true, Ordering::Release);
                let _ = cap_thread.join();
                return Err(err).context("host handshake failed");
            }
        };
        tracing::info!(
            codec = ?negotiated.codec,
            width = output_info.width,
            height = output_info.height,
            origin_x,
            origin_y,
            "client session authenticated"
        );
        let _ = codec_tx.send(negotiated.codec);

        let mut injector = Win32InputInjector::new(ViewportRect {
            left: origin_x,
            top: origin_y,
            width: output_info.width,
            height: output_info.height,
        })
        .context("initialize Win32InputInjector")?;

        run_control_loop(ControlLoopCtx {
            conn: &mut conn,
            injector: &mut injector,
            monitor_rx: &monitor_rx,
            control_tx: &control_tx,
            pli_flag: &pli_flag,
            session_stop: &session_stop,
            global_stop: &global_stop,
        });

        let _ = injector.release_all();
        session_stop.store(true, Ordering::Release);
        conn.close();
        let _ = cap_thread.join();
        Ok(())
    }

    fn run_control_loop(ctx: ControlLoopCtx<'_>) {
        while !ctx.session_stop.load(Ordering::Acquire) && !ctx.global_stop.load(Ordering::Acquire)
        {
            while let Ok(rect) = ctx.monitor_rx.try_recv() {
                let _ = ctx.injector.set_monitor(rect);
            }
            match ctx.conn.recv_control_timeout(Duration::from_millis(50)) {
                Ok(Some(ControlMessage::Input(ev))) => {
                    if let Err(err) = ctx.injector.inject(ev) {
                        tracing::trace!(error = %err, "input injection failed");
                    }
                }
                Ok(Some(ControlMessage::KeyFrameRequest(_))) => {
                    ctx.pli_flag.store(true, Ordering::Release);
                }
                Ok(Some(ControlMessage::Ping(ping))) => {
                    let _ = ctx
                        .control_tx
                        .try_send_control(ControlMessage::Pong(PongMessage {
                            seq: ping.seq,
                            echoed_sent_ts_us: ping.sent_ts_us,
                            responder_ts_us: monotonic_now_us(),
                        }));
                }
                Ok(Some(ControlMessage::Disconnect)) | Err(_) => break,
                Ok(Some(_)) | Ok(None) => {}
            }
        }
    }

    fn run_capture_encode(ctx: CaptureCtx) {
        let Ok(_com) = ComMtaGuard::new() else {
            let _ = ctx
                .meta_tx
                .send(Err(anyhow::anyhow!("COM MTA init failed")));
            ctx.shutdown.store(true, Ordering::Release);
            return;
        };
        let _mmcss = MmcssGuard::register();

        let capturer = match DxgiCapturer::new(
            ctx.device.clone(),
            DxgiCapturerConfig {
                output_index: ctx.options.output_index,
                pool_size: 3,
            },
        ) {
            Ok(cap) => cap,
            Err(err) => {
                let _ = ctx.meta_tx.send(Err(err.into()));
                ctx.shutdown.store(true, Ordering::Release);
                return;
            }
        };
        let info = capturer.output_info();
        let origin = capturer.desktop_origin();
        if ctx.meta_tx.send(Ok((info, origin))).is_err() {
            return;
        }
        let Ok(requested_codec) = ctx.codec_rx.recv() else {
            return;
        };

        let (mut capturer, mut converter, mut encoder, active_codec) =
            match init_encoder_pipeline(&ctx, capturer, requested_codec) {
                Ok(parts) => parts,
                Err(err) => {
                    tracing::error!(error = %err, "host encoder pipeline init failed");
                    ctx.shutdown.store(true, Ordering::Release);
                    return;
                }
            };
        let mut packetizer = MediaPacketizer::new(ctx.media_tx.max_datagram_payload());
        let mut shards = Vec::with_capacity(32);
        let mut cursor_seq = 0u32;
        let timeout_ms = (1_000 / ctx.options.target_fps.max(1)).max(8);

        while !ctx.shutdown.load(Ordering::Acquire) {
            let force_refresh = ctx.pli_flag.swap(false, Ordering::AcqRel);
            match capturer.capture_next_frame(timeout_ms, force_refresh) {
                Ok(CaptureEvent::Frame { frame, cursor }) => {
                    if let Some(update) = cursor {
                        send_cursor(&ctx, &mut packetizer, &mut cursor_seq, update);
                    }
                    let mut send_ctx = EncodeSendCtx {
                        ctx: &ctx,
                        converter: &mut converter,
                        encoder: &mut encoder,
                        packetizer: &packetizer,
                        codec: active_codec,
                    };
                    if !encode_and_send_frame(&mut send_ctx, &frame, force_refresh, &mut shards) {
                        return;
                    }
                }
                Ok(CaptureEvent::CursorOnly(update)) => {
                    send_cursor(&ctx, &mut packetizer, &mut cursor_seq, update);
                }
                Ok(CaptureEvent::NoChange | CaptureEvent::Timeout) => {}
                Err(CaptureError::AccessLost) => {
                    if capturer.recreate().is_ok() {
                        notify_geometry(&ctx, &capturer);
                        ctx.pli_flag.store(true, Ordering::Release);
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "fatal host capture error");
                    ctx.shutdown.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }

    struct EncodeSendCtx<'a> {
        ctx: &'a CaptureCtx,
        converter: &'a mut D3d11ColorConverter,
        encoder: &'a mut MfVideoEncoder,
        packetizer: &'a MediaPacketizer,
        codec: VideoCodec,
    }

    fn encode_and_send_frame(
        s: &mut EncodeSendCtx<'_>,
        frame: &capture::CapturedFrame<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
        force_refresh: bool,
        shards: &mut Vec<protocol::MediaDatagram>,
    ) -> bool {
        let Ok(nv12) = s.converter.convert(&frame.texture) else {
            return true;
        };
        let input = EncodeInput {
            capture_ts_us: frame.capture_ts_us,
            force_keyframe: force_refresh,
            texture: nv12,
        };
        let Ok(Some(encoded)) = s.encoder.encode(&input) else {
            return true;
        };
        let meta = VideoPacketMetadata {
            codec: s.codec,
            frame_id: encoded.frame_id,
            capture_ts_us: encoded.capture_ts_us,
            is_keyframe: encoded.is_keyframe,
            is_intra_refresh: encoded.is_intra_refresh,
        };
        send_encoded_shards(s.ctx, s.packetizer, meta, encoded.payload, shards)
    }

    fn init_encoder_pipeline(
        ctx: &CaptureCtx,
        capturer: DxgiCapturer,
        codec: VideoCodec,
    ) -> Result<(
        DxgiCapturer,
        D3d11ColorConverter,
        MfVideoEncoder,
        VideoCodec,
    )> {
        let info = capturer.output_info();
        let converter = D3d11ColorConverter::new(ctx.device.clone(), info.width, info.height, 3)?;
        let enc_cfg = EncoderConfig {
            codec,
            width: converter.output_width(),
            height: converter.output_height(),
            target_fps: ctx.options.target_fps,
            bitrate_kbps: ctx.options.bitrate_kbps,
            intra_refresh: true,
        };
        let (encoder, selected) = MfVideoEncoder::new_with_fallback(ctx.device.clone(), enc_cfg)?;
        Ok((capturer, converter, encoder, selected))
    }

    fn send_encoded_shards(
        ctx: &CaptureCtx,
        packetizer: &MediaPacketizer,
        meta: VideoPacketMetadata,
        payload: bytes::Bytes,
        shards: &mut Vec<protocol::MediaDatagram>,
    ) -> bool {
        if packetizer.packetize_video(meta, payload, shards).is_err() {
            return true;
        }
        for shard in shards.drain(..) {
            if ctx.media_tx.send_media(shard).is_err() {
                ctx.shutdown.store(true, Ordering::Release);
                return false;
            }
        }
        true
    }

    fn notify_geometry(ctx: &CaptureCtx, capturer: &DxgiCapturer) {
        let info = capturer.output_info();
        let (left, top) = capturer.desktop_origin();
        let _ = ctx.monitor_tx.send(ViewportRect {
            left,
            top,
            width: info.width,
            height: info.height,
        });
        let _ = ctx
            .control_tx
            .try_send_control(ControlMessage::DisplayConfig(output_to_display(info)));
    }

    fn send_cursor(
        ctx: &CaptureCtx,
        packetizer: &mut MediaPacketizer,
        cursor_seq: &mut u32,
        update: CursorUpdate,
    ) {
        if let Some(shape) = update.shape {
            let _ = ctx
                .control_tx
                .try_send_control(ControlMessage::CursorShape(shape));
        }
        let seq = *cursor_seq;
        *cursor_seq = cursor_seq.wrapping_add(1);
        if let Ok(dg) = packetizer.packetize_cursor(seq, monotonic_now_us(), update.position) {
            let _ = ctx.media_tx.send_media(dg);
        }
    }
}

/// Runs the host QUIC server until `stop` is triggered or `--once` finishes.
#[cfg(target_os = "windows")]
pub fn run_host(
    bind_addr: std::net::SocketAddr,
    options: crate::cli::HostOptions,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    runner::run(bind_addr, options, stop)
}
