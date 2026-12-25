//! Top-level `eframe` application state, navigation sidebar, and orchestration actions.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Margin, RichText, Stroke};
use gui::invite::{InviteUri, ParsedConnectInput, normalize_fingerprint_hex, parse_connect_input};
use gui::log_parser::{LogLevel, LogSource};
use gui::process_mgr::{
    ClientLaunchSpec, HostLaunchSpec, HostRuntimeState, LoopbackLaunchSpec, ProcessManager,
};
use gui::profiles::{
    CodecChoice, DeviceProfile, GuiConfig, default_config_path, detect_local_ipv4, load_from_path,
    save_to_path, unix_now_secs,
};

use crate::{theme, ui_home, ui_panels};

/// Primary navigation tabs in the left sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    /// Home view with host sharing and remote connect cards.
    Home,
    /// Saved remote device address book.
    Devices,
    /// NAT traversal, relay, and Windows Session 0 service controls.
    Network,
    /// Live ring-buffered logs from GUI, `host.exe`, and `client.exe`.
    Logs,
}

/// Filter applied in the Logs tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFilter {
    /// Show all entries.
    All,
    /// Show `host.exe` entries only.
    Host,
    /// Show `client.exe` entries only.
    Client,
    /// Show warnings and errors only.
    WarnOrError,
}

/// Editable fields in the "Control Remote Device" form.
#[derive(Debug, Clone)]
pub struct ConnectFormState {
    /// Smart input accepting `ip:port` or `rdx://...`.
    pub smart_input: String,
    /// Shared access password.
    pub token: String,
    /// Optional 64-hex SHA-256 TLS fingerprint.
    pub cert_fingerprint: String,
    /// Skip TLS verification for trusted LAN dev sessions.
    pub insecure: bool,
    /// Preferred video codec.
    pub codec: CodecChoice,
    /// Enable VSync in the viewer window.
    pub vsync: bool,
    /// Enable WASAPI+Opus audio playback.
    pub audio_enabled: bool,
    /// Friendly alias used when saving to device list.
    pub alias_name: String,
    /// Persist token when saving device.
    pub remember_token: bool,
    /// Toggle password visibility.
    pub show_token: bool,
}

impl Default for ConnectFormState {
    fn default() -> Self {
        Self {
            smart_input: String::new(),
            token: String::new(),
            cert_fingerprint: String::new(),
            insecure: false,
            codec: CodecChoice::Hevc,
            vsync: false,
            audio_enabled: true,
            alias_name: String::new(),
            remember_token: false,
            show_token: false,
        }
    }
}

/// Ephemeral toast notification rendered in the bottom status bar.
pub struct ToastBanner {
    pub message: String,
    pub is_error: bool,
    pub expires_at: Instant,
}

/// Main desktop GUI wrapper application.
pub struct RemoteDesktopApp {
    pub tab: NavTab,
    pub config_path: PathBuf,
    pub config: GuiConfig,
    pub local_ip: Ipv4Addr,
    pub process_mgr: ProcessManager,
    pub form: ConnectFormState,
    pub show_host_token: bool,
    pub device_search: String,
    pub log_filter: LogFilter,
    pub service_status: Option<(String, bool)>,
    pub toast: Option<ToastBanner>,
}

