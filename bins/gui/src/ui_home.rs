//! Home tab with RustDesk/ToDesk-style dual Host & Remote Connect cards.

use eframe::egui::{self, RichText};
use gui::process_mgr::HostRuntimeState;
use gui::profiles::{CodecChoice, generate_access_token};

use crate::app::RemoteDesktopApp;
use crate::theme;

/// Renders the primary remote control dashboard.
pub fn render_home_tab(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    ui.label(RichText::new("远程控制").size(22.0).strong());
    ui.label(
        RichText::new("在局域网或公网下共享本机桌面，或输入对方地址与邀请码发起零拷贝远控。")
            .color(theme::TEXT_MUTED)
            .size(13.0),
    );
    ui.add_space(12.0);

    ui.columns(2, |cols| {
        render_host_card(app, &mut cols[0]);
        render_connect_card(app, &mut cols[1]);
    });

    ui.add_space(16.0);
    render_active_sessions_card(app, ui);
}

fn render_host_card(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    let state = app.process_mgr.host_state_snapshot();
    let local_endpoint = format!("{}:{}", app.local_ip, app.config.host.bind_port);

    theme::card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("本机桌面 · 被控端").size(16.5).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (color, text) = match &state {
                    HostRuntimeState::Listening { .. } => (theme::ACCENT_GREEN, "运行中"),
                    HostRuntimeState::Starting => (theme::ACCENT_AMBER, "启动中"),
                    HostRuntimeState::Failed(_) => (theme::ACCENT_RED, "异常"),
                    HostRuntimeState::Stopped => (theme::TEXT_MUTED, "未启动"),
                };
                theme::status_pill(ui, color, text);
            });
        });
        ui.add_space(10.0);

        theme::field_label(ui, "本机地址（发给对方即可连接）");
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(&local_endpoint)
                    .monospace()
                    .size(18.0)
                    .strong(),
            );
            if ui.button("复制").clicked() {
                app.copy_text(ui.ctx(), local_endpoint.clone(), "本机地址");
            }
        });
        ui.add_space(8.0);

        render_host_token_row(app, ui);
        ui.add_space(8.0);

        render_host_fingerprint_row(app, ui, &state);
        ui.add_space(10.0);

        let is_listening = matches!(state, HostRuntimeState::Listening { .. });
        ui.horizontal(|ui| {
            let invite_w = if is_listening {
                (ui.available_width() - 8.0) * 0.52
            } else {
                ui.available_width()
            };
            let invite_btn =
                egui::Button::new("复制一键邀请码 (rdx://)").min_size(egui::vec2(invite_w, 34.0));
            if ui.add(invite_btn).clicked() {
                let uri = app.build_host_invite().format();
                app.copy_text(ui.ctx(), uri, "一键邀请码");
            }
            if is_listening {
                let fill_btn = egui::Button::new("填入右侧本机自测")
                    .min_size(egui::vec2(ui.available_width(), 34.0));
                if ui.add(fill_btn).clicked() {
                    app.fill_local_self_test();
                }
            }
        });
        ui.add_space(8.0);

        let is_running = app.process_mgr.is_host_running();
        let (btn_label, btn_color) = if is_running {
            ("停止被控端", theme::ACCENT_RED)
        } else {
            ("启动被控端", theme::ACCENT_GREEN)
        };
        if ui
            .add_sized(
                [ui.available_width(), 38.0],
                theme::accent_button(btn_label, btn_color, 38.0),
            )
            .clicked()
        {
            app.toggle_host();
        }
        ui.add_space(8.0);
        render_host_advanced_options(app, ui);
    });
}

