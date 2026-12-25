//! Secondary tabs: Saved Devices, Network & Windows Service, and Live Logs.

use eframe::egui::{self, RichText};
use gui::log_parser::{LogLevel, LogSource};
use gui::process_mgr::HostRuntimeState;

use crate::app::{LogFilter, RemoteDesktopApp};
use crate::theme;

/// Renders the saved remote devices address book tab.
pub fn render_devices_tab(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("设备列表").size(22.0).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut app.device_search)
                    .hint_text("搜索备注名或地址…")
                    .desired_width(220.0),
            );
        });
    });
    ui.add_space(12.0);

    let query = app.device_search.trim().to_ascii_lowercase();
    let filtered: Vec<_> = app
        .config
        .devices
        .iter()
        .filter(|d| {
            query.is_empty()
                || d.name.to_ascii_lowercase().contains(&query)
                || d.address.to_ascii_lowercase().contains(&query)
        })
        .cloned()
        .collect();

    if filtered.is_empty() {
        theme::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("暂无匹配的已保存设备。可在“远程控制”页填写地址后点击“保存设备”。")
                    .color(theme::TEXT_MUTED),
            );
        });
        return;
    }

    let mut connect_target = None;
    let mut fill_target = None;
    let mut delete_id = None;

    for dev in &filtered {
        match render_device_card(ui, dev) {
            DeviceAction::Connect => connect_target = Some(dev.clone()),
            DeviceAction::Fill => fill_target = Some(dev.clone()),
            DeviceAction::Delete => delete_id = Some(dev.id.clone()),
            DeviceAction::None => {}
        }
        ui.add_space(8.0);
    }

    if let Some(dev) = connect_target {
        app.connect_device(&dev);
    }
    if let Some(mut dev) = fill_target {
        dev.token.clear();
        app.connect_device(&dev);
    }
    if let Some(id) = delete_id {
        app.config.remove_device(&id);
        app.save_config();
        app.show_toast("已删除设备", false);
    }
}

enum DeviceAction {
    None,
    Connect,
    Fill,
    Delete,
}

fn render_device_card(ui: &mut egui::Ui, dev: &gui::profiles::DeviceProfile) -> DeviceAction {
    let mut action = DeviceAction::None;
    theme::card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(&dev.name).size(16.0).strong());
                ui.label(
                    RichText::new(&dev.address)
                        .monospace()
                        .color(theme::TEXT_MUTED),
                );
                ui.horizontal(|ui| {
                    theme::status_pill(ui, theme::ACCENT_BLUE, dev.codec.display_label());
                    theme::status_pill(
                        ui,
                        if dev.insecure {
                            theme::ACCENT_AMBER
                        } else {
                            theme::ACCENT_GREEN
                        },
                        if dev.insecure {
                            "免校验"
                        } else {
                            "指纹校验"
                        },
                    );
                    theme::status_pill(
                        ui,
                        theme::TEXT_MUTED,
                        if dev.audio_enabled {
                            "音频开"
                        } else {
                            "静音"
                        },
                    );
                });
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("删除").clicked() {
                    action = DeviceAction::Delete;
                }
                if ui.button("填入表单").clicked() {
                    action = DeviceAction::Fill;
                }
                if ui
                    .add(theme::accent_button("连接", theme::ACCENT_BLUE, 30.0))
                    .clicked()
                {
                    action = DeviceAction::Connect;
                }
            });
        });
    });
    action
}

/// Renders the NAT traversal, relay, and Windows Session 0 service tab.
pub fn render_network_tab(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    ui.label(RichText::new("网络与服务").size(22.0).strong());
    ui.add_space(12.0);
    render_nat_settings_card(app, ui);
    ui.add_space(12.0);
    render_service_card(app, ui);
    ui.add_space(12.0);
    theme::card_frame().show(ui, |ui| {
        ui.label(RichText::new("架构特性摘要").size(16.0).strong());
        ui.add_space(6.0);
        for bullet in [
            "• 显存零拷贝管线：DXGI Desktop Duplication → Media Foundation 硬编硬解 → D3D11 Flip-Model 渲染",
            "• 低延迟网络传输：QUIC Datagrams 媒体面与可靠有序 Stream 控制面分离",
            "• 弱网抗性：Cauchy Reed-Solomon FEC、动态 ABR 码率控制与 PLI 恢复",
            "• 音频与光标：WASAPI Loopback + 纯 Rust Opus 音频传输，独立光标形状缓存与 GPU 合成",
            "• GUI 包装层隔离：仅通过子进程编排 host.exe / client.exe，不介入逐帧热路径",
        ] {
            ui.label(RichText::new(bullet).color(theme::TEXT_MUTED).size(13.0));
        }
    });
}

