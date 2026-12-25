//! Persistent GUI settings, saved device profiles, LAN IP discovery, and token generation.

use std::fs;
use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use protocol::VideoCodec;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

const TOKEN_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Selectable video codec exposed in the GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CodecChoice {
    /// HEVC (H.265) — recommended default for low bandwidth.
    #[default]
    Hevc,
    /// H.264 — broad hardware compatibility fallback.
    H264,
    /// AV1 — next-generation codec where supported by GPU.
    Av1,
}

impl CodecChoice {
    /// Returns the CLI argument value expected by `host.exe` and `client.exe`.
    #[must_use]
    pub const fn as_cli_str(self) -> &'static str {
        match self {
            Self::Hevc => "hevc",
            Self::H264 => "h264",
            Self::Av1 => "av1",
        }
    }

    /// Returns a human-readable UI label.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Hevc => "HEVC (H.265)",
            Self::H264 => "H.264",
            Self::Av1 => "AV1",
        }
    }

    /// Converts into [`protocol::VideoCodec`].
    #[must_use]
    pub const fn to_protocol_codec(self) -> VideoCodec {
        match self {
            Self::Hevc => VideoCodec::Hevc,
            Self::H264 => VideoCodec::H264,
            Self::Av1 => VideoCodec::Av1,
        }
    }
}

/// Saved remote device entry shown in the Devices address book.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProfile {
    /// Stable profile identifier.
    pub id: String,
    /// Friendly alias displayed in the UI.
    pub name: String,
    /// Target `ip:port` address.
    pub address: String,
    /// Access token (automatically cleared on save when `remember_token` is `false`).
    pub token: String,
    /// Whether to persist `token` in the local JSON config.
    pub remember_token: bool,
    /// Optional 64-hex SHA-256 TLS certificate fingerprint.
    pub cert_fingerprint: String,
    /// Whether TLS verification is skipped for trusted LAN testing.
    pub insecure: bool,
    /// Preferred video codec.
    pub codec: CodecChoice,
    /// Whether VSync is enabled in the client window.
    pub vsync: bool,
    /// Whether WASAPI+Opus audio playback is enabled.
    pub audio_enabled: bool,
    /// Unix epoch timestamp (seconds) when last connected or saved.
    pub last_used_unix: u64,
}

/// Local host streaming preset managed by the GUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPreset {
    /// UDP port bound by `host.exe`.
    pub bind_port: u16,
    /// Shared access password required from clients.
    pub token: String,
    /// Preferred hardware video codec.
    pub codec: CodecChoice,
    /// Initial target bitrate in kbps.
    pub bitrate_kbps: u32,
    /// Minimum ABR bitrate in kbps.
    pub min_bitrate_kbps: u32,
    /// Maximum ABR bitrate in kbps.
    pub max_bitrate_kbps: u32,
    /// Target capture/encode FPS.
    pub target_fps: u32,
    /// DXGI monitor output index.
    pub output_index: u32,
    /// Enable Cauchy RS FEC parity shards.
    pub fec_enabled: bool,
    /// Enable WASAPI loopback + Opus audio.
    pub audio_enabled: bool,
}

impl Default for HostPreset {
    fn default() -> Self {
        Self {
            bind_port: 9443,
            token: generate_access_token(),
            codec: CodecChoice::Hevc,
            bitrate_kbps: 8_000,
            min_bitrate_kbps: 500,
            max_bitrate_kbps: 20_000,
            target_fps: 60,
            output_index: 0,
            fec_enabled: true,
            audio_enabled: true,
        }
    }
}

/// Optional NAT traversal and relay server settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NetworkSettings {
    /// Optional STUN server (`ip:port`).
    pub stun_server: String,
    /// Optional rendezvous signaling server (`ip:port`).
    pub rendezvous_server: String,
    /// Optional peer identifier registered on rendezvous.
    pub peer_id: String,
    /// Optional UDP relay server (`ip:port`).
    pub relay_server: String,
}

/// Root persistent GUI configuration stored in `%APPDATA%\RustDeskNext\gui_config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuiConfig {
    /// Config schema version.
    pub version: u32,
    /// Host streaming settings.
    pub host: HostPreset,
    /// NAT traversal settings.
    pub network: NetworkSettings,
    /// Saved remote device profiles.
    pub devices: Vec<DeviceProfile>,
}

impl Default for GuiConfig {
    fn default() -> Self {
        Self {
            version: 1,
            host: HostPreset::default(),
            network: NetworkSettings::default(),
            devices: Vec::new(),
        }
    }
}

impl GuiConfig {
    /// Inserts or updates a device profile matched by `id` or `address`.
    pub fn upsert_device(&mut self, profile: DeviceProfile) {
        if let Some(existing) = self
            .devices
            .iter_mut()
            .find(|d| d.id == profile.id || d.address == profile.address)
        {
            *existing = profile;
        } else {
            self.devices.push(profile);
        }
        self.devices
            .sort_by_key(|d| std::cmp::Reverse(d.last_used_unix));
    }

    /// Removes any saved device matching `id`.
    pub fn remove_device(&mut self, id: &str) {
        self.devices.retain(|d| d.id != id);
    }
}