fn render_host_token_row(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    let is_running = app.process_mgr.is_host_running();
    theme::field_label(
        ui,
        if is_running {
            "访问密码（运行中已锁定，点刷新会重启生效）"
        } else {
            "访问密码"
        },
    );
    ui.horizontal(|ui| {
        let edit = egui::TextEdit::singleline(&mut app.config.host.token)
            .password(!app.show_host_token)
            .desired_width(140.0);
        ui.add_enabled(!is_running, edit);
        if ui
            .button(if app.show_host_token {
                "隐藏"
            } else {
                "显示"
            })
            .clicked()
        {
            app.show_host_token = !app.show_host_token;
        }
        if ui.button("刷新").clicked() {
            app.config.host.token = generate_access_token();
            app.save_config();
            if is_running {
                app.restart_host();
            }
        }
        if ui.button("复制").clicked() {
            let token = app
                .process_mgr
                .active_host_token()
                .unwrap_or(&app.config.host.token)
                .to_owned();
            app.copy_text(ui.ctx(), token, "访问密码");
        }
    });
}

fn render_host_fingerprint_row(
    app: &mut RemoteDesktopApp,
    ui: &mut egui::Ui,
    state: &HostRuntimeState,
) {
    theme::field_label(ui, "TLS SHA-256 指纹");
    match state {
        HostRuntimeState::Listening {
            cert_fingerprint,
            reflexive_addr,
            ..
        } => {
            let short = if cert_fingerprint.len() > 20 {
                format!(
                    "{}…{}",
                    &cert_fingerprint[..10],
                    &cert_fingerprint[cert_fingerprint.len() - 8..]
                )
            } else {
                cert_fingerprint.clone()
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(short).monospace().color(theme::ACCENT_GREEN));
                if ui.button("复制指纹").clicked() {
                    app.copy_text(ui.ctx(), cert_fingerprint.clone(), "TLS 指纹");
                }
            });
            if let Some(ext) = reflexive_addr {
                ui.label(
                    RichText::new(format!("STUN 公网地址: {ext}"))
                        .size(12.0)
                        .color(theme::TEXT_MUTED),
                );
            }
        }
        HostRuntimeState::Failed(msg) => {
            ui.label(RichText::new(msg).size(12.0).color(theme::ACCENT_RED));
        }
        _ => {
            ui.label(
                RichText::new("启动被控端后自动生成自签名证书指纹")
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
            );
        }
    }
}

fn render_host_advanced_options(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    egui::CollapsingHeader::new("编码与采集参数")
        .default_open(false)
        .show(ui, |ui| {
            let h = &mut app.config.host;
            ui.horizontal(|ui| {
                ui.label("监听端口:");
                ui.add(egui::DragValue::new(&mut h.bind_port).range(1024..=65535));
                ui.label("显示器:");
                ui.add(egui::DragValue::new(&mut h.output_index).range(0..=7));
            });
            ui.horizontal(|ui| {
                ui.label("编码器:");
                codec_combo(ui, "host_codec", &mut h.codec);
                ui.label("FPS:");
                ui.add(egui::DragValue::new(&mut h.target_fps).range(15..=240));
            });
            ui.horizontal(|ui| {
                ui.label("码率(kbps):");
                ui.add(egui::DragValue::new(&mut h.bitrate_kbps).range(500..=50_000));
            });
            ui.horizontal(|ui| {
                ui.label("ABR 范围:");
                ui.add(egui::DragValue::new(&mut h.min_bitrate_kbps).range(200..=20_000));
                ui.label("–");
                ui.add(egui::DragValue::new(&mut h.max_bitrate_kbps).range(500..=60_000));
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut h.fec_enabled, "FEC 抗丢包");
                ui.checkbox(&mut h.audio_enabled, "WASAPI+Opus 音频");
            });
        });
}