fn render_nat_settings_card(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    theme::card_frame().show(ui, |ui| {
        ui.label(
            RichText::new("NAT 穿透与中继配置（可选）")
                .size(16.0)
                .strong(),
        );
        ui.add_space(8.0);
        let net = &mut app.config.network;
        for (label, value, hint) in [
            (
                "STUN 服务器:     ",
                &mut net.stun_server,
                "例如 203.0.113.10:3478",
            ),
            (
                "Rendezvous 地址:",
                &mut net.rendezvous_server,
                "例如 203.0.113.10:21116",
            ),
            (
                "Peer ID:         ",
                &mut net.peer_id,
                "例如 office-workstation",
            ),
            (
                "UDP 中继地址:    ",
                &mut net.relay_server,
                "例如 203.0.113.11:21117",
            ),
        ] {
            ui.horizontal(|ui| {
                ui.label(label);
                ui.add(
                    egui::TextEdit::singleline(value)
                        .hint_text(hint)
                        .desired_width(300.0),
                );
            });
        }
        if let HostRuntimeState::Listening {
            reflexive_addr: Some(ext),
            ..
        } = app.process_mgr.host_state_snapshot()
        {
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!("当前 STUN 探测公网地址: {ext}")).color(theme::ACCENT_GREEN),
            );
        }
        ui.add_space(8.0);
        if ui
            .add(theme::accent_button(
                "保存网络配置",
                theme::ACCENT_BLUE,
                32.0,
            ))
            .clicked()
        {
            app.save_config();
            app.show_toast("网络配置已保存", false);
        }
    });
}

fn render_service_card(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    theme::card_frame().show(ui, |ui| {
        ui.label(
            RichText::new("Windows Session 0 系统服务（UAC / 锁屏兼容）")
                .size(16.0)
                .strong(),
        );
        ui.label(
            RichText::new(
                "安装为系统服务后，host.exe 可在登录锁屏界面和 UAC 提权弹窗下保持控制。操作需要管理员权限。",
            )
            .color(theme::TEXT_MUTED)
            .size(13.0),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui
                .add(theme::accent_button("安装为系统服务", theme::ACCENT_GREEN, 32.0))
                .clicked()
            {
                handle_service_action(app, true);
            }
            if ui
                .add(theme::accent_button("卸载系统服务", theme::ACCENT_RED, 32.0))
                .clicked()
            {
                handle_service_action(app, false);
            }
        });
        if let Some((msg, is_err)) = &app.service_status {
            ui.add_space(4.0);
            ui.label(RichText::new(msg).color(if *is_err {
                theme::ACCENT_RED
            } else {
                theme::ACCENT_GREEN
            }));
        }
    });
}

fn handle_service_action(app: &mut RemoteDesktopApp, install: bool) {
    match app.process_mgr.run_service_command(install) {
        Ok(msg) => {
            app.service_status = Some((msg.clone(), false));
            app.show_toast(msg, false);
        }
        Err(err) => {
            let msg = err.to_string();
            app.service_status = Some((msg.clone(), true));
            app.show_toast(msg, true);
        }
    }
}

/// Renders the live bounded log stream tab.
pub fn render_logs_tab(app: &mut RemoteDesktopApp, ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("运行日志").size(22.0).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("清空").clicked() {
                app.process_mgr.clear_logs();
            }
            if ui.button("复制全部").clicked() {
                let text = app
                    .process_mgr
                    .log_entries()
                    .into_iter()
                    .map(|e| format!("[{}] [{}] {}", e.timestamp, e.source.label(), e.message))
                    .collect::<Vec<_>>()
                    .join("\n");
                app.copy_text(ui.ctx(), text, "运行日志");
            }
        });
    });
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        for (filter, label) in [
            (LogFilter::All, "全部"),
            (LogFilter::Host, "Host"),
            (LogFilter::Client, "Client"),
            (LogFilter::WarnOrError, "告警/错误"),
        ] {
            ui.selectable_value(&mut app.log_filter, filter, label);
        }
    });
    ui.add_space(8.0);

    let entries: Vec<_> = app
        .process_mgr
        .log_entries()
        .into_iter()
        .filter(|e| match app.log_filter {
            LogFilter::All => true,
            LogFilter::Host => matches!(e.source, LogSource::Host),
            LogFilter::Client => matches!(e.source, LogSource::Client(_)),
            LogFilter::WarnOrError => matches!(e.level, LogLevel::Warn | LogLevel::Error),
        })
        .collect();

    theme::card_frame().show(ui, |ui| {
        egui::ScrollArea::vertical()
            .max_height(480.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if entries.is_empty() {
                    ui.label(RichText::new("暂无日志记录。").color(theme::TEXT_MUTED));
                    return;
                }
                for entry in entries {
                    let color = match entry.level {
                        LogLevel::Error => theme::ACCENT_RED,
                        LogLevel::Warn => theme::ACCENT_AMBER,
                        LogLevel::Debug => theme::TEXT_MUTED,
                        LogLevel::Info => theme::TEXT_PRIMARY,
                    };
                    let line = format!(
                        "[{}] [{}] {}",
                        entry.timestamp,
                        entry.source.label(),
                        entry.message
                    );
                    ui.label(RichText::new(line).monospace().color(color).size(12.0));
                }
            });
    });
}
