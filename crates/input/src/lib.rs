//! DPI-independent coordinate mapping and remote input injection abstractions.
//!
//! Windows `SendInput` + hardware ScanCode injection will be implemented in milestone M3.

mod error;

pub use error::InputError;
use protocol::InputEvent;

/// Physical-pixel rectangle describing a target monitor or video viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportRect {
    /// Left coordinate in virtual-desktop pixels.
    pub left: i32,
    /// Top coordinate in virtual-desktop pixels.
    pub top: i32,
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
}

impl ViewportRect {
    /// Returns `true` when both width and height are non-zero.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// Boundary trait for injecting normalized mouse and scan-code keyboard events.
pub trait InputInjector {
    /// Injects a single remote input event.
    ///
    /// # Errors
    /// Returns [`InputError`] if the viewport is invalid or the platform API rejects the event.
    fn inject(&mut self, event: InputEvent) -> Result<(), InputError>;

    /// Releases all currently pressed keys and mouse buttons to prevent stuck modifiers.
    ///
    /// # Errors
    /// Returns [`InputError`] if releasing held inputs fails.
    fn release_all(&mut self) -> Result<(), InputError>;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[derive(Default)]
    struct MockInputInjector {
        pressed_keys: BTreeSet<u16>,
    }

    impl InputInjector for MockInputInjector {
        fn inject(&mut self, event: InputEvent) -> Result<(), InputError> {
            if let InputEvent::Keyboard {
                scancode, pressed, ..
            } = event
            {
                if pressed {
                    self.pressed_keys.insert(scancode);
                } else {
                    self.pressed_keys.remove(&scancode);
                }
            }
            Ok(())
        }

        fn release_all(&mut self) -> Result<(), InputError> {
            self.pressed_keys.clear();
            Ok(())
        }
    }

    #[test]
    fn mock_input_injector_releases_all_pressed_keys() {
        let mut injector = MockInputInjector::default();
        injector
            .inject(InputEvent::Keyboard {
                scancode: 0x1D,
                extended: false,
                pressed: true,
            })
            .unwrap();
        assert_eq!(injector.pressed_keys.len(), 1);
        injector.release_all().unwrap();
        assert!(injector.pressed_keys.is_empty());
    }
}
