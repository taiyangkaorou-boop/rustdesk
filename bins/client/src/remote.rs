//! M3 remote desktop client orchestrating QUIC transport, MF hardware decode, D3D11 render,
//! and UI input forwarding.

#[cfg(target_os = "windows")]
mod runner {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};
    use audio::{AudioPacket, AudioPlayer, WasapiAudioPlayer};
    use capture::{ComMtaGuard, MmcssGuard};
    use codec::{DecodedGpuTexture, DecoderConfig, EncodedFrame, MfVideoDecoder, VideoDecoder};
    use protocol::{
        ControlMessage, DisplayConfig, FeatureFlags, FrameTimings, InputEvent, KeyFrameRequest,
        LatestSlot, MediaPayloadType, PingMessage, PliReason, VideoCodec, monotonic_now_us,
    };
    use render::{
        ColorSpace, RenderConfig, RenderFrame, RenderWindowConfig, RenderWindowHandle,
        RenderWindowHooks, run_render_window_with_input,
    };
    use transport::{
        ClientHandshakeConfig, FrameReassembler, PacketTransport, QosTracker, QuicClientConfig,
        QuicControlSender, QuicTransport, TlsVerificationMode, decode_audio_datagram,
        decode_cursor_datagram, parse_fingerprint_hex, payload_type_to_codec,
    };
    use windows::Win32::Graphics::Direct3D11::ID3D11Device;

    use crate::cli::ClientOptions;
    use crate::d3d11_init::create_shared_d3d11_device;

    const PLI_DEBOUNCE: Duration = Duration::from_millis(200);
    const REASSEMBLE_TIMEOUT_US: u64 = 250_000;
    const INITIAL_REASSEMBLE_TIMEOUT_US: u64 = 500_000;
    const INITIAL_FRAME_PLI_INTERVAL: Duration = Duration::from_millis(1_000);

    struct MediaCtx {
        device: ID3D11Device,
        codec: VideoCodec,
        width: u32,
        height: u32,
        transport: QuicTransport,
        control_tx: QuicControlSender,
        audio_slot: Option<Arc<LatestSlot<AudioPacket>>>,
        render_slot: Arc<LatestSlot<RenderFrame<DecodedGpuTexture>>>,
        shutdown: Arc<AtomicBool>,
        window: RenderWindowHandle,
    }

    struct DecodeState {
        decoder: MfVideoDecoder,
        decoder_codec: VideoCodec,
        reassembler: FrameReassembler,
        qos_tracker: QosTracker,
        last_pli: Instant,
        last_good_frame_id: u32,
        received_any_video_dg: bool,
        reassembled_any: bool,
        decoded_any: bool,
    }

    fn resolve_client_codecs(preferred: VideoCodec) -> Vec<VideoCodec> {
        let probed = codec::probe_hardware_decoders();
        let mut available = if probed.is_empty() {
            vec![VideoCodec::Hevc, VideoCodec::H264]
        } else {
            probed
        };
        if let Some(pos) = available.iter().position(|c| *c == preferred) {
            available.swap(0, pos);
        }
        available
    }

    fn connect_and_handshake(
        addr: SocketAddr,
        options: &ClientOptions,
    ) -> Result<(QuicTransport, transport::NegotiatedSession)> {
        let tls_mode = resolve_tls_mode(options)?;
        let mut transport = QuicTransport::connect(QuicClientConfig {
            server_addr: addr,
            server_name: "localhost".to_owned(),
            tls_mode,
            connect_timeout: Duration::from_secs(5),
        })
        .context("failed to connect to remote host")?;

        let preferred = resolve_client_codecs(options.codec);
        let mut features = FeatureFlags::INTRA_REFRESH
            .union(FeatureFlags::CURSOR_SHAPE)
            .union(FeatureFlags::FEC)
            .union(FeatureFlags::MULTI_MONITOR);
        if options.audio_enabled {
            features = features.union(FeatureFlags::AUDIO_OPUS);
        }
        let hs_cfg = ClientHandshakeConfig {
            auth_token: options.token.clone(),
            preferred_codecs: preferred,
            features,
            display_hint: DisplayConfig {
                monitor_id: 0,
                width: 1920,
                height: 1080,
                dpi_x: 96,
                dpi_y: 96,
                refresh_hz: 60,
            },
        };
        let session = transport
            .perform_client_handshake(&hs_cfg, Duration::from_secs(5))
            .context("client handshake failed")?;
        let _ = transport
            .control_sender()
            .try_send_control(ControlMessage::KeyFrameRequest(KeyFrameRequest {
                reason: PliReason::Initial,
                last_good_frame_id: 0,
            }));
        Ok((transport, session))
    }

    pub(super) fn run(addr: SocketAddr, options: ClientOptions) -> Result<()> {
        let (transport, session) = connect_and_handshake(addr, &options)?;
        tracing::info!(
            codec = ?session.codec,
            width = session.display.width,
            height = session.display.height,
            features = ?session.features,
            "remote session negotiated"
        );
        let control_tx = transport.control_sender();
        let device = create_shared_d3d11_device()?;
        let render_slot = Arc::new(LatestSlot::<RenderFrame<DecodedGpuTexture>>::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let render_cfg = RenderWindowConfig {
            title: format!(
                "RustDesk-Next M5 Remote ({:?} {}x{})",
                session.codec, session.display.width, session.display.height
            ),
            render: RenderConfig {
                width: session.display.width,
                height: session.display.height,
                present_mode: options.present_mode,
                color_space: ColorSpace::Bt709Limited,
            },
            hide_local_cursor: true,
        };

        let media_handles = Arc::new(std::sync::Mutex::new(Vec::<thread::JoinHandle<()>>::new()));
        let handles_ref = Arc::clone(&media_handles);
        let input_tx = control_tx.clone();
        let slot_ref = Arc::clone(&render_slot);
        let shut_ref = Arc::clone(&shutdown);
        let dev_ref = device.clone();
        let audio_slot = if session.features.contains(FeatureFlags::AUDIO_OPUS) {
            Some(Arc::new(LatestSlot::<AudioPacket>::new()))
        } else {
            None
        };
        let audio_slot_ref = audio_slot.clone();
        let mut transport_slot = Some(transport);
        let sent_any_input = Arc::new(AtomicBool::new(false));

        let ui_res = run_render_window_with_input(
            device,
            render_cfg,
            Arc::clone(&render_slot),
            Arc::clone(&shutdown),
            RenderWindowHooks {
                on_ready: move |window| {
                    let Some(transport) = transport_slot.take() else {
                        return;
                    };
                    let ctx = MediaCtx {
                        device: dev_ref,
                        codec: session.codec,
                        width: session.display.width,
                        height: session.display.height,
                        transport,
                        control_tx: control_tx.clone(),
                        audio_slot: audio_slot_ref.clone(),
                        render_slot: slot_ref,
                        shutdown: Arc::clone(&shut_ref),
                        window,
                    };
                    spawn_client_workers(ctx, audio_slot_ref, shut_ref, handles_ref);
                },
                on_input: move |ev| {
                    forward_input_to_host(&input_tx, &sent_any_input, ev);
                },
            },
        );

        shutdown.store(true, Ordering::Release);
        render_slot.close();
        if let Some(slot) = audio_slot {
            slot.close();
        }
        if let Ok(mut list) = media_handles.lock() {
            for handle in list.drain(..) {
                let _ = handle.join();
            }
        }
        ui_res.context("remote render window loop failed")
    }

    fn forward_input_to_host(
        input_tx: &QuicControlSender,
        sent_any_input: &AtomicBool,
        ev: InputEvent,
    ) {
        match input_tx.try_send_control(ControlMessage::Input(ev)) {
            Ok(()) => {
                if !sent_any_input.swap(true, Ordering::AcqRel) {
                    tracing::info!(event = ?ev, "client forwarded first remote input event");
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, event = ?ev, "failed to enqueue remote input event");
            }
        }
    }

    fn spawn_client_workers(
        ctx: MediaCtx,
        audio_slot: Option<Arc<LatestSlot<AudioPacket>>>,
        shutdown: Arc<AtomicBool>,
        handles: Arc<std::sync::Mutex<Vec<thread::JoinHandle<()>>>>,
    ) {
        if let Some(slot) = audio_slot
            && let Ok(handle) = thread::Builder::new()
                .name("rdx-client-audio".to_owned())
                .spawn(move || run_audio_playback(slot, shutdown))
            && let Ok(mut list) = handles.lock()
        {
            list.push(handle);
        }
        if let Ok(handle) = thread::Builder::new()
            .name("rdx-client-media-ctrl".to_owned())
            .spawn(move || run_media_and_control(ctx))
            && let Ok(mut list) = handles.lock()
        {
            list.push(handle);
        }
    }

    fn resolve_tls_mode(options: &ClientOptions) -> Result<TlsVerificationMode> {
        if let Some(hex) = &options.cert_fingerprint {
            let fp = parse_fingerprint_hex(hex).context("invalid --cert-fingerprint")?;
            return Ok(TlsVerificationMode::PinnedFingerprint(fp));
        }
        if options.insecure {
            tracing::warn!("TLS certificate verification disabled (--insecure); LAN dev only");
            return Ok(TlsVerificationMode::InsecureSkipVerify);
        }
        bail!("refusing unverified TLS connection: pass --cert-fingerprint <hex> or --insecure")
    }

    fn run_media_and_control(mut ctx: MediaCtx) {
        let Ok(_com) = ComMtaGuard::new() else {
            ctx.shutdown.store(true, Ordering::Release);
            ctx.window.request_redraw();
            return;
        };
        let _mmcss = MmcssGuard::register();

        let decoder = match MfVideoDecoder::new(
            ctx.device.clone(),
            DecoderConfig {
                codec: ctx.codec,
                width: ctx.width,
                height: ctx.height,
            },
        ) {
            Ok(dec) => dec,
            Err(err) => {
                tracing::error!(error = %err, codec = ?ctx.codec, "failed to initialize remote hardware decoder");
                ctx.shutdown.store(true, Ordering::Release);
                ctx.window.request_redraw();
                return;
            }
        };

        let mut state = DecodeState {
            decoder,
            decoder_codec: ctx.codec,
            reassembler: FrameReassembler::default(),
            qos_tracker: QosTracker::default(),
            last_pli: Instant::now() - PLI_DEBOUNCE,
            last_good_frame_id: 0,
            received_any_video_dg: false,
            reassembled_any: false,
            decoded_any: false,
        };
        // Request a fresh IDR once the window and DXVA decoder are live.
        let _ = ctx
            .control_tx
            .try_send_control(ControlMessage::KeyFrameRequest(KeyFrameRequest {
                reason: PliReason::Initial,
                last_good_frame_id: 0,
            }));
        let mut last_ping = Instant::now();
        let mut ping_seq = 0u64;

        while !ctx.shutdown.load(Ordering::Acquire) {
            drain_control(&mut ctx, &mut state.qos_tracker);
            if let Some(qos) = state.qos_tracker.poll_feedback(monotonic_now_us()) {
                let _ = ctx
                    .control_tx
                    .try_send_control(ControlMessage::QosFeedback(qos));
            }
            if last_ping.elapsed() >= Duration::from_secs(2) {
                last_ping = Instant::now();
                ping_seq = ping_seq.wrapping_add(1);
                let _ = ctx
                    .control_tx
                    .try_send_control(ControlMessage::Ping(PingMessage {
                        seq: ping_seq,
                        sent_ts_us: monotonic_now_us(),
                    }));
            }
            process_next_datagram(&mut ctx, &mut state);
        }

        let _ = ctx
            .control_tx
            .try_send_control(ControlMessage::Input(InputEvent::ReleaseAllInputs));
        let _ = ctx.control_tx.try_send_control(ControlMessage::Disconnect);
        ctx.transport.flush_control(Duration::from_millis(100));
        ctx.transport.close();
        ctx.window.request_redraw();
    }

    fn process_next_datagram(ctx: &mut MediaCtx, state: &mut DecodeState) {
        let datagram = match ctx.transport.recv_media_timeout(Duration::from_millis(8)) {
            Ok(Some(dg)) => dg,
            Ok(None) => {
                let max_age = if state.decoded_any {
                    REASSEMBLE_TIMEOUT_US
                } else {
                    INITIAL_REASSEMBLE_TIMEOUT_US
                };
                if state.reassembler.evict_expired(monotonic_now_us(), max_age) {
                    tracing::debug!(
                        decoded_any = state.decoded_any,
                        "evicted expired incomplete remote video frame; requesting PLI"
                    );
                    send_pli(
                        &ctx.control_tx,
                        &mut state.last_pli,
                        PliReason::PacketLoss,
                        state.last_good_frame_id,
                    );
                } else if !state.decoded_any
                    && state.last_pli.elapsed() >= INITIAL_FRAME_PLI_INTERVAL
                {
                    tracing::info!(
                        received_video_dg = state.received_any_video_dg,
                        reassembled_frame = state.reassembled_any,
                        "awaiting first decoded remote frame; re-requesting IDR"
                    );
                    send_pli(
                        &ctx.control_tx,
                        &mut state.last_pli,
                        PliReason::Initial,
                        state.last_good_frame_id,
                    );
                }
                return;
            }
            Err(err) => {
                tracing::info!(error = %err, "remote media stream closed");
                ctx.shutdown.store(true, Ordering::Release);
                return;
            }
        };

        if datagram.header().payload_type == MediaPayloadType::CursorPosition {
            if let Ok(pos) = decode_cursor_datagram(&datagram) {
                ctx.window.update_cursor_position(pos);
            }
            return;
        }
        if datagram.header().payload_type == MediaPayloadType::AudioOpus {
            if let Some(slot) = &ctx.audio_slot
                && let Ok((capture_ts_us, payload)) = decode_audio_datagram(&datagram)
            {
                slot.push(AudioPacket {
                    capture_ts_us,
                    payload,
                });
            }
            return;
        }
        process_video_datagram(ctx, state, datagram);
    }

    fn run_audio_playback(slot: Arc<LatestSlot<AudioPacket>>, shutdown: Arc<AtomicBool>) {
        let Ok(_com) = ComMtaGuard::new() else {
            return;
        };
        let _mmcss = MmcssGuard::register();
        let Ok(mut player) = WasapiAudioPlayer::new() else {
            tracing::info!("WASAPI audio render unavailable; continuing muted");
            return;
        };
        while !shutdown.load(Ordering::Acquire) {
            let Some(packet) = slot.wait_take(Duration::from_millis(50)) else {
                continue;
            };
            if matches!(player.play(&packet), Err(audio::AudioError::DeviceLost)) {
                if let Ok(new_player) = WasapiAudioPlayer::new() {
                    player = new_player;
                } else {
                    break;
                }
            }
        }
    }

    fn process_video_datagram(
        ctx: &MediaCtx,
        state: &mut DecodeState,
        datagram: protocol::MediaDatagram,
    ) {
        let recv_ts_us = monotonic_now_us();
        let header = *datagram.header();
        let data_shards = header.data_shards;
        if !state.received_any_video_dg {
            state.received_any_video_dg = true;
            tracing::info!(
                frame_id = header.frame_id,
                payload_type = ?header.payload_type,
                data_shards = header.data_shards,
                parity_shards = header.parity_shards,
                payload_len = datagram.payload().len(),
                "received first remote video datagram"
            );
        }
        state.qos_tracker.on_datagram(
            datagram.capture_ts_us(),
            recv_ts_us,
            datagram.payload().len(),
        );
        let outcome = state.reassembler.push_datagram(datagram, recv_ts_us);
        if outcome.needs_pli {
            tracing::debug!(
                dropped_frames = outcome.dropped_frames,
                "reassembler requested PLI"
            );
            state.qos_tracker.on_frame_outcome(data_shards, 1, false);
            send_pli(
                &ctx.control_tx,
                &mut state.last_pli,
                PliReason::PacketLoss,
                state.last_good_frame_id,
            );
        }
        let Some(frame) = outcome.frame else {
            return;
        };
        state.qos_tracker.on_frame_outcome(
            data_shards,
            u16::from(outcome.fec_recovered),
            outcome.fec_recovered,
        );
        decode_and_present(ctx, state, frame, outcome.fec_recovered);
    }

    fn ensure_decoder_codec(
        ctx: &MediaCtx,
        state: &mut DecodeState,
        frame_codec: VideoCodec,
    ) -> bool {
        if frame_codec == state.decoder_codec {
            return true;
        }
        tracing::info!(
            previous = ?state.decoder_codec,
            incoming = ?frame_codec,
            "recreating remote hardware decoder for incoming codec"
        );
        match MfVideoDecoder::new(
            ctx.device.clone(),
            DecoderConfig {
                codec: frame_codec,
                width: ctx.width,
                height: ctx.height,
            },
        ) {
            Ok(new_dec) => {
                state.decoder = new_dec;
                state.decoder_codec = frame_codec;
                state.decoded_any = false;
                true
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    codec = ?frame_codec,
                    "failed to reinitialize remote hardware decoder"
                );
                false
            }
        }
    }

    fn decode_and_present(
        ctx: &MediaCtx,
        state: &mut DecodeState,
        frame: transport::ReassembledFrame,
        fec_recovered: bool,
    ) {
        let is_keyframe = frame.flags.is_keyframe();
        if !state.reassembled_any {
            state.reassembled_any = true;
            tracing::info!(
                frame_id = frame.frame_id,
                bytes = frame.payload.len(),
                keyframe = is_keyframe,
                fec_recovered,
                "reassembled first remote video frame"
            );
        }
        let frame_codec = payload_type_to_codec(frame.payload_type).unwrap_or(ctx.codec);
        if !ensure_decoder_codec(ctx, state, frame_codec) {
            return;
        }
        if is_keyframe && state.decoded_any {
            let _ = state.decoder.reset();
        }
        let encoded = EncodedFrame {
            codec: frame_codec,
            frame_id: frame.frame_id,
            capture_ts_us: frame.capture_ts_us,
            encode_done_ts_us: frame.recv_ts_us,
            is_keyframe,
            is_intra_refresh: frame.flags.is_intra_refresh(),
            payload: frame.payload,
        };
        match state.decoder.decode(&encoded) {
            Ok(Some(decoded)) => {
                submit_decoded_frame(ctx, state, &encoded, frame.recv_ts_us, decoded);
            }
            Ok(None) => {
                if !state.decoded_any {
                    tracing::debug!(
                        frame_id = encoded.frame_id,
                        keyframe = is_keyframe,
                        "decoder buffered initial frame without output; requesting IDR"
                    );
                    send_pli(
                        &ctx.control_tx,
                        &mut state.last_pli,
                        PliReason::Initial,
                        state.last_good_frame_id,
                    );
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "remote decode error; requesting PLI");
                let _ = state.decoder.reset();
                send_pli(
                    &ctx.control_tx,
                    &mut state.last_pli,
                    PliReason::DecodeError,
                    state.last_good_frame_id,
                );
            }
        }
    }

    fn submit_decoded_frame(
        ctx: &MediaCtx,
        state: &mut DecodeState,
        encoded: &EncodedFrame,
        recv_ts_us: u64,
        decoded: codec::DecodedFrame<DecodedGpuTexture>,
    ) {
        if !state.decoded_any {
            tracing::info!(
                frame_id = decoded.frame_id,
                codec = ?state.decoder_codec,
                "decoded first remote video frame"
            );
        }
        state.decoded_any = true;
        state.last_good_frame_id = decoded.frame_id;
        let decode_us = decoded
            .decode_done_ts_us
            .saturating_sub(recv_ts_us)
            .min(u64::from(u32::MAX)) as u32;
        state.qos_tracker.on_decode_time(decode_us);
        state.qos_tracker.on_frame_rendered(decoded.frame_id);
        let timings = FrameTimings {
            capture_ts_us: encoded.capture_ts_us,
            encode_done_ts_us: recv_ts_us,
            send_ts_us: recv_ts_us,
            recv_ts_us,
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

    fn drain_control(ctx: &mut MediaCtx, qos_tracker: &mut QosTracker) {
        while let Ok(Some(msg)) = ctx.transport.try_recv_control() {
            match msg {
                ControlMessage::CursorShape(shape) => ctx.window.update_cursor_shape(shape),
                ControlMessage::DisplayConfig(cfg) => {
                    if cfg.width > 0 && cfg.height > 0 {
                        ctx.width = cfg.width;
                        ctx.height = cfg.height;
                    }
                    ctx.window.set_remote_frame_size(cfg.width, cfg.height);
                }
                ControlMessage::Pong(pong) => {
                    let rtt_us = monotonic_now_us()
                        .saturating_sub(pong.echoed_sent_ts_us)
                        .min(u64::from(u32::MAX)) as u32;
                    qos_tracker.on_rtt_us(rtt_us);
                    tracing::trace!(seq = pong.seq, rtt_us, "control ping/pong RTT");
                }
                ControlMessage::Disconnect | ControlMessage::SessionError { .. } => {
                    ctx.shutdown.store(true, Ordering::Release);
                    ctx.window.request_redraw();
                    return;
                }
                _ => {}
            }
        }
    }

    fn send_pli(
        control_tx: &QuicControlSender,
        last_pli: &mut Instant,
        reason: PliReason,
        last_good_frame_id: u32,
    ) {
        if last_pli.elapsed() < PLI_DEBOUNCE {
            return;
        }
        *last_pli = Instant::now();
        let _ = control_tx.try_send_control(ControlMessage::KeyFrameRequest(KeyFrameRequest {
            reason,
            last_good_frame_id,
        }));
    }
}

/// Runs the M3 remote QUIC client session.
#[cfg(target_os = "windows")]
pub fn run_remote(
    addr: std::net::SocketAddr,
    options: crate::cli::ClientOptions,
) -> anyhow::Result<()> {
    runner::run(addr, options)
}
