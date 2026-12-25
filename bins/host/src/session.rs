//! Host QUIC session loop orchestrating DXGI capture, MF encoding, audio, ABR, FEC, and input.

#[cfg(target_os = "windows")]
mod runner {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, PoisonError, mpsc};
    use std::thread;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use audio::{AudioCapturer, OpusEncoderConfig, WasapiLoopbackCapturer};
    use capture::{
        CaptureError, CaptureEvent, ComMtaGuard, CursorUpdate, DxgiCapturer, DxgiCapturerConfig,
        MmcssGuard, OutputInfo, ScreenCapturer, enumerate_outputs,
    };
    use codec::{
        AbrConfig, AbrController, ColorConverter, D3d11ColorConverter, EncodeInput, EncoderConfig,
        MfVideoEncoder, RecoveryConfig, RecoveryController, VideoEncoder,
    };
    use input::{InputInjector, ViewportRect, Win32InputInjector};
    use protocol::{
        ControlMessage, DisplayConfig, FeatureFlags, MonitorInfo, PongMessage, VideoCodec,
        monotonic_now_us,
    };
    use transport::{
        FecPolicy, HostHandshakeConfig, MediaPacketizer, QuicControlSender, QuicMediaSender,
        QuicServerEndpoint, QuicTransport, VideoPacketMetadata,
    };
    use windows::Win32::Graphics::Direct3D11::ID3D11Device;

    use crate::cli::HostOptions;
    use crate::d3d11_init::create_shared_d3d11_device;
    use crate::service::desktop::attach_thread_to_active_input_desktop;

    type CaptureInitMeta = Result<(OutputInfo, (i32, i32))>;

    struct AdaptiveState {
        target_bitrate_kbps: AtomicU32,
        smoothed_loss_ppm: AtomicU32,
        fec_enabled: bool,
        recovery: Mutex<RecoveryController>,
        pending_monitor_switch: Mutex<Option<u32>>,
    }

    impl AdaptiveState {
        fn new(initial_bitrate_kbps: u32, fec_enabled: bool) -> Self {
            let mut recovery = RecoveryController::new(RecoveryConfig::default());
            recovery.force_immediate_idr();
            Self {
                target_bitrate_kbps: AtomicU32::new(initial_bitrate_kbps),
                smoothed_loss_ppm: AtomicU32::new(0),
                fec_enabled,
                recovery: Mutex::new(recovery),
                pending_monitor_switch: Mutex::new(None),
            }
        }
    }

    struct CaptureCtx {
        device: ID3D11Device,
        options: HostOptions,
        media_tx: QuicMediaSender,
        control_tx: QuicControlSender,
        adaptive: Arc<AdaptiveState>,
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
        adaptive: &'a AdaptiveState,
        abr: &'a mut AbrController,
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
        if let Some(stun) = options.stun_server
            && let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0")
            && let Ok(ext) = transport::discover_reflexive_addr(&sock, stun, Duration::from_secs(2))
        {
            tracing::info!(reflexive_addr = %ext, "STUN discovered reflexive address");
        }
        if let (Some(rdv), Some(peer_id)) = (options.rendezvous_server, options.peer_id.as_deref())
        {
            let _ = transport::rendezvous_register_host(
                rdv,
                peer_id,
                &[local_addr],
                server.cert_fingerprint(),
                Duration::from_secs(2),
            );
        }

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

    fn init_abr_controller(
        options: &HostOptions,
        adaptive: &AdaptiveState,
    ) -> Result<AbrController> {
        let min_bps = options.min_bitrate_kbps.min(options.max_bitrate_kbps);
        let max_bps = options.max_bitrate_kbps.max(min_bps);
        let init_bps = options.bitrate_kbps.clamp(min_bps, max_bps);
        adaptive
            .target_bitrate_kbps
            .store(init_bps, Ordering::Release);
        AbrController::new(AbrConfig {
            min_bitrate_kbps: min_bps,
            max_bitrate_kbps: max_bps,
            initial_bitrate_kbps: init_bps,
            ..AbrConfig::default()
        })
        .context("initialize AbrController")
    }

    fn build_host_features(options: &HostOptions) -> FeatureFlags {
        let mut features = FeatureFlags::INTRA_REFRESH
            .union(FeatureFlags::CURSOR_SHAPE)
            .union(FeatureFlags::MULTI_MONITOR);
        if options.fec_enabled {
            features = features.union(FeatureFlags::FEC);
        }
        if options.audio_enabled {
            features = features.union(FeatureFlags::AUDIO_OPUS);
        }
        features
    }

    fn send_monitor_list(device: &ID3D11Device, control_tx: &QuicControlSender) {
        let Ok(outputs) = enumerate_outputs(device) else {
            return;
        };
        let list: Vec<MonitorInfo> = outputs
            .into_iter()
            .map(|o| MonitorInfo {
                monitor_id: o.info.monitor_id,
                left: o.left,
                top: o.top,
                width: o.info.width,
                height: o.info.height,
                dpi_x: o.info.dpi_x,
                dpi_y: o.info.dpi_y,
                refresh_hz: o.info.refresh_hz,
                is_primary: o.is_primary,
                name: o.name,
            })
            .collect();
        let _ = control_tx.try_send_control(ControlMessage::MonitorList(list));
    }

    fn handle_session(
        mut conn: QuicTransport,
        options: &HostOptions,
        supported: &[VideoCodec],
        global_stop: Arc<AtomicBool>,
    ) -> Result<()> {
        let device = create_shared_d3d11_device()?;
        let session_stop = Arc::new(AtomicBool::new(false));
        let adaptive = Arc::new(AdaptiveState::new(
            options.bitrate_kbps,
            options.fec_enabled,
        ));
        let (meta_tx, meta_rx) = mpsc::channel::<CaptureInitMeta>();
        let (codec_tx, codec_rx) = mpsc::channel::<VideoCodec>();
        let (monitor_tx, monitor_rx) = mpsc::channel::<ViewportRect>();
        let control_tx = conn.control_sender();
        let cap_ctx = CaptureCtx {
            device: device.clone(),
            options: options.clone(),
            media_tx: conn.media_sender(),
            control_tx: control_tx.clone(),
            adaptive: Arc::clone(&adaptive),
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
            features: build_host_features(options),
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
            width = negotiated.display.width,
            height = negotiated.display.height,
            features = ?negotiated.features,
            "host negotiated remote session"
        );
        let mut abr = init_abr_controller(options, &adaptive)?;
        send_monitor_list(&device, &control_tx);
        let _ = codec_tx.send(negotiated.codec);

        let audio_thread = spawn_audio_if_enabled(&conn, negotiated.features, &session_stop);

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
            adaptive: &adaptive,
            abr: &mut abr,
            session_stop: &session_stop,
            global_stop: &global_stop,
        });

        let _ = injector.release_all();
        session_stop.store(true, Ordering::Release);
        conn.close();
        let _ = cap_thread.join();
        if let Some(handle) = audio_thread {
            let _ = handle.join();
        }
        Ok(())
    }

    fn spawn_audio_if_enabled(
        conn: &QuicTransport,
        features: FeatureFlags,
        session_stop: &Arc<AtomicBool>,
    ) -> Option<thread::JoinHandle<()>> {
        if !features.contains(FeatureFlags::AUDIO_OPUS) {
            return None;
        }
        let media_tx = conn.media_sender();
        let shut_ref = Arc::clone(session_stop);
        thread::Builder::new()
            .name("rdx-host-audio".to_owned())
            .spawn(move || run_audio_capture(media_tx, shut_ref))
            .ok()
    }

    fn apply_pending_monitor_switch(
        ctx: &CaptureCtx,
        capturer: &mut DxgiCapturer,
        converter: &mut D3d11ColorConverter,
        encoder: &mut MfVideoEncoder,
        active_codec: VideoCodec,
    ) {
        let Some(target_idx) = ctx
            .adaptive
            .pending_monitor_switch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        if capturer.switch_output(target_idx).is_err() {
            return;
        }
        let info = capturer.output_info();
        if let Ok((new_conv, new_enc, _)) = init_encoder_parts(ctx, info, active_codec) {
            *converter = new_conv;
            *encoder = new_enc;
        }
        notify_geometry(ctx, capturer);
        ctx.adaptive
            .recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .force_immediate_idr();
    }

    fn handle_host_input_event(
        injector: &mut Win32InputInjector,
        ev: protocol::InputEvent,
        injected_any: &mut bool,
        last_warn: &mut Option<std::time::Instant>,
    ) {
        let res = match injector.inject(ev) {
            Ok(()) => Ok(()),
            Err(_) => {
                let _ = attach_thread_to_active_input_desktop();
                injector.inject(ev)
            }
        };
        match res {
            Ok(()) => {
                if !*injected_any {
                    *injected_any = true;
                    tracing::info!(event = ?ev, "host injected first remote input event");
                }
            }
            Err(err) => {
                if last_warn.is_none_or(|t| t.elapsed() >= Duration::from_secs(3)) {
                    *last_warn = Some(std::time::Instant::now());
                    tracing::warn!(
                        error = %err,
                        event = ?ev,
                        "host SendInput failed (if remote foreground window is elevated/Admin, run host as Administrator or Windows Service)"
                    );
                }
            }
        }
    }

    fn run_control_loop(ctx: ControlLoopCtx<'_>) {
        let _ = attach_thread_to_active_input_desktop();
        let mut injected_any_input = false;
        let mut last_inject_warn: Option<std::time::Instant> = None;
        while !ctx.session_stop.load(Ordering::Acquire) && !ctx.global_stop.load(Ordering::Acquire)
        {
            while let Ok(rect) = ctx.monitor_rx.try_recv() {
                let _ = ctx.injector.set_monitor(rect);
            }
            match ctx.conn.recv_control_timeout(Duration::from_millis(50)) {
                Ok(Some(ControlMessage::Input(ev))) => {
                    handle_host_input_event(
                        ctx.injector,
                        ev,
                        &mut injected_any_input,
                        &mut last_inject_warn,
                    );
                }
                Ok(Some(ControlMessage::KeyFrameRequest(req))) => {
                    let mut guard = ctx
                        .adaptive
                        .recovery
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = guard.on_pli_request(req, monotonic_now_us());
                }
                Ok(Some(ControlMessage::QosFeedback(qos))) => {
                    let decision = ctx.abr.on_feedback(&qos, monotonic_now_us());
                    ctx.adaptive
                        .smoothed_loss_ppm
                        .store(decision.smoothed_loss_ppm, Ordering::Release);
                    if decision.bitrate_changed {
                        ctx.adaptive
                            .target_bitrate_kbps
                            .store(decision.target_bitrate_kbps, Ordering::Release);
                    }
                }
                Ok(Some(ControlMessage::SelectMonitor { monitor_id })) => {
                    let mut slot = ctx
                        .adaptive
                        .pending_monitor_switch
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *slot = Some(monitor_id);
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

    fn run_audio_capture(media_tx: QuicMediaSender, shutdown: Arc<AtomicBool>) {
        let Ok(_com) = ComMtaGuard::new() else {
            return;
        };
        let _mmcss = MmcssGuard::register();
        let Ok(mut capturer) = WasapiLoopbackCapturer::new(OpusEncoderConfig::default()) else {
            tracing::info!("WASAPI loopback unavailable; continuing without host audio");
            return;
        };
        let packetizer = MediaPacketizer::new(media_tx.max_datagram_payload());
        let mut seq = 0u32;
        while !shutdown.load(Ordering::Acquire) {
            match capturer.try_capture() {
                Ok(Some(packet)) => {
                    seq = seq.wrapping_add(1);
                    if let Ok(dg) =
                        packetizer.packetize_audio(seq, packet.capture_ts_us, packet.payload)
                        && media_tx.send_media(dg).is_err()
                    {
                        break;
                    }
                }
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(audio::AudioError::DeviceLost) => {
                    if let Ok(new_cap) = WasapiLoopbackCapturer::new(OpusEncoderConfig::default()) {
                        capturer = new_cap;
                    } else {
                        break;
                    }
                }
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn bootstrap_capture(ctx: &CaptureCtx) -> Option<(DxgiCapturer, VideoCodec)> {
        let _ = attach_thread_to_active_input_desktop();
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
                return None;
            }
        };
        let info = capturer.output_info();
        let origin = capturer.desktop_origin();
        if ctx.meta_tx.send(Ok((info, origin))).is_err() {
            return None;
        }
        let requested_codec = ctx.codec_rx.recv().ok()?;
        Some((capturer, requested_codec))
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
        let Some((mut capturer, requested_codec)) = bootstrap_capture(&ctx) else {
            return;
        };
        let (mut converter, mut encoder, active_codec) =
            match init_encoder_parts(&ctx, capturer.output_info(), requested_codec) {
                Ok(parts) => parts,
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        codec = ?requested_codec,
                        "host encoder initialization failed"
                    );
                    ctx.shutdown.store(true, Ordering::Release);
                    return;
                }
            };
        let mut packetizer = MediaPacketizer::new(ctx.media_tx.max_datagram_payload());
        let fec_policy = FecPolicy {
            enabled: ctx.adaptive.fec_enabled,
            min_keyframe_parity: 4,
            ..FecPolicy::default()
        };
        let mut cursor_packetizer = MediaPacketizer::new(ctx.media_tx.max_datagram_payload());
        let mut active_bitrate = ctx.adaptive.target_bitrate_kbps.load(Ordering::Acquire);
        let mut shards = Vec::with_capacity(64);
        let mut cursor_seq = 0u32;
        let mut sent_any_frame = false;
        let timeout_ms = (1_000 / ctx.options.target_fps.max(1)).max(8);

        while !ctx.shutdown.load(Ordering::Acquire) {
            apply_pending_monitor_switch(
                &ctx,
                &mut capturer,
                &mut converter,
                &mut encoder,
                active_codec,
            );
            sync_bitrate(&ctx.adaptive, &mut encoder, &mut active_bitrate);
            let force_refresh = ctx
                .adaptive
                .recovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take_force_idr(monotonic_now_us());
            let mut send_ctx = EncodeSendCtx {
                ctx: &ctx,
                converter: &mut converter,
                encoder: &mut encoder,
                packetizer: &mut packetizer,
                fec_policy: &fec_policy,
                codec: active_codec,
                sent_any_frame: &mut sent_any_frame,
            };
            let keep_going = process_host_capture_step(
                &mut send_ctx,
                &mut capturer,
                &mut cursor_packetizer,
                &mut cursor_seq,
                &mut shards,
                timeout_ms,
                force_refresh,
            );
            if !keep_going {
                break;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process_host_capture_step(
        send_ctx: &mut EncodeSendCtx<'_>,
        capturer: &mut DxgiCapturer,
        cursor_packetizer: &mut MediaPacketizer,
        cursor_seq: &mut u32,
        shards: &mut Vec<protocol::MediaDatagram>,
        timeout_ms: u32,
        force_refresh: bool,
    ) -> bool {
        let ctx = send_ctx.ctx;
        match capturer.capture_next_frame(timeout_ms, force_refresh) {
            Ok(CaptureEvent::Frame { frame, cursor }) => {
                if let Some(update) = cursor {
                    send_cursor(ctx, cursor_packetizer, cursor_seq, update);
                }
                !matches!(
                    encode_and_send_frame(send_ctx, &frame, force_refresh, shards),
                    SendOutcome::Disconnected
                )
            }
            Ok(CaptureEvent::CursorOnly(update)) => {
                send_cursor(ctx, cursor_packetizer, cursor_seq, update);
                if force_refresh {
                    relatch_idr(&ctx.adaptive);
                }
                true
            }
            Ok(CaptureEvent::NoChange | CaptureEvent::Timeout) => {
                if force_refresh {
                    relatch_idr(&ctx.adaptive);
                }
                true
            }
            Err(CaptureError::AccessLost) => {
                handle_access_lost(ctx, capturer);
                true
            }
            Err(err) => {
                tracing::error!(error = %err, "fatal host capture error");
                ctx.shutdown.store(true, Ordering::Release);
                false
            }
        }
    }

    fn handle_access_lost(ctx: &CaptureCtx, capturer: &mut DxgiCapturer) {
        let _ = attach_thread_to_active_input_desktop();
        if capturer.recreate().is_ok() {
            notify_geometry(ctx, capturer);
            ctx.adaptive
                .recovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .force_immediate_idr();
        }
    }

    fn sync_bitrate(
        adaptive: &AdaptiveState,
        encoder: &mut MfVideoEncoder,
        active_bitrate: &mut u32,
    ) {
        let desired = adaptive.target_bitrate_kbps.load(Ordering::Acquire);
        if desired != *active_bitrate && encoder.update_bitrate(desired).is_ok() {
            *active_bitrate = desired;
        }
    }

    struct EncodeSendCtx<'a> {
        ctx: &'a CaptureCtx,
        converter: &'a mut D3d11ColorConverter,
        encoder: &'a mut MfVideoEncoder,
        packetizer: &'a mut MediaPacketizer,
        fec_policy: &'a FecPolicy,
        codec: VideoCodec,
        sent_any_frame: &'a mut bool,
    }

    enum SendOutcome {
        SentFrame,
        NoFrameYet,
        Disconnected,
    }

    fn relatch_idr(adaptive: &AdaptiveState) {
        adaptive
            .recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .force_immediate_idr();
    }

    fn encode_and_send_frame(
        s: &mut EncodeSendCtx<'_>,
        frame: &capture::CapturedFrame<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
        force_refresh: bool,
        shards: &mut Vec<protocol::MediaDatagram>,
    ) -> SendOutcome {
        s.packetizer
            .set_max_payload(s.ctx.media_tx.max_datagram_payload());
        let nv12 = match s.converter.convert(&frame.texture) {
            Ok(tex) => tex,
            Err(err) => {
                tracing::warn!(error = %err, "host color conversion failed");
                if force_refresh {
                    relatch_idr(&s.ctx.adaptive);
                }
                return SendOutcome::NoFrameYet;
            }
        };
        let input = EncodeInput {
            capture_ts_us: frame.capture_ts_us,
            force_keyframe: force_refresh,
            texture: nv12,
        };
        let encoded = match s.encoder.encode(&input) {
            Ok(Some(enc)) => enc,
            Ok(None) => {
                if force_refresh {
                    relatch_idr(&s.ctx.adaptive);
                }
                return SendOutcome::NoFrameYet;
            }
            Err(err) => {
                tracing::warn!(error = %err, "host encode failed");
                if force_refresh {
                    relatch_idr(&s.ctx.adaptive);
                }
                return SendOutcome::NoFrameYet;
            }
        };
        let max_payload = s.packetizer.max_payload().max(1);
        let est_data_shards = encoded.payload.len().div_ceil(max_payload).min(255) as u16;
        let loss_ppm = s.ctx.adaptive.smoothed_loss_ppm.load(Ordering::Acquire);
        let parity_shards =
            s.fec_policy
                .compute_parity_shards(est_data_shards, encoded.is_keyframe, loss_ppm);
        let meta = VideoPacketMetadata {
            codec: s.codec,
            frame_id: encoded.frame_id,
            capture_ts_us: encoded.capture_ts_us,
            is_keyframe: encoded.is_keyframe,
            is_intra_refresh: encoded.is_intra_refresh,
        };
        if send_encoded_shards(s, meta, encoded.payload, parity_shards, shards) {
            SendOutcome::SentFrame
        } else {
            SendOutcome::Disconnected
        }
    }

    fn init_encoder_parts(
        ctx: &CaptureCtx,
        info: OutputInfo,
        codec: VideoCodec,
    ) -> Result<(D3d11ColorConverter, MfVideoEncoder, VideoCodec)> {
        let converter = D3d11ColorConverter::new(ctx.device.clone(), info.width, info.height, 3)?;
        let enc_cfg = EncoderConfig {
            codec,
            width: converter.output_width(),
            height: converter.output_height(),
            target_fps: ctx.options.target_fps,
            bitrate_kbps: ctx.adaptive.target_bitrate_kbps.load(Ordering::Acquire),
            intra_refresh: true,
        };
        let (encoder, selected) = MfVideoEncoder::new_with_fallback(ctx.device.clone(), enc_cfg)?;
        Ok((converter, encoder, selected))
    }

    fn send_encoded_shards(
        s: &mut EncodeSendCtx<'_>,
        meta: VideoPacketMetadata,
        payload: bytes::Bytes,
        parity_shards: u16,
        shards: &mut Vec<protocol::MediaDatagram>,
    ) -> bool {
        let payload_len = payload.len();
        if let Err(err) =
            s.packetizer
                .packetize_video_with_fec(meta, payload, parity_shards, shards)
        {
            tracing::warn!(
                error = %err,
                frame_id = meta.frame_id,
                payload_len,
                "failed to packetize video frame"
            );
            return true;
        }
        let shard_count = shards.len();
        for shard in shards.drain(..) {
            match s.ctx.media_tx.send_media(shard) {
                Ok(()) => {}
                Err(transport::TransportError::DatagramTooLarge { size, max }) => {
                    tracing::warn!(
                        size,
                        max,
                        frame_id = meta.frame_id,
                        "media datagram exceeded active QUIC MTU; dropping frame"
                    );
                    return true;
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        frame_id = meta.frame_id,
                        "host media send failed; ending session"
                    );
                    s.ctx.shutdown.store(true, Ordering::Release);
                    return false;
                }
            }
        }
        if !*s.sent_any_frame {
            *s.sent_any_frame = true;
            tracing::info!(
                frame_id = meta.frame_id,
                codec = ?meta.codec,
                bytes = payload_len,
                shards = shard_count,
                parity_shards,
                keyframe = meta.is_keyframe,
                max_payload = s.packetizer.max_payload(),
                "host transmitted first video frame"
            );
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