impl RemoteDesktopApp {
    /// Constructs the app, applies the theme and CJK font, and loads persisted settings.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::configure_fonts_and_style(&cc.egui_ctx);
        let config_path = default_config_path();
        let config = load_from_path(&config_path);
        let local_ip = detect_local_ipv4();
        let process_mgr = ProcessManager::new();
        process_mgr.push_log(
            LogSource::Gui,
            LogLevel::Info,
            format!("RustDesk-Next GUI 就绪，本机局域网 IP: {local_ip}"),
        );
        Self {
            tab: NavTab::Home,
            config_path,
            config,
            local_ip,
            process_mgr,
            form: ConnectFormState::default(),
            show_host_token: false,
            device_search: String::new(),
            log_filter: LogFilter::All,
            service_status: None,
            toast: None,
        }
    }

    pub fn show_toast(&mut self, message: impl Into<String>, is_error: bool) {
        self.toast = Some(ToastBanner {
            message: message.into(),
            is_error,
            expires_at: Instant::now() + Duration::from_secs(4),
        });
    }

    pub fn save_config(&mut self) {
        if let Err(err) = save_to_path(&self.config_path, &self.config) {
            self.show_toast(format!("保存配置失败: {err}"), true);
        }
    }

    pub fn copy_text(&mut self, ctx: &egui::Context, text: String, label: &str) {
        ctx.copy_text(text);
        self.show_toast(format!("已复制{label}"), false);
    }

    pub fn build_host_invite(&self) -> InviteUri {
        let addr = std::net::SocketAddr::from((self.local_ip, self.config.host.bind_port));
        let fp = match self.process_mgr.host_state_snapshot() {
            HostRuntimeState::Listening {
                cert_fingerprint, ..
            } => Some(cert_fingerprint),
            _ => None,
        };
        let token = self
            .process_mgr
            .active_host_token()
            .unwrap_or(&self.config.host.token)
            .to_owned();
        InviteUri {
            addr,
            token,
            cert_fingerprint: fp,
            rendezvous: self.config.network.rendezvous_server.trim().parse().ok(),
            peer_id: {
                let id = self.config.network.peer_id.trim();
                (!id.is_empty()).then(|| id.to_owned())
            },
            relay: self.config.network.relay_server.trim().parse().ok(),
        }
    }

    pub fn restart_host(&mut self) {
        self.save_config();
        let spec = HostLaunchSpec {
            preset: self.config.host.clone(),
            network: self.config.network.clone(),
        };
        match self.process_mgr.start_host(&spec) {
            Ok(()) => self.show_toast("已使用新密码重启被控端…", false),
            Err(err) => self.show_toast(err.to_string(), true),
        }
    }

    pub fn fill_local_self_test(&mut self) {
        let HostRuntimeState::Listening {
            cert_fingerprint, ..
        } = self.process_mgr.host_state_snapshot()
        else {
            self.show_toast("请先等待被控端进入运行中状态", true);
            return;
        };
        let token = self
            .process_mgr
            .active_host_token()
            .unwrap_or(&self.config.host.token)
            .to_owned();
        self.form.smart_input = format!("127.0.0.1:{}", self.config.host.bind_port);
        self.form.token = token;
        self.form.cert_fingerprint = cert_fingerprint;
        self.form.insecure = false;
        self.form.audio_enabled = false;
        self.form.alias_name = "本机自测".to_owned();
        self.show_toast("已填入本机地址、密码与指纹（已自动关闭音频防回声）", false);
    }

    pub fn toggle_host(&mut self) {
        if self.process_mgr.is_host_running() {
            self.process_mgr.stop_host();
            self.show_toast("被控端已停止", false);
            return;
        }
        self.save_config();
        let spec = HostLaunchSpec {
            preset: self.config.host.clone(),
            network: self.config.network.clone(),
        };
        match self.process_mgr.start_host(&spec) {
            Ok(()) => self.show_toast("正在启动被控端…", false),
            Err(err) => self.show_toast(err.to_string(), true),
        }
    }

    pub fn parse_invite_into_form(&mut self) -> bool {
        let raw = self.form.smart_input.trim().to_owned();
        if raw.is_empty() {
            self.show_toast("请输入远程地址或邀请码", true);
            return false;
        }
        match parse_connect_input(&raw) {
            Ok(ParsedConnectInput::Invite(inv)) => {
                self.form.smart_input = inv.addr.to_string();
                self.form.token = inv.token;
                if let Some(fp) = inv.cert_fingerprint {
                    self.form.cert_fingerprint = fp;
                    self.form.insecure = false;
                }
                if let Some(rdv) = inv.rendezvous {
                    self.config.network.rendezvous_server = rdv.to_string();
                }
                if let Some(peer) = inv.peer_id {
                    self.config.network.peer_id = peer;
                }
                if let Some(relay) = inv.relay {
                    self.config.network.relay_server = relay.to_string();
                }
                self.show_toast("已成功解析邀请码", false);
                true
            }
            Ok(ParsedConnectInput::DirectAddr(addr)) => {
                self.form.smart_input = addr.to_string();
                true
            }
            Err(err) => {
                self.show_toast(format!("邀请码或地址无效: {err}"), true);
                false
            }
        }
    }

    pub fn connect_from_form(&mut self) {
        if !self.parse_invite_into_form() {
            return;
        }
        if self.form.token.trim().is_empty() {
            self.show_toast("请输入访问密码（或先粘贴对方的 rdx:// 邀请码）", true);
            return;
        }
        let fp = self.form.cert_fingerprint.trim().to_owned();
        let norm_fp = if fp.is_empty() {
            String::new()
        } else {
            match normalize_fingerprint_hex(&fp) {
                Ok(hex) => hex,
                Err(_) => {
                    self.show_toast("证书指纹必须为 64 位十六进制 SHA-256", true);
                    return;
                }
            }
        };
        if norm_fp.is_empty() && !self.form.insecure {
            self.show_toast("请填写 TLS 指纹，或勾选局域网免校验 (--insecure)", true);
            return;
        }
        let label = if self.form.alias_name.trim().is_empty() {
            self.form.smart_input.clone()
        } else {
            self.form.alias_name.trim().to_owned()
        };
        let spec = ClientLaunchSpec {
            connect_addr: self.form.smart_input.clone(),
            token: self.form.token.clone(),
            cert_fingerprint: norm_fp,
            insecure: self.form.insecure,
            codec: self.form.codec,
            vsync: self.form.vsync,
            audio_enabled: self.form.audio_enabled,
            network: self.config.network.clone(),
        };
        match self.process_mgr.launch_client(label, &spec) {
            Ok(id) => self.show_toast(format!("已发起远程会话 #{id}"), false),
            Err(err) => self.show_toast(err.to_string(), true),
        }
    }

    pub fn connect_device(&mut self, profile: &DeviceProfile) {
        self.form.smart_input = profile.address.clone();
        self.form.alias_name = profile.name.clone();
        self.form.cert_fingerprint = profile.cert_fingerprint.clone();
        self.form.insecure = profile.insecure;
        self.form.codec = profile.codec;
        self.form.vsync = profile.vsync;
        self.form.audio_enabled = profile.audio_enabled;
        self.form.remember_token = profile.remember_token;
        if !profile.token.is_empty() {
            self.form.token = profile.token.clone();
        }
        self.tab = NavTab::Home;
        if profile.token.is_empty() {
            self.show_toast("已填入设备信息，请输入访问密码后连接", false);
        } else {
            self.connect_from_form();
        }
    }

    pub fn save_current_form_device(&mut self) {
        if !self.parse_invite_into_form() {
            return;
        }
        let addr = self.form.smart_input.trim().to_owned();
        let name = if self.form.alias_name.trim().is_empty() {
            addr.clone()
        } else {
            self.form.alias_name.trim().to_owned()
        };
        let profile = DeviceProfile {
            id: format!("dev-{addr}"),
            name,
            address: addr,
            token: if self.form.remember_token {
                self.form.token.clone()
            } else {
                String::new()
            },
            remember_token: self.form.remember_token,
            cert_fingerprint: self.form.cert_fingerprint.trim().to_owned(),
            insecure: self.form.insecure,
            codec: self.form.codec,
            vsync: self.form.vsync,
            audio_enabled: self.form.audio_enabled,
            last_used_unix: unix_now_secs(),
        };
        self.config.upsert_device(profile);
        self.save_config();
        self.show_toast("已保存到设备列表", false);
    }

    pub fn launch_loopback(&mut self) {
        let spec = LoopbackLaunchSpec {
            codec: self.form.codec,
            bitrate_kbps: self.config.host.bitrate_kbps,
            target_fps: self.config.host.target_fps,
            output_index: self.config.host.output_index,
            vsync: self.form.vsync,
        };
        match self.process_mgr.launch_loopback(&spec) {
            Ok(id) => self.show_toast(format!("已启动本机 GPU 环回自测 (#{id})"), false),
            Err(err) => self.show_toast(err.to_string(), true),
        }
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let host_state = self.process_mgr.host_state_snapshot();
        ui.add_space(6.0);
        ui.label(RichText::new("RustDesk-Next").size(20.0).strong());
        ui.label(
            RichText::new("Windows 低延迟远程桌面")
                .size(11.5)
                .color(theme::TEXT_MUTED),
        );
        ui.add_space(10.0);
        let (pill_color, pill_text) = match host_state {
            HostRuntimeState::Listening { .. } => (theme::ACCENT_GREEN, "● 被控端运行中"),
            HostRuntimeState::Starting => (theme::ACCENT_AMBER, "● 被控端启动中"),
            HostRuntimeState::Failed(_) => (theme::ACCENT_RED, "● 被控端异常"),
            HostRuntimeState::Stopped => (theme::TEXT_MUTED, "● 被控端未启动"),
        };
        theme::status_pill(ui, pill_color, pill_text);
        ui.add_space(18.0);
        ui.separator();
        ui.add_space(8.0);

        let nav_items = [
            (NavTab::Home, "远程控制"),
            (NavTab::Devices, "设备列表"),
            (NavTab::Network, "网络与服务"),
            (NavTab::Logs, "运行日志"),
        ];
        for (target, label) in nav_items {
            let selected = self.tab == target;
            let fill = if selected {
                theme::ACCENT_BLUE.linear_multiply(0.22)
            } else {
                Color32::TRANSPARENT
            };
            let stroke = if selected {
                Stroke::new(1.0, theme::ACCENT_BLUE.linear_multiply(0.7))
            } else {
                Stroke::NONE
            };
            let btn = egui::Button::new(RichText::new(label).size(14.5).color(if selected {
                theme::TEXT_PRIMARY
            } else {
                theme::TEXT_MUTED
            }))
            .fill(fill)
            .stroke(stroke)
            .min_size(egui::vec2(ui.available_width(), 36.0));
            if ui.add(btn).clicked() {
                self.tab = target;
            }
            ui.add_space(4.0);
        }

        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.label(
                RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            );
            ui.label(
                RichText::new(format!("局域网 IP: {}", self.local_ip))
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            );
        });
    }

    fn render_status_bar(&mut self, ui: &mut egui::Ui) {
        if let Some(toast) = &self.toast
            && Instant::now() >= toast.expires_at
        {
            self.toast = None;
        }
        ui.horizontal(|ui| {
            if let Some(toast) = &self.toast {
                let color = if toast.is_error {
                    theme::ACCENT_RED
                } else {
                    theme::ACCENT_GREEN
                };
                ui.label(RichText::new(&toast.message).color(color).size(12.5));
            } else {
                let active_count = self.process_mgr.active_clients().len();
                ui.label(
                    RichText::new(format!(
                        "活跃会话: {active_count}   |   已保存设备: {}   |   显存零拷贝管线",
                        self.config.devices.len()
                    ))
                    .color(theme::TEXT_MUTED)
                    .size(12.0),
                );
            }
        });
    }
}

