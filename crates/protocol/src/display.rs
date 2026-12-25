//! Multi-monitor enumeration metadata carried over the reliable control channel.

use bytes::{BufMut, BytesMut};

use crate::ProtocolError;
use crate::wire::ByteReader;

/// Maximum number of monitors carried in a single [`crate::ControlMessage::MonitorList`].
pub const MAX_MONITORS: usize = 16;

/// Maximum UTF-8 byte length of a monitor device name.
pub const MAX_MONITOR_NAME_BYTES: usize = 64;

/// Geometry, DPI, and identity metadata for a single host display output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    /// Zero-based DXGI output identifier.
    pub monitor_id: u32,
    /// Virtual-desktop left pixel offset (may be negative).
    pub left: i32,
    /// Virtual-desktop top pixel offset (may be negative).
    pub top: i32,
    /// Monitor width in physical pixels.
    pub width: u32,
    /// Monitor height in physical pixels.
    pub height: u32,
    /// Horizontal effective DPI (96 = 100%).
    pub dpi_x: u16,
    /// Vertical effective DPI (96 = 100%).
    pub dpi_y: u16,
    /// Nominal refresh rate in Hertz.
    pub refresh_hz: u16,
    /// `true` for the primary desktop monitor.
    pub is_primary: bool,
    /// Short device/friendly name (bounded by [`MAX_MONITOR_NAME_BYTES`]).
    pub name: String,
}

pub(crate) fn encode_monitor_list(
    monitors: &[MonitorInfo],
    dst: &mut BytesMut,
) -> Result<(), ProtocolError> {
    if monitors.len() > MAX_MONITORS {
        return Err(ProtocolError::PayloadTooLarge {
            size: monitors.len(),
            max: MAX_MONITORS,
        });
    }
    dst.put_u8(monitors.len() as u8);
    for monitor in monitors {
        if monitor.name.len() > MAX_MONITOR_NAME_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                size: monitor.name.len(),
                max: MAX_MONITOR_NAME_BYTES,
            });
        }
        dst.put_u32(monitor.monitor_id);
        dst.put_i32(monitor.left);
        dst.put_i32(monitor.top);
        dst.put_u32(monitor.width);
        dst.put_u32(monitor.height);
        dst.put_u16(monitor.dpi_x);
        dst.put_u16(monitor.dpi_y);
        dst.put_u16(monitor.refresh_hz);
        dst.put_u8(u8::from(monitor.is_primary));
        dst.put_u16(monitor.name.len() as u16);
        dst.put_slice(monitor.name.as_bytes());
    }
    Ok(())
}

pub(crate) fn decode_monitor_list(
    reader: &mut ByteReader<'_>,
) -> Result<Vec<MonitorInfo>, ProtocolError> {
    let count = usize::from(reader.read_u8()?);
    if count > MAX_MONITORS {
        return Err(ProtocolError::PayloadTooLarge {
            size: count,
            max: MAX_MONITORS,
        });
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let monitor_id = reader.read_u32()?;
        let left = reader.read_i32()?;
        let top = reader.read_i32()?;
        let width = reader.read_u32()?;
        let height = reader.read_u32()?;
        let dpi_x = reader.read_u16()?;
        let dpi_y = reader.read_u16()?;
        let refresh_hz = reader.read_u16()?;
        let is_primary = reader.read_bool("monitor_is_primary")?;
        let name = reader.read_string_prefixed_u16("monitor_name", MAX_MONITOR_NAME_BYTES)?;
        out.push(MonitorInfo {
            monitor_id,
            left,
            top,
            width,
            height,
            dpi_x,
            dpi_y,
            refresh_hz,
            is_primary,
            name,
        });
    }
    Ok(out)
}
