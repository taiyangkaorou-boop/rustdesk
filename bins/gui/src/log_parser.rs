//! Bounded log buffer and tracing output parser for `host.exe` and `client.exe`.

use std::collections::VecDeque;
use std::net::SocketAddr;

/// Maximum number of log entries retained in memory to prevent unbounded growth.
pub const DEFAULT_LOG_CAPACITY: usize = 500;

/// Origin process for a log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSource {
    /// Internal GUI wrapper event.
    Gui,
    /// Managed `host.exe` child process.
    Host,
    /// Managed `client.exe` child process with GUI session ID.
    Client(u32),
}

impl LogSource {
    /// Returns a compact display label for the log view.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Gui => "GUI".to_owned(),
            Self::Host => "HOST".to_owned(),
            Self::Client(id) => format!("CLI#{id}"),
        }
    }
}

/// Severity level inferred from a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    /// Diagnostic / debug output.
    Debug,
    /// Informational event.
    Info,
    /// Recoverable warning.
    Warn,
    /// Error event.
    Error,
}

/// Single structured log line stored in [`BoundedLogBuffer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// Display timestamp (`HH:MM:SS`).
    pub timestamp: String,
    /// Process source.
    pub source: LogSource,
    /// Inferred severity.
    pub level: LogLevel,
    /// Plain-text message with ANSI escape sequences removed.
    pub message: String,
}

/// Fixed-capacity ring buffer that drops the oldest log entries when full.
#[derive(Debug, Clone)]
pub struct BoundedLogBuffer {
    entries: VecDeque<LogEntry>,
    capacity: usize,
}

impl Default for BoundedLogBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_LOG_CAPACITY)
    }
}

impl BoundedLogBuffer {
    /// Creates a new buffer retaining at most `capacity` entries (clamped to >= 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            entries: VecDeque::with_capacity(cap),
            capacity: cap,
        }
    }

    /// Appends an entry, evicting the oldest entry if the buffer is at capacity.
    pub fn push(&mut self, entry: LogEntry) {
        if self.entries.len() >= self.capacity {
            let _ = self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    /// Returns the number of retained log entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no entries are currently stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Clears all stored log entries.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Returns a cloned snapshot of all retained entries in chronological order.
    #[must_use]
    pub fn snapshot(&self) -> Vec<LogEntry> {
        self.entries.iter().cloned().collect()
    }
}

/// Structured state transition parsed from `host.exe` stdout/stderr tracing lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostLogEvent {
    /// Host QUIC endpoint is bound and ready to accept connections.
    Listening {
        /// Bound socket address.
        addr: SocketAddr,
        /// Lowercase 64-hex SHA-256 certificate fingerprint.
        cert_fingerprint: String,
    },
    /// STUN probe discovered a public reflexive UDP address.
    ReflexiveAddr(SocketAddr),
    /// A host session ended with an error.
    SessionError(String),
}

/// Strips ANSI CSI escape sequences (e.g. `\x1b[32m`) from a tracing line.
#[must_use]
pub fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for seq_ch in chars.by_ref() {
                if ('@'..='~').contains(&seq_ch) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Infers log severity from standard `tracing_subscriber` output tokens.
#[must_use]
pub fn infer_log_level(line: &str) -> LogLevel {
    let plain = strip_ansi_codes(line);
    if plain.contains(" ERROR ") || plain.starts_with("ERROR") {
        LogLevel::Error
    } else if plain.contains(" WARN ") || plain.starts_with("WARN") {
        LogLevel::Warn
    } else if plain.contains(" DEBUG ")
        || plain.contains(" TRACE ")
        || plain.starts_with("DEBUG")
        || plain.starts_with("TRACE")
    {
        LogLevel::Debug
    } else {
        LogLevel::Info
    }
}

/// Extracts structured runtime events from a `host.exe` tracing log line.
#[must_use]
pub fn parse_host_log_line(raw: &str) -> Option<HostLogEvent> {
    let clean = strip_ansi_codes(raw);
    if clean.contains("host QUIC server listening")
        && let Some(addr_raw) = extract_kv_token(&clean, "addr=")
        && let Ok(addr) = addr_raw.parse::<SocketAddr>()
        && let Some(fp) = extract_kv_token(&clean, "cert_fingerprint=")
    {
        return Some(HostLogEvent::Listening {
            addr,
            cert_fingerprint: fp.to_ascii_lowercase(),
        });
    }
    if clean.contains("STUN discovered reflexive address")
        && let Some(addr_raw) = extract_kv_token(&clean, "reflexive_addr=")
        && let Ok(addr) = addr_raw.parse::<SocketAddr>()
    {
        return Some(HostLogEvent::ReflexiveAddr(addr));
    }
    if clean.contains("host session ended with error") {
        return Some(HostLogEvent::SessionError(clean.trim().to_owned()));
    }
    None
}

fn extract_kv_token<'a>(line: &'a str, key_eq: &str) -> Option<&'a str> {
    let start = line.find(key_eq)? + key_eq.len();
    let tail = line.get(start..)?;
    let trimmed = tail.strip_prefix('"').unwrap_or(tail);
    let end = trimmed
        .find(|c: char| c.is_whitespace() || c == '"')
        .unwrap_or(trimmed.len());
    let val = trimmed.get(..end)?.trim();
    if val.is_empty() { None } else { Some(val) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_and_parse_host_listening_line() {
        let fp = "a1".repeat(32);
        let line = format!(
            "\x1b[2m2026-12-25T05:00:00Z\x1b[0m \x1b[32m INFO\x1b[0m host: host QUIC server listening addr=0.0.0.0:9443 cert_fingerprint={fp}"
        );
        let event = parse_host_log_line(&line).unwrap();
        assert_eq!(
            event,
            HostLogEvent::Listening {
                addr: "0.0.0.0:9443".parse().unwrap(),
                cert_fingerprint: fp,
            }
        );
        assert_eq!(infer_log_level(&line), LogLevel::Info);
    }

    #[test]
    fn parse_host_stun_and_error_lines() {
        let stun_line =
            "INFO host: STUN discovered reflexive address reflexive_addr=198.51.100.4:55123";
        assert_eq!(
            parse_host_log_line(stun_line),
            Some(HostLogEvent::ReflexiveAddr(
                "198.51.100.4:55123".parse().unwrap()
            ))
        );
        let err_line = "WARN host: host session ended with error error=auth failed";
        assert!(matches!(
            parse_host_log_line(err_line),
            Some(HostLogEvent::SessionError(_))
        ));
        assert_eq!(infer_log_level(err_line), LogLevel::Warn);
    }

    #[test]
    fn bounded_log_buffer_evicts_oldest_entries() {
        let mut buf = BoundedLogBuffer::new(2);
        for i in 0..4 {
            buf.push(LogEntry {
                timestamp: format!("00:00:0{i}"),
                source: LogSource::Gui,
                level: LogLevel::Info,
                message: format!("msg-{i}"),
            });
        }
        let snap = buf.snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].message, "msg-2");
        assert_eq!(snap[1].message, "msg-3");
    }
}