impl eframe::App for RemoteDesktopApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let failures = self.process_mgr.poll_processes();
        if let Some(first_err) = failures.into_iter().next() {
            self.show_toast(first_err, true);
        }
        let active_work =
            self.process_mgr.is_host_running() || !self.process_mgr.active_clients().is_empty();
        if active_work || self.toast.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }

        let sidebar_frame = egui::Frame::new()
            .fill(theme::BG_SIDEBAR)
            .stroke(Stroke::new(1.0, theme::BORDER_SUBTLE))
            .inner_margin(Margin::same(16));
        egui::Panel::left("rdx_sidebar")
            .resizable(false)
            .exact_size(204.0)
            .frame(sidebar_frame)
            .show(ui, |ui| self.render_sidebar(ui));

        let status_frame = egui::Frame::new()
            .fill(theme::BG_SIDEBAR)
            .stroke(Stroke::new(1.0, theme::BORDER_SUBTLE))
            .inner_margin(Margin::symmetric(16, 6));
        egui::Panel::bottom("rdx_status_bar")
            .resizable(false)
            .exact_size(30.0)
            .frame(status_frame)
            .show(ui, |ui| self.render_status_bar(ui));

        let main_frame = egui::Frame::new()
            .fill(theme::BG_CANVAS)
            .inner_margin(Margin::same(20));
        egui::CentralPanel::default()
            .frame(main_frame)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| match self.tab {
                    NavTab::Home => ui_home::render_home_tab(self, ui),
                    NavTab::Devices => ui_panels::render_devices_tab(self, ui),
                    NavTab::Network => ui_panels::render_network_tab(self, ui),
                    NavTab::Logs => ui_panels::render_logs_tab(self, ui),
                });
            });
    }
}
