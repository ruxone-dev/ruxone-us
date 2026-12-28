// SPDX-License-Identifier: GPL-2.0-or-later
//! Button remapping of a gamepad: every button or paddle can send another
//! button's key, or nothing. The default map is an exact identity, so a
//! controller without a map sends what it sent before remapping existed.
//!
//! Remapping works on the buttons of the decoded report, before the keys
//! and the D-pad hat are formed. Several buttons may send the same key: it
//! is held while any of them is. The D-pad directions take part like
//! buttons and still come out as the hat axes. The sticks and the
//! triggers are not remapped. The paddle names follow mainline `xpad`: P1 upper right
//! (`BTN_GRIPR`), P2 lower right (`BTN_GRIPR2`), P3 upper left
//! (`BTN_GRIPL`), P4 lower left (`BTN_GRIPL2`).

use crate::{
    BTN_A, BTN_B, BTN_GRIPL, BTN_GRIPL2, BTN_GRIPR, BTN_GRIPR2, BTN_MODE, BTN_SELECT, BTN_START,
    BTN_THUMBL, BTN_THUMBR, BTN_TL, BTN_TR, BTN_X, BTN_Y, KEY_RECORD,
};

/// Buttons that can be remapped: name as apps and the settings file use
/// it, and the key it sends by default ([`DPAD`] for a D-pad direction,
/// which sends the hat axes).
pub const BUTTONS: [(&str, u16); 20] = [
    ("a", BTN_A),
    ("b", BTN_B),
    ("x", BTN_X),
    ("y", BTN_Y),
    ("lb", BTN_TL),
    ("rb", BTN_TR),
    ("view", BTN_SELECT),
    ("menu", BTN_START),
    ("guide", BTN_MODE),
    ("ls", BTN_THUMBL),
    ("rs", BTN_THUMBR),
    ("share", KEY_RECORD),
    ("p1", BTN_GRIPR),
    ("p2", BTN_GRIPR2),
    ("p3", BTN_GRIPL),
    ("p4", BTN_GRIPL2),
    ("up", DPAD),
    ("down", DPAD),
    ("left", DPAD),
    ("right", DPAD),
];

/// The "key" of a D-pad direction in [`BUTTONS`]: it sends the hat axes.
pub const DPAD: u16 = 0;

/// Index of the first D-pad direction in [`BUTTONS`] (up, down, left,
/// right follow).
pub const DPAD_FIRST: usize = 16;

/// The value that switches a button off.
pub const OFF: &str = "off";

const OFF_INDEX: u8 = u8::MAX;

/// Index of a button in [`BUTTONS`] by name.
pub fn button(name: &str) -> Option<usize> {
    BUTTONS.iter().position(|(n, _)| *n == name)
}

/// What each button sends: another button's key, or nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ButtonMap {
    /// Per button, the index of the button whose key it sends, or
    /// `OFF_INDEX`.
    targets: [u8; BUTTONS.len()],
}

impl ButtonMap {
    /// Every button sends its own key.
    pub const IDENTITY: Self = {
        let mut targets = [0; BUTTONS.len()];
        let mut i = 0;
        while i < BUTTONS.len() {
            targets[i] = i as u8;
            i += 1;
        }
        Self { targets }
    };

    pub fn is_identity(&self) -> bool {
        *self == Self::IDENTITY
    }

    /// Where button `index` goes: `Some(target)` or `None` when it is off.
    pub fn target(&self, index: usize) -> Option<usize> {
        let t = *self.targets.get(index)?;
        (t != OFF_INDEX).then_some(usize::from(t))
    }

    /// Send button `target`'s key from button `index` (`None`: nothing).
    /// Indices out of range change nothing.
    pub fn set(&mut self, index: usize, target: Option<usize>) {
        let value = match target {
            Some(t) if t < BUTTONS.len() => t as u8,
            Some(_) => return,
            None => OFF_INDEX,
        };
        if let Some(slot) = self.targets.get_mut(index) {
            *slot = value;
        }
    }

    /// The name of what button `index` sends: a button name or [`OFF`].
    pub fn target_name(&self, index: usize) -> &'static str {
        match self.target(index) {
            Some(t) => BUTTONS[t].0,
            None => OFF,
        }
    }

    /// Set from names: `source` to a button name or [`OFF`]; `false` if
    /// either name is unknown.
    pub fn set_by_name(&mut self, source: &str, target: &str) -> bool {
        let Some(index) = button(source) else {
            return false;
        };
        let target = if target == OFF {
            None
        } else {
            match button(target) {
                Some(t) => Some(t),
                None => return false,
            }
        };
        self.set(index, target);
        true
    }

    /// The keys held by the pressed buttons `pressed` (bit per [`BUTTONS`]
    /// index). `available` (same bits) are the keys the input device has:
    /// a button mapped to a key the device lacks sends its own key.
    pub fn apply(&self, pressed: u32, available: u32) -> u32 {
        let mut out = 0;
        for index in 0..BUTTONS.len() {
            if pressed & (1 << index) == 0 {
                continue;
            }
            match self.target(index) {
                Some(t) if available & (1 << t) != 0 => out |= 1 << t,
                Some(_) => out |= 1 << index,
                None => {}
            }
        }
        out
    }
}

impl Default for ButtonMap {
    fn default() -> Self {
        Self::IDENTITY
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ALL: u32 = (1 << BUTTONS.len()) - 1;

    #[test]
    fn identity_sends_every_button_as_it_is() {
        let map = ButtonMap::default();
        assert!(map.is_identity());
        for pressed in [0, 1, 0b1010, 0x8001, ALL] {
            assert_eq!(map.apply(pressed, ALL), pressed);
        }
        for (i, (name, _)) in BUTTONS.iter().enumerate() {
            assert_eq!(map.target_name(i), *name);
        }
    }

    #[test]
    fn swap_off_and_shared_targets() {
        let a = button("a").unwrap();
        let b = button("b").unwrap();
        let p1 = button("p1").unwrap();
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("a", "b"));
        assert!(map.set_by_name("b", "a"));
        assert!(map.set_by_name("p1", "a"));
        assert!(map.set_by_name("x", OFF));
        assert!(!map.set_by_name("z", "a"));
        assert!(!map.set_by_name("a", "z"));
        assert_eq!(map.target_name(button("x").unwrap()), OFF);
        assert_eq!(map.apply(1 << a, ALL), 1 << b);
        assert_eq!(map.apply(1 << b, ALL), 1 << a);
        // P1 and B both send A: held while either is.
        assert_eq!(map.apply(1 << p1 | 1 << b, ALL), 1 << a);
        assert_eq!(map.apply(1 << button("x").unwrap(), ALL), 0);
        assert!(!map.is_identity());
    }

    #[test]
    fn missing_target_key_keeps_the_button() {
        let mut map = ButtonMap::default();
        assert!(map.set_by_name("a", "p1"));
        let without_paddles = ALL & !(0xf << button("p1").unwrap());
        let a = button("a").unwrap();
        assert_eq!(map.apply(1 << a, without_paddles), 1 << a);
        assert_eq!(map.apply(1 << a, ALL), 1 << button("p1").unwrap());
    }

    #[test]
    fn out_of_range_changes_nothing() {
        let mut map = ButtonMap::default();
        map.set(99, Some(0));
        map.set(0, Some(99));
        assert!(map.is_identity());
        assert_eq!(map.target(99), None);
    }
}
