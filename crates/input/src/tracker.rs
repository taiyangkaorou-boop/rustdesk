//! Held keyboard and mouse-button state tracker preventing stuck modifiers on disconnect.

use std::collections::BTreeSet;

use protocol::{InputEvent, MouseButton};

/// Physical key identity combining scan code and E0 extended flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HeldKey {
    /// Hardware scan code.
    pub scancode: u16,
    /// `true` for E0-prefixed extended keys.
    pub extended: bool,
}

/// Tracks currently pressed keys and mouse buttons so sessions can release everything cleanly.
#[derive(Debug, Default)]
pub struct InputStateTracker {
    held_keys: BTreeSet<HeldKey>,
    held_buttons: [bool; 5],
}

impl InputStateTracker {
    /// Creates an empty tracker with no held keys or buttons.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            held_keys: BTreeSet::new(),
            held_buttons: [false; 5],
        }
    }

    /// Updates held state from an incoming [`InputEvent`].
    pub fn record(&mut self, event: InputEvent) {
        match event {
            InputEvent::Keyboard {
                scancode,
                extended,
                pressed,
            } => {
                let key = HeldKey { scancode, extended };
                if pressed {
                    self.held_keys.insert(key);
                } else {
                    self.held_keys.remove(&key);
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                if let Some(slot) = self.held_buttons.get_mut(button_index(button)) {
                    *slot = pressed;
                }
            }
            InputEvent::ReleaseAllInputs => {
                self.held_keys.clear();
                self.held_buttons = [false; 5];
            }
            InputEvent::MouseMove { .. } | InputEvent::MouseWheel { .. } => {}
        }
    }

    /// Returns the number of currently held keyboard keys.
    #[must_use]
    pub fn held_key_count(&self) -> usize {
        self.held_keys.len()
    }

    /// Returns the number of currently held mouse buttons.
    #[must_use]
    pub fn held_button_count(&self) -> usize {
        self.held_buttons.iter().filter(|pressed| **pressed).count()
    }

    /// Clears all tracked state and returns synthetic release events for every held key/button.
    pub fn drain_release_events(&mut self) -> Vec<InputEvent> {
        let mut events = Vec::with_capacity(self.held_keys.len() + self.held_button_count());
        for key in std::mem::take(&mut self.held_keys) {
            events.push(InputEvent::Keyboard {
                scancode: key.scancode,
                extended: key.extended,
                pressed: false,
            });
        }
        const ALL_BUTTONS: [MouseButton; 5] = [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ];
        for (idx, button) in ALL_BUTTONS.into_iter().enumerate() {
            if self.held_buttons[idx] {
                self.held_buttons[idx] = false;
                events.push(InputEvent::MouseButton {
                    button,
                    pressed: false,
                });
            }
        }
        events
    }
}

const fn button_index(button: MouseButton) -> usize {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::X1 => 3,
        MouseButton::X2 => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_drains_held_keys_and_buttons_once() {
        let mut tracker = InputStateTracker::new();
        tracker.record(InputEvent::Keyboard {
            scancode: 0x1D,
            extended: false,
            pressed: true,
        });
        tracker.record(InputEvent::Keyboard {
            scancode: 0x1D,
            extended: false,
            pressed: true,
        });
        tracker.record(InputEvent::Keyboard {
            scancode: 0x48,
            extended: true,
            pressed: true,
        });
        tracker.record(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        assert_eq!(tracker.held_key_count(), 2);
        assert_eq!(tracker.held_button_count(), 1);

        let releases = tracker.drain_release_events();
        assert_eq!(releases.len(), 3);
        assert_eq!(tracker.held_key_count(), 0);
        assert_eq!(tracker.held_button_count(), 0);
        assert!(tracker.drain_release_events().is_empty());
    }
}
