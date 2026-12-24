//! Normalized mouse and hardware scan-code keyboard input events.

use bytes::{BufMut, BytesMut};

use crate::ProtocolError;
use crate::wire::ByteReader;

/// Mouse button identifiers carried by [`InputEvent::MouseButton`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MouseButton {
    /// Primary left mouse button.
    Left = 1,
    /// Secondary right mouse button.
    Right = 2,
    /// Middle wheel button.
    Middle = 3,
    /// First auxiliary side button.
    X1 = 4,
    /// Second auxiliary side button.
    X2 = 5,
}

impl MouseButton {
    /// Returns the wire-format tag byte.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire-format tag byte.
    ///
    /// # Errors
    /// Returns [`ProtocolError::UnknownEnumTag`] if `tag` is unrecognized.
    pub const fn try_from_u8(tag: u8) -> Result<Self, ProtocolError> {
        match tag {
            1 => Ok(Self::Left),
            2 => Ok(Self::Right),
            3 => Ok(Self::Middle),
            4 => Ok(Self::X1),
            5 => Ok(Self::X2),
            _ => Err(ProtocolError::UnknownEnumTag {
                field: "mouse_button",
                tag,
            }),
        }
    }
}

/// Platform-neutral input event transmitted from client to host over the control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Pointer move using DPI-independent normalized coordinates (`0..=65535`).
    MouseMove {
        /// Normalized horizontal coordinate.
        x_norm: u16,
        /// Normalized vertical coordinate.
        y_norm: u16,
    },
    /// Mouse button press or release.
    MouseButton {
        /// Button identifier.
        button: MouseButton,
        /// `true` for button down, `false` for button up.
        pressed: bool,
    },
    /// Horizontal and vertical scroll wheel delta.
    MouseWheel {
        /// Horizontal delta (positive scrolls right).
        delta_x: i16,
        /// Vertical delta (positive scrolls up).
        delta_y: i16,
    },
    /// Physical keyboard scan-code event (independent of client IME / layout).
    Keyboard {
        /// Hardware scan code.
        scancode: u16,
        /// `true` for E0-prefixed extended keys.
        extended: bool,
        /// `true` for key down, `false` for key up.
        pressed: bool,
    },
    /// Releases all currently held keys and mouse buttons on focus loss or disconnect.
    ReleaseAllInputs,
}

impl InputEvent {
    pub(crate) fn encode_into(&self, dst: &mut BytesMut) {
        match *self {
            Self::MouseMove { x_norm, y_norm } => {
                dst.put_u8(1);
                dst.put_u16(x_norm);
                dst.put_u16(y_norm);
            }
            Self::MouseButton { button, pressed } => {
                dst.put_u8(2);
                dst.put_u8(button.as_u8());
                dst.put_u8(u8::from(pressed));
            }
            Self::MouseWheel { delta_x, delta_y } => {
                dst.put_u8(3);
                dst.put_i16(delta_x);
                dst.put_i16(delta_y);
            }
            Self::Keyboard {
                scancode,
                extended,
                pressed,
            } => {
                dst.put_u8(4);
                dst.put_u16(scancode);
                dst.put_u8(u8::from(extended));
                dst.put_u8(u8::from(pressed));
            }
            Self::ReleaseAllInputs => {
                dst.put_u8(5);
            }
        }
    }

    pub(crate) fn decode(reader: &mut ByteReader<'_>) -> Result<Self, ProtocolError> {
        match reader.read_u8()? {
            1 => Ok(Self::MouseMove {
                x_norm: reader.read_u16()?,
                y_norm: reader.read_u16()?,
            }),
            2 => Ok(Self::MouseButton {
                button: MouseButton::try_from_u8(reader.read_u8()?)?,
                pressed: reader.read_bool("button_pressed")?,
            }),
            3 => Ok(Self::MouseWheel {
                delta_x: reader.read_i16()?,
                delta_y: reader.read_i16()?,
            }),
            4 => Ok(Self::Keyboard {
                scancode: reader.read_u16()?,
                extended: reader.read_bool("key_extended")?,
                pressed: reader.read_bool("key_pressed")?,
            }),
            5 => Ok(Self::ReleaseAllInputs),
            tag => Err(ProtocolError::UnknownEnumTag {
                field: "input_event_kind",
                tag,
            }),
        }
    }
}