fn render_connect_card(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    theme::card_frame().show(ui, |ui| {
        ui.label(RichText::new("控制远程设备 · 主控端").size(16.5).strong());
        ui.add_space(10.0);

        theme::field_label(ui, "远程地址或邀请码（支持 ip:port 或 rdx://…）");
        ui.horizontal(|ui| {
            let input = egui::TextEdit::singleline(&mut app.form.smart_input)
                .hint_text("192.168.1.20:9443 或 rdx://...")
                .desired_width(ui.available_width() - 86.0);
            ui.add(input);
            if ui.button("解析邀请").clicked() {
                let _ = app.parse_invite_into_form();
            }
        });
        ui.add_space(8.0);

        theme::field_label(ui, "访问密码");
        ui.horizontal(|ui| {
            let edit = egui::TextEdit::singleline(&mut app.form.token)
                .password(!app.form.show_token)
                .hint_text("输入被控端访问密码")
                .desired_width(ui.available_width() - 62.0);
            ui.add(edit);
            if ui
                .button(if app.form.show_token {
                    "隐藏"
                } else {
                    "显示"
                })
                .clicked()
            {
                app.form.show_token = !app.form.show_token;
            }
        });
        ui.add_space(8.0);

        theme::field_label(ui, "TLS SHA-256 指纹（局域网测试可勾选免校验）");
        ui.add(
            egui::TextEdit::singleline(&mut app.form.cert_fingerprint)
                .hint_text("64 位十六进制指纹")
                .desired_width(ui.available_width()),
        );
        ui.checkbox(&mut app.form.insecure, "局域网免校验 (--insecure)");
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.label("编码器:");
            codec_combo(ui, "client_codec", &mut app.form.codec);
            ui.checkbox(&mut app.form.audio_enabled, "音频");
            ui.checkbox(&mut app.form.vsync, "VSync");
        });
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut app.form.alias_name)
                    .hint_text("设备备注名（可选）")
                    .desired_width(140.0),
            );
            ui.checkbox(&mut app.form.remember_token, "记住密码");
            if ui.button("保存设备").clicked() {
                app.save_current_form_device();
            }
        });
        ui.add_space(12.0);

        if ui
            .add_sized(
                [ui.available_width(), 38.0],
                theme::accent_button("立即连接", theme::ACCENT_BLUE, 38.0),
            )
            .clicked()
        {
            app.connect_from_form();
        }
        ui.add_space(8.0);
        let loopback_btn =
            egui::Button::new("本机 GPU 环回自测").min_size(egui::vec2(ui.available_width(), 34.0));
        if ui.add(loopback_btn).clicked() {
            app.launch_loopback();
        }
    });
}

fn render_active_sessions_card(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    let sessions = app.process_mgr.active_clients();
    theme::card_frame().show(ui, |ui| {
        ui.label(RichText::new("当前远程会话").size(15.5).strong());
        ui.add_space(6.0);
        if sessions.is_empty() {
            ui.label(
                RichText::new(
                    "暂无活跃的远程控制窗口。发起连接或运行本机 GPU 环回自测后将在此显示。",
                )
                .color(theme::TEXT_MUTED)
                .size(13.0),
            );
            return;
        }
        let mut disconnect_id = None;
        for session in sessions {
            ui.horizontal(|ui| {
                theme::status_pill(
                    ui,
                    if session.is_loopback {
                        theme::ACCENT_AMBER
                    } else {
                        theme::ACCENT_GREEN
                    },
                    &format!("#{}", session.session_id),
                );
                ui.label(RichText::new(&session.label).strong());
                ui.label(
                    RichText::new(format!(
                        "{}  |  {}  |  PID {}",
                        session.target,
                        session.codec.display_label(),
                        session.pid
                    ))
                    .color(theme::TEXT_MUTED)
                    .size(12.5),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("断开").clicked() {
                        disconnect_id = Some(session.session_id);
                    }
                });
            });
            ui.separator();
        }
        if let Some(id) = disconnect_id {
            app.process_mgr.disconnect_client(id);
        }
    });
}

fn codec_combo(ui: &mut egui::Ui, id_salt: &str, value: &mut CodecChoice) {
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(value.display_label())
        .show_ui(ui, |ui| {
            for choice in [CodecChoice::Hevc, CodecChoice::H264, CodecChoice::Av1] {
                ui.selectable_value(value, choice, choice.display_label());
            }
        });
}