/// Resolves the default per-user configuration file path outside the repository.
#[must_use]
pub fn default_config_path() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata)
            .join("RustDeskNext")
            .join("gui_config.json");
    }
    PathBuf::from("gui_config.json")
}

/// Loads [`GuiConfig`] from disk, falling back to defaults if missing or corrupted.
#[must_use]
pub fn load_from_path(path: &Path) -> GuiConfig {
    let Ok(text) = fs::read_to_string(path) else {
        return GuiConfig::default();
    };
    let mut cfg: GuiConfig = serde_json::from_str(&text).unwrap_or_default();
    if cfg.host.token.trim().is_empty() {
        cfg.host.token = generate_access_token();
    }
    cfg
}

/// Saves [`GuiConfig`] as pretty JSON, blanking tokens for devices with `remember_token == false`.
///
/// # Errors
/// Returns an error if creating parent directories, serializing JSON, or writing the file fails.
pub fn save_to_path(path: &Path, cfg: &GuiConfig) -> Result<()> {
    let mut sanitized = cfg.clone();
    for dev in &mut sanitized.devices {
        if !dev.remember_token {
            dev.token.clear();
        }
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).context("create GUI config directory")?;
    }
    let json = serde_json::to_string_pretty(&sanitized).context("serialize GUI config")?;
    fs::write(path, json).context("write GUI config file")?;
    Ok(())
}

/// Returns `true` if `ip` is a usable local LAN/host IPv4 address (excluding loopback,
/// link-local, unspecified, and RFC 2544 / proxy FakeIP `198.18.0.0/15` ranges).
#[must_use]
pub const fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_fake_ip = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local() && !is_fake_ip
}

/// Detects the preferred local LAN IPv4 address without sending network traffic.
#[must_use]
pub fn detect_local_ipv4() -> Ipv4Addr {
    #[cfg(target_os = "windows")]
    if let Some(ip) = crate::win32_net::detect_windows_lan_ipv4() {
        return ip;
    }
    for target in [
        "192.168.1.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "8.8.8.8:80",
    ] {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if sock.connect(target).is_err() {
            continue;
        }
        if let Ok(addr) = sock.local_addr()
            && let std::net::IpAddr::V4(v4) = addr.ip()
            && is_usable_lan_ipv4(v4)
        {
            return v4;
        }
    }
    Ipv4Addr::LOCALHOST
}

/// Generates a random 9-character access token formatted as `XXX-XXX-XXX` using OS CSPRNG.
#[must_use]
pub fn generate_access_token() -> String {
    let rng = SystemRandom::new();
    let mut buf = [0u8; 9];
    if rng.fill(&mut buf).is_err() {
        return "RDX-DEV-001".to_owned();
    }
    let mut out = String::with_capacity(11);
    for (idx, byte) in buf.iter().enumerate() {
        if idx == 3 || idx == 6 {
            out.push('-');
        }
        let pick = usize::from(*byte) % TOKEN_ALPHABET.len();
        out.push(TOKEN_ALPHABET[pick] as char);
    }
    out
}

/// Returns the current Unix epoch time in seconds.
#[must_use]
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Formats epoch seconds as UTC `HH:MM:SS` for compact log timestamps.
#[must_use]
pub fn format_hms(epoch_secs: u64) -> String {
    let sec_of_day = epoch_secs % 86_400;
    let hours = sec_of_day / 3_600;
    let mins = (sec_of_day % 3_600) / 60;
    let secs = sec_of_day % 60;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_access_token_matches_expected_format() {
        let t1 = generate_access_token();
        let t2 = generate_access_token();
        assert_eq!(t1.len(), 11);
        assert_eq!(t1.as_bytes()[3], b'-');
        assert_eq!(t1.as_bytes()[7], b'-');
        assert_ne!(t1, t2);
    }

    #[test]
    fn save_and_load_redacts_unremembered_device_token() {
        let dir = std::env::temp_dir().join(format!("rdx_gui_cfg_{}", unix_now_secs()));
        let path = dir.join("gui_config.json");
        let mut cfg = GuiConfig::default();
        cfg.upsert_device(DeviceProfile {
            id: "dev-1".to_owned(),
            name: "Office".to_owned(),
            address: "192.168.1.5:9443".to_owned(),
            token: "SECRET-1".to_owned(),
            remember_token: false,
            cert_fingerprint: String::new(),
            insecure: true,
            codec: CodecChoice::Hevc,
            vsync: false,
            audio_enabled: true,
            last_used_unix: 100,
        });
        save_to_path(&path, &cfg).unwrap();
        let loaded = load_from_path(&path);
        assert_eq!(loaded.devices.len(), 1);
        assert!(loaded.devices[0].token.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_corrupt_json_falls_back_to_default() {
        let dir = std::env::temp_dir().join("rdx_gui_cfg_corrupt");
        let path = dir.join("bad.json");
        let _ = fs::create_dir_all(&dir);
        fs::write(&path, "{not valid json").unwrap();
        let cfg = load_from_path(&path);
        assert_eq!(cfg.version, 1);
        assert!(!cfg.host.token.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_usable_lan_ipv4_rejects_fakeip_and_link_local() {
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 19, 10, 5)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(169, 254, 1, 2)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 1, 100)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(10, 20, 30, 40)));
    }
}
