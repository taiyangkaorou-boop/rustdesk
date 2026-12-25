//! Child process orchestration for `host.exe` and `client.exe` without console flashes.

use std::io::{self, BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use anyhow::{Context, Result};

use crate::log_parser::{
    BoundedLogBuffer, HostLogEvent, LogEntry, LogLevel, LogSource, infer_log_level,
    parse_host_log_line, strip_ansi_codes,
};
use crate::profiles::{CodecChoice, HostPreset, NetworkSettings, format_hms, unix_now_secs};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Parameters used to launch `host.exe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostLaunchSpec {
    /// Host capture/encode preset.
    pub preset: HostPreset,
    /// Optional NAT traversal settings.
    pub network: NetworkSettings,
}

/// Parameters used to launch `client.exe` in remote mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientLaunchSpec {
    /// Remote host `ip:port` address.
    pub connect_addr: String,
    /// Shared authentication token.
    pub token: String,
    /// Optional SHA-256 certificate fingerprint hex.
    pub cert_fingerprint: String,
    /// Skip TLS verification when fingerprint is empty.
    pub insecure: bool,
    /// Preferred video codec.
    pub codec: CodecChoice,
    /// Enable VSync presentation.
    pub vsync: bool,
    /// Enable WASAPI+Opus audio playback.
    pub audio_enabled: bool,
    /// Optional NAT traversal settings.
    pub network: NetworkSettings,
}

/// Parameters used to launch `client.exe --loopback`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackLaunchSpec {
    /// Video codec for local GPU loopback.
    pub codec: CodecChoice,
    /// Target bitrate in kbps.
    pub bitrate_kbps: u32,
    /// Target FPS.
    pub target_fps: u32,
    /// DXGI monitor output index.
    pub output_index: u32,
    /// Enable VSync presentation.
    pub vsync: bool,
}

/// Runtime lifecycle state of the managed `host.exe` process.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HostRuntimeState {
    /// No managed host process is running.
    #[default]
    Stopped,
    /// Process launched; waiting for QUIC server listening log line.
    Starting,
    /// Host is listening and ready to accept remote sessions.
    Listening {
        /// Local bound QUIC socket address.
        addr: SocketAddr,
        /// SHA-256 certificate fingerprint hex.
        cert_fingerprint: String,
        /// Optional STUN reflexive address.
        reflexive_addr: Option<SocketAddr>,
    },
    /// Host exited unexpectedly or failed to spawn.
    Failed(String),
}

/// Public snapshot of an active launched `client.exe` window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveClientInfo {
    /// Monotonic GUI session ID.
    pub session_id: u32,
    /// Friendly display label.
    pub label: String,
    /// Remote address or `loopback`.
    pub target: String,
    /// Preferred codec.
    pub codec: CodecChoice,
    /// OS process ID.
    pub pid: u32,
    /// `true` for local GPU loopback sessions.
    pub is_loopback: bool,
}

struct ClientEntry {
    info: ActiveClientInfo,
    child: Child,
    last_error: Arc<Mutex<Option<String>>>,
}

struct PipeReaderCtx {
    source: LogSource,
    logs: Arc<Mutex<BoundedLogBuffer>>,
    host_state: Option<Arc<Mutex<HostRuntimeState>>>,
    client_error: Option<Arc<Mutex<Option<String>>>>,
}

struct ClientSpawnRequest {
    bin: PathBuf,
    args: Vec<String>,
    label: String,
    target: String,
    codec: CodecChoice,
    is_loopback: bool,
}

/// Manages the lifecycle, piped logs, and clean shutdown of `host.exe` and `client.exe`.
pub struct ProcessManager {
    host_child: Option<Child>,
    active_host_token: Option<String>,
    host_state: Arc<Mutex<HostRuntimeState>>,
    clients: Vec<ClientEntry>,
    next_session_id: u32,
    logs: Arc<Mutex<BoundedLogBuffer>>,
}

impl Default for ProcessManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessManager {
    /// Creates an empty process manager with a bounded log ring buffer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            host_child: None,
            active_host_token: None,
            host_state: Arc::new(Mutex::new(HostRuntimeState::Stopped)),
            clients: Vec::new(),
            next_session_id: 1,
            logs: Arc::new(Mutex::new(BoundedLogBuffer::default())),
        }
    }

    /// Returns the access token currently active on the running `host.exe`, if any.
    #[must_use]
    pub fn active_host_token(&self) -> Option<&str> {
        self.active_host_token.as_deref()
    }

    /// Starts `host.exe` using the provided launch spec.
    ///
    /// # Errors
    /// Returns an error if `host.exe` cannot be spawned.
    pub fn start_host(&mut self, spec: &HostLaunchSpec) -> Result<()> {
        self.stop_host();
        let bin = resolve_current_binary("host");
        let args = build_host_args(spec);
        let mut child = spawn_piped_command(&bin, &args)
            .with_context(|| format!("无法启动被控端程序: {}", bin.display()))?;
        *self
            .host_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = HostRuntimeState::Starting;
        self.push_log(
            LogSource::Gui,
            LogLevel::Info,
            format!("已启动 host.exe (PID={})", child.id()),
        );
        attach_pipe_reader(
            child.stdout.take(),
            PipeReaderCtx {
                source: LogSource::Host,
                logs: Arc::clone(&self.logs),
                host_state: Some(Arc::clone(&self.host_state)),
                client_error: None,
            },
        );
        attach_pipe_reader(
            child.stderr.take(),
            PipeReaderCtx {
                source: LogSource::Host,
                logs: Arc::clone(&self.logs),
                host_state: Some(Arc::clone(&self.host_state)),
                client_error: None,
            },
        );
        self.active_host_token = Some(spec.preset.token.clone());
        self.host_child = Some(child);
        Ok(())
    }

    /// Stops the managed `host.exe` process if running.
    pub fn stop_host(&mut self) {
        self.active_host_token = None;
        if let Some(mut child) = self.host_child.take() {
            let _ = child.kill();
            let _ = child.wait();
            self.push_log(
                LogSource::Gui,
                LogLevel::Info,
                "已停止被控端 host.exe".to_owned(),
            );
        }
        *self
            .host_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = HostRuntimeState::Stopped;
    }

    /// Launches a new remote viewer `client.exe` window and tracks it.
    ///
    /// # Errors
    /// Returns an error if `client.exe` cannot be spawned.
    pub fn launch_client(&mut self, label: String, spec: &ClientLaunchSpec) -> Result<u32> {
        let bin = resolve_current_binary("client");
        let args = build_client_args(spec);
        self.spawn_client_entry(ClientSpawnRequest {
            bin,
            args,
            label,
            target: spec.connect_addr.clone(),
            codec: spec.codec,
            is_loopback: false,
        })
    }

    /// Launches a local M2 GPU loopback `client.exe --loopback` window.
    ///
    /// # Errors
    /// Returns an error if `client.exe` cannot be spawned.
    pub fn launch_loopback(&mut self, spec: &LoopbackLaunchSpec) -> Result<u32> {
        let bin = resolve_current_binary("client");
        let args = build_loopback_args(spec);
        self.spawn_client_entry(ClientSpawnRequest {
            bin,
            args,
            label: "本机 GPU 环回自测".to_owned(),
            target: "loopback".to_owned(),
            codec: spec.codec,
            is_loopback: true,
        })
    }

    /// Terminates a tracked `client.exe` session by GUI session ID.
    pub fn disconnect_client(&mut self, session_id: u32) {
        if let Some(pos) = self
            .clients
            .iter()
            .position(|c| c.info.session_id == session_id)
        {
            let mut entry = self.clients.remove(pos);
            let _ = entry.child.kill();
            let _ = entry.child.wait();
            self.push_log(
                LogSource::Gui,
                LogLevel::Info,
                format!(
                    "已断开会话 #{} ({})",
                    entry.info.session_id, entry.info.target
                ),
            );
        }
    }

    /// Runs `host.exe --install-service` or `--uninstall-service` and captures output.
    ///
    /// # Errors
    /// Returns an error if `host.exe` fails to execute or returns a non-zero exit code.
    pub fn run_service_command(&mut self, install: bool) -> Result<String> {
        let bin = resolve_current_binary("host");
        let flag = if install {
            "--install-service"
        } else {
            "--uninstall-service"
        };
        let mut cmd = Command::new(&bin);
        cmd.arg(flag).env("NO_COLOR", "1");
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let output = cmd
            .output()
            .with_context(|| format!("无法执行 {}", bin.display()))?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let cleaned = strip_ansi_codes(text.trim());
        if output.status.success() {
            let msg = if install {
                "系统服务安装命令已执行完成".to_owned()
            } else {
                "系统服务卸载命令已执行完成".to_owned()
            };
            self.push_log(LogSource::Gui, LogLevel::Info, msg.clone());
            Ok(msg)
        } else {
            let detail = if cleaned.is_empty() {
                "请以管理员身份运行 GUI 后重试".to_owned()
            } else {
                cleaned
            };
            self.push_log(LogSource::Gui, LogLevel::Error, detail.clone());
            anyhow::bail!("{detail}")
        }
    }

    /// Reaps exited child processes and returns user-facing error messages for failed exits.
    pub fn poll_processes(&mut self) -> Vec<String> {
        let mut failures = Vec::new();
        if let Some(child) = &mut self.host_child
            && let Ok(Some(status)) = child.try_wait()
        {
            self.host_child = None;
            self.active_host_token = None;
            let mut state = self
                .host_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if status.success() {
                *state = HostRuntimeState::Stopped;
            } else {
                let msg = format!("host.exe 异常退出: {status}");
                *state = HostRuntimeState::Failed(msg.clone());
                failures.push(msg);
            }
            drop(state);
            self.push_log(
                LogSource::Gui,
                if status.success() {
                    LogLevel::Info
                } else {
                    LogLevel::Error
                },
                format!("被控端进程已退出 ({status})"),
            );
        }
        let logs = Arc::clone(&self.logs);
        self.clients
            .retain_mut(|entry| match entry.child.try_wait() {
                Ok(None) => true,
                Ok(Some(status)) => {
                    let err_hint = entry
                        .last_error
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    if !status.success() {
                        let detail = err_hint
                            .as_deref()
                            .unwrap_or("请查看“运行日志”标签页了解详情");
                        failures.push(format!(
                            "会话 #{} 连接失败: {detail}",
                            entry.info.session_id
                        ));
                    }
                    let msg = format!(
                        "会话 #{} ({}) 已退出: {status}",
                        entry.info.session_id, entry.info.target
                    );
                    logs.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(LogEntry {
                            timestamp: format_hms(unix_now_secs()),
                            source: LogSource::Gui,
                            level: if status.success() {
                                LogLevel::Info
                            } else {
                                LogLevel::Error
                            },
                            message: msg,
                        });
                    false
                }
                Err(_) => false,
            });
        failures
    }

    /// Returns a snapshot of the current host runtime state.
    #[must_use]
    pub fn host_state_snapshot(&self) -> HostRuntimeState {
        self.host_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns `true` when `host.exe` is currently running.
    #[must_use]
    pub fn is_host_running(&self) -> bool {
        self.host_child.is_some()
    }

    /// Returns snapshots of all currently active client viewer windows.
    #[must_use]
    pub fn active_clients(&self) -> Vec<ActiveClientInfo> {
        self.clients.iter().map(|c| c.info.clone()).collect()
    }

    /// Returns a snapshot of retained log entries.
    #[must_use]
    pub fn log_entries(&self) -> Vec<LogEntry> {
        self.logs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot()
    }

    /// Clears all buffered log entries.
    pub fn clear_logs(&mut self) {
        self.logs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Appends a GUI-originated log entry.
    pub fn push_log(&self, source: LogSource, level: LogLevel, message: String) {
        self.logs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(LogEntry {
                timestamp: format_hms(unix_now_secs()),
                source,
                level,
                message,
            });
    }

    /// Stops the managed host and all active client processes.
    pub fn stop_all(&mut self) {
        self.stop_host();
        for mut entry in self.clients.drain(..) {
            let _ = entry.child.kill();
            let _ = entry.child.wait();
        }
    }

    fn spawn_client_entry(&mut self, req: ClientSpawnRequest) -> Result<u32> {
        let mut child = spawn_piped_command(&req.bin, &req.args)
            .with_context(|| format!("无法启动主控端程序: {}", req.bin.display()))?;
        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.wrapping_add(1);
        let pid = child.id();
        self.push_log(
            LogSource::Gui,
            LogLevel::Info,
            format!("已启动会话 #{session_id} -> {} (PID={pid})", req.target),
        );
        let last_error = Arc::new(Mutex::new(None));
        attach_pipe_reader(
            child.stdout.take(),
            PipeReaderCtx {
                source: LogSource::Client(session_id),
                logs: Arc::clone(&self.logs),
                host_state: None,
                client_error: Some(Arc::clone(&last_error)),
            },
        );
        attach_pipe_reader(
            child.stderr.take(),
            PipeReaderCtx {
                source: LogSource::Client(session_id),
                logs: Arc::clone(&self.logs),
                host_state: None,
                client_error: Some(Arc::clone(&last_error)),
            },
        );
        self.clients.push(ClientEntry {
            info: ActiveClientInfo {
                session_id,
                label: req.label,
                target: req.target,
                codec: req.codec,
                pid,
                is_loopback: req.is_loopback,
            },
            child,
            last_error,
        });
        Ok(session_id)
    }
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// Builds CLI arguments matching `bins/host/src/cli.rs`.
#[must_use]
pub fn build_host_args(spec: &HostLaunchSpec) -> Vec<String> {
    let p = &spec.preset;
    let mut args = vec![
        "--bind".to_owned(),
        format!("0.0.0.0:{}", p.bind_port),
        "--token".to_owned(),
        p.token.clone(),
        "--codec".to_owned(),
        p.codec.as_cli_str().to_owned(),
        "--bitrate".to_owned(),
        p.bitrate_kbps.to_string(),
        "--min-bitrate".to_owned(),
        p.min_bitrate_kbps.to_string(),
        "--max-bitrate".to_owned(),
        p.max_bitrate_kbps.to_string(),
        "--fps".to_owned(),
        p.target_fps.to_string(),
        "--output".to_owned(),
        p.output_index.to_string(),
    ];
    if !p.fec_enabled {
        args.push("--no-fec".to_owned());
    }
    if !p.audio_enabled {
        args.push("--no-audio".to_owned());
    }
    append_network_args(&mut args, &spec.network);
    args
}

/// Builds CLI arguments matching `bins/client/src/cli.rs` remote mode.
#[must_use]
pub fn build_client_args(spec: &ClientLaunchSpec) -> Vec<String> {
    let mut args = vec![
        "--connect".to_owned(),
        spec.connect_addr.trim().to_owned(),
        "--token".to_owned(),
        spec.token.clone(),
        "--codec".to_owned(),
        spec.codec.as_cli_str().to_owned(),
    ];
    let fp = spec.cert_fingerprint.trim();
    if !fp.is_empty() {
        args.push("--cert-fingerprint".to_owned());
        args.push(fp.to_owned());
    } else if spec.insecure {
        args.push("--insecure".to_owned());
    }
    if spec.vsync {
        args.push("--vsync".to_owned());
    }
    if !spec.audio_enabled {
        args.push("--no-audio".to_owned());
    }
    append_network_args(&mut args, &spec.network);
    args
}

/// Builds CLI arguments matching `bins/client/src/cli.rs` loopback mode.
#[must_use]
pub fn build_loopback_args(spec: &LoopbackLaunchSpec) -> Vec<String> {
    let mut args = vec![
        "--loopback".to_owned(),
        "--codec".to_owned(),
        spec.codec.as_cli_str().to_owned(),
        "--bitrate".to_owned(),
        spec.bitrate_kbps.to_string(),
        "--fps".to_owned(),
        spec.target_fps.to_string(),
        "--output".to_owned(),
        spec.output_index.to_string(),
    ];
    if spec.vsync {
        args.push("--vsync".to_owned());
    }
    args
}

/// Resolves a sibling binary (`host` or `client`) relative to `exe_dir`.
#[must_use]
pub fn resolve_sibling_binary(exe_dir: &Path, stem: &str) -> PathBuf {
    let exe_name = if cfg!(target_os = "windows") {
        format!("{stem}.exe")
    } else {
        stem.to_owned()
    };
    let sibling = exe_dir.join(&exe_name);
    if sibling.is_file() {
        return sibling;
    }
    if let Some(parent) = exe_dir.parent() {
        let release_candidate = parent.join("release").join(&exe_name);
        if release_candidate.is_file() {
            return release_candidate;
        }
        let debug_candidate = parent.join("debug").join(&exe_name);
        if debug_candidate.is_file() {
            return debug_candidate;
        }
    }
    PathBuf::from(exe_name)
}

fn resolve_current_binary(stem: &str) -> PathBuf {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    resolve_sibling_binary(&dir, stem)
}

fn append_network_args(args: &mut Vec<String>, net: &NetworkSettings) {
    let push_opt = |args: &mut Vec<String>, flag: &str, value: &str| {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            args.push(flag.to_owned());
            args.push(trimmed.to_owned());
        }
    };
    push_opt(args, "--stun", &net.stun_server);
    push_opt(args, "--rendezvous", &net.rendezvous_server);
    push_opt(args, "--peer-id", &net.peer_id);
    push_opt(args, "--relay", &net.relay_server);
}

fn spawn_piped_command(bin: &Path, args: &[String]) -> io::Result<Child> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn()
}

fn attach_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>, ctx: PipeReaderCtx) {
    let Some(stream) = pipe else {
        return;
    };
    let _ = thread::Builder::new()
        .name(format!("rdx-gui-{}-io", ctx.source.label().to_lowercase()))
        .spawn(move || {
            let reader = BufReader::new(stream);
            for line in reader.lines().map_while(Result::ok) {
                let clean = strip_ansi_codes(&line);
                if let Some(state_arc) = &ctx.host_state
                    && let Some(event) = parse_host_log_line(&clean)
                {
                    apply_host_event(state_arc, event);
                }
                if let Some(err_arc) = &ctx.client_error
                    && let Some(hint) = extract_client_error_hint(&clean)
                {
                    *err_arc.lock().unwrap_or_else(PoisonError::into_inner) = Some(hint);
                }
                let level = infer_log_level(&clean);
                ctx.logs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(LogEntry {
                        timestamp: format_hms(unix_now_secs()),
                        source: ctx.source,
                        level,
                        message: clean,
                    });
            }
        });
}

/// Extracts a concise user-facing failure reason from a `client.exe` log line.
#[must_use]
pub fn extract_client_error_hint(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed == "Caused by:" {
        return None;
    }
    if trimmed.contains("handshake rejected")
        || trimmed.contains("platform capture error")
        || trimmed.contains("failed to initialize")
        || trimmed.starts_with("Error:")
    {
        return Some(trimmed.to_owned());
    }
    None
}

fn apply_host_event(state_arc: &Arc<Mutex<HostRuntimeState>>, event: HostLogEvent) {
    let mut state = state_arc.lock().unwrap_or_else(PoisonError::into_inner);
    match event {
        HostLogEvent::Listening {
            addr,
            cert_fingerprint,
        } => {
            *state = HostRuntimeState::Listening {
                addr,
                cert_fingerprint,
                reflexive_addr: None,
            };
        }
        HostLogEvent::ReflexiveAddr(ext) => {
            if let HostRuntimeState::Listening { reflexive_addr, .. } = &mut *state {
                *reflexive_addr = Some(ext);
            }
        }
        HostLogEvent::SessionError(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_host_args_includes_flags_and_network_options() {
        let spec = HostLaunchSpec {
            preset: HostPreset {
                bind_port: 9555,
                token: "tok".to_owned(),
                codec: CodecChoice::H264,
                bitrate_kbps: 6_000,
                min_bitrate_kbps: 400,
                max_bitrate_kbps: 12_000,
                target_fps: 60,
                output_index: 1,
                fec_enabled: false,
                audio_enabled: false,
            },
            network: NetworkSettings {
                stun_server: "1.2.3.4:3478".to_owned(),
                rendezvous_server: String::new(),
                peer_id: "host-a".to_owned(),
                relay_server: String::new(),
            },
        };
        let args = build_host_args(&spec);
        assert!(args.windows(2).any(|w| w == ["--bind", "0.0.0.0:9555"]));
        assert!(args.windows(2).any(|w| w == ["--codec", "h264"]));
        assert!(args.contains(&"--no-fec".to_owned()));
        assert!(args.contains(&"--no-audio".to_owned()));
        assert!(args.windows(2).any(|w| w == ["--stun", "1.2.3.4:3478"]));
        assert!(args.windows(2).any(|w| w == ["--peer-id", "host-a"]));
    }

    #[test]
    fn build_client_args_prefers_fingerprint_over_insecure() {
        let spec = ClientLaunchSpec {
            connect_addr: "192.168.1.9:9443".to_owned(),
            token: "abc".to_owned(),
            cert_fingerprint: "deadbeef".to_owned(),
            insecure: true,
            codec: CodecChoice::Hevc,
            vsync: true,
            audio_enabled: false,
            network: NetworkSettings::default(),
        };
        let args = build_client_args(&spec);
        assert!(
            args.windows(2)
                .any(|w| w == ["--cert-fingerprint", "deadbeef"])
        );
        assert!(!args.contains(&"--insecure".to_owned()));
        assert!(args.contains(&"--vsync".to_owned()));
        assert!(args.contains(&"--no-audio".to_owned()));
    }

    #[test]
    fn extract_client_error_hint_prefers_specific_error_lines() {
        assert_eq!(extract_client_error_hint("Caused by:"), None);
        assert_eq!(
            extract_client_error_hint(
                "  handshake rejected (Unauthorized): invalid session auth token"
            ),
            Some("handshake rejected (Unauthorized): invalid session auth token".to_owned())
        );
        assert_eq!(
            extract_client_error_hint(
                "Error: platform capture error (0x80070005): IDXGIOutput1::DuplicateOutput"
            ),
            Some(
                "Error: platform capture error (0x80070005): IDXGIOutput1::DuplicateOutput"
                    .to_owned()
            )
        );
    }
}
