// SPDX-License-Identifier: GPL-2.0-or-later
//! Changing the profile from the controller: Guide held, then another
//! button pressed. Works on the buttons as pressed, before the button map.
//!
//! Games and Steam act on Guide, so it is held back until it is clear what
//! it is for: with the profile button they see neither of the two; with any
//! other button, after [`GuideWait::Press`] or let go alone, they get it.
//! Let go alone it was never shown, so it is then shown as pressed for
//! [`GuideWait::Release`], long enough for a game that looks once per frame.
//!
//! The controller sends Guide in a message of its own, so of two buttons
//! pressed together either can come first. Guide that follows the profile
//! button within [`GuideWait::Together`] counts as pressed with it. Games
//! have seen the profile button by then, and it is let go for them.

use core::time::Duration;

use crate::remap::BUTTONS;

/// Guide's index in [`BUTTONS`].
pub const GUIDE: usize = 8;

/// What a held back Guide button waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuideWait {
    /// Held: is it for the profile, or for the game?
    Press,
    /// Was let go: shown as pressed for a moment.
    Release,
    /// Not held yet: the profile button was just pressed.
    Together,
}

impl GuideWait {
    /// How long, from when [`crate::Gamepad::guide_wait`] first says so
    /// until [`crate::Gamepad::guide_due`].
    pub const fn time(self) -> Duration {
        Duration::from_millis(match self {
            Self::Press => 500,
            Self::Release => 50,
            Self::Together => 100,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Guide {
    /// Not held, or passed on as it is.
    #[default]
    Plain,
    /// Held and not shown.
    Waiting,
    /// It changed the profile: not shown until it is let go.
    Used,
    /// Not held any more and shown.
    Tap,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Chord {
    button: Option<usize>,
    guide: Guide,
    /// The buttons as last seen, a bit per index.
    before: u32,
    /// The profile button is held since it changed the profile: not shown.
    eaten: bool,
    /// The profile button is held and was pressed just now, without Guide.
    fresh: bool,
    wanted: bool,
}

const GUIDE_BIT: u32 = 1 << GUIDE;

impl Chord {
    pub const NONE: Self = Self {
        button: None,
        guide: Guide::Plain,
        before: 0,
        eaten: false,
        fresh: false,
        wanted: false,
    };

    /// Use `button`; Guide itself and an unknown one count as none.
    pub fn set_button(&mut self, button: Option<usize>) {
        let button = button.filter(|&b| b < BUTTONS.len() && b != GUIDE);
        if button != self.button {
            // What is held now is shown from here on.
            *self = Self {
                button,
                before: self.before,
                wanted: self.wanted,
                ..Self::NONE
            };
        }
    }

    /// Nothing is held any more, and nothing is to be shown.
    pub fn reset(&mut self) {
        *self = Self {
            button: self.button,
            ..Self::NONE
        };
    }

    /// The buttons to show for those `pressed`. Asked again with the same
    /// ones it answers the same.
    pub fn shown(&mut self, pressed: u32) -> u32 {
        let new = pressed & !self.before;
        self.before = pressed;
        let Some(button) = self.button else {
            return pressed;
        };
        let button = 1 << button;
        let guide = pressed & GUIDE_BIT != 0;
        if pressed & button == 0 {
            self.eaten = false;
            self.fresh = false;
        } else if new & button != 0 {
            self.fresh = self.guide != Guide::Tap;
        }
        if new & GUIDE_BIT != 0 && self.fresh {
            self.wanted = true;
            self.eaten = true;
            self.guide = Guide::Used;
        } else if new & GUIDE_BIT != 0 {
            // With the profile button held for longer, Guide is a game's.
            self.guide = if pressed & button == 0 && self.guide != Guide::Tap {
                Guide::Waiting
            } else {
                Guide::Plain
            };
        } else if guide && new & button != 0 {
            self.wanted = true;
            self.eaten = true;
            if self.guide == Guide::Waiting {
                self.guide = Guide::Used;
            }
        } else if guide && self.guide == Guide::Waiting && new != 0 {
            self.guide = Guide::Plain;
        } else if !guide {
            self.guide = match self.guide {
                Guide::Waiting | Guide::Tap => Guide::Tap,
                Guide::Used | Guide::Plain => Guide::Plain,
            };
        }
        self.fresh &= !guide;
        let mut shown = pressed;
        if self.eaten {
            shown &= !button;
        }
        match self.guide {
            Guide::Plain => {}
            Guide::Waiting | Guide::Used => shown &= !GUIDE_BIT,
            Guide::Tap => shown |= GUIDE_BIT,
        }
        shown
    }

    pub const fn wait(&self) -> Option<GuideWait> {
        match self.guide {
            Guide::Waiting => Some(GuideWait::Press),
            Guide::Tap => Some(GuideWait::Release),
            Guide::Plain | Guide::Used if self.fresh => Some(GuideWait::Together),
            Guide::Plain | Guide::Used => None,
        }
    }

    /// The time of [`Self::wait`] is over.
    pub fn due(&mut self) {
        match self.wait() {
            Some(GuideWait::Together) => self.fresh = false,
            Some(_) => self.guide = Guide::Plain,
            None => {}
        }
    }

    pub fn take_wanted(&mut self) -> bool {
        core::mem::take(&mut self.wanted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u32 = 1;
    const VIEW: usize = 6;
    const V: u32 = 1 << VIEW;
    const G: u32 = GUIDE_BIT;

    fn chord() -> Chord {
        let mut chord = Chord::NONE;
        chord.set_button(Some(VIEW));
        chord
    }

    #[test]
    fn guide_is_where_the_table_has_it() {
        assert_eq!(BUTTONS[GUIDE].0, "guide");
        assert_eq!(BUTTONS[VIEW].0, "view");
    }

    #[test]
    fn without_a_button_everything_passes() {
        let mut c = Chord::NONE;
        for button in [Some(GUIDE), Some(BUTTONS.len()), None] {
            c.set_button(button);
            for pressed in [G, G | V, V, 0] {
                assert_eq!(c.shown(pressed), pressed);
                assert_eq!(c.wait(), None);
            }
            assert!(!c.take_wanted());
        }
    }

    #[test]
    fn changes_the_profile_unseen() {
        let mut c = chord();
        assert_eq!(c.shown(G), 0);
        assert_eq!(c.wait(), Some(GuideWait::Press));
        assert_eq!(c.shown(G | V), 0);
        assert_eq!(c.wait(), None);
        assert!(c.take_wanted());
        assert!(!c.take_wanted(), "once");
        assert_eq!(c.shown(G | V), 0);
        assert!(!c.take_wanted(), "held is not pressed again");
        // Guide stays held: the next press is the next profile, and a game's
        // buttons still work.
        assert_eq!(c.shown(G | A), A);
        assert_eq!(c.shown(G | V | A), A);
        assert!(c.take_wanted());
        // Whichever is let go first.
        assert_eq!(c.shown(V), 0);
        assert_eq!(c.shown(0), 0);
        assert_eq!(c.wait(), None);
        // Alone it is a button like the others.
        assert_eq!(c.shown(V), V);
        assert!(!c.take_wanted());
    }

    #[test]
    fn guide_alone_is_a_tap() {
        let mut c = chord();
        assert_eq!(c.shown(G), 0);
        assert_eq!(c.shown(0), G);
        assert_eq!(c.wait(), Some(GuideWait::Release));
        assert_eq!(c.shown(A), A | G, "other input goes on meanwhile");
        c.due();
        assert_eq!(c.shown(A), A);
        assert_eq!(c.wait(), None);
        // Pressed again before the tap ended.
        c.shown(G);
        c.shown(0);
        assert_eq!(c.shown(G), G);
        assert_eq!(c.wait(), None);
        assert_eq!(c.shown(0), 0);
    }

    #[test]
    fn guide_for_a_game() {
        // With another button.
        let mut c = chord();
        assert_eq!(c.shown(G), 0);
        assert_eq!(c.shown(G | A), G | A);
        assert_eq!(c.shown(0), 0);
        // Held for long; the profile button still works then.
        assert_eq!(c.shown(G), 0);
        c.due();
        assert_eq!(c.shown(G), G);
        assert_eq!(c.shown(G | V), G);
        assert!(c.take_wanted());
        assert_eq!(c.shown(0), 0);
        // A button held before does not count as pressed with it.
        assert_eq!(c.shown(A), A);
        assert_eq!(c.shown(A | G), A);
        assert_eq!(c.shown(A), A | G);
        c.due();
        assert_eq!(c.shown(0), 0);
        // The profile button held before: both are the game's.
        assert_eq!(c.shown(V), V);
        c.due();
        assert_eq!(c.shown(V | G), V | G);
        assert!(!c.take_wanted());
    }

    #[test]
    fn pressed_together() {
        // The profile button came first, by a moment.
        let mut c = chord();
        assert_eq!(c.shown(V), V);
        assert_eq!(c.wait(), Some(GuideWait::Together));
        assert_eq!(c.shown(V | A), V | A, "other input goes on meanwhile");
        assert_eq!(c.shown(V | A | G), A, "let go for games, without Guide");
        assert_eq!(c.wait(), None);
        assert!(c.take_wanted());
        assert_eq!(c.shown(V | G), 0);
        assert!(!c.take_wanted(), "once");
        // Guide stays held: the next press is the next profile.
        assert_eq!(c.shown(G), 0);
        assert_eq!(c.shown(G | V), 0);
        assert!(c.take_wanted());
        assert_eq!(c.shown(V), 0);
        assert_eq!(c.wait(), None);
        assert_eq!(c.shown(0), 0);
        // Both in one report.
        assert_eq!(c.shown(G | V), 0);
        assert!(c.take_wanted());
        assert_eq!(c.shown(0), 0);
        // Let go before Guide came, it was a press of its own.
        assert_eq!(c.shown(V), V);
        assert_eq!(c.shown(0), 0);
        assert_eq!(c.wait(), None);
        assert_eq!(c.shown(G), 0);
        assert_eq!(c.wait(), Some(GuideWait::Press));
        assert!(!c.take_wanted());
    }

    #[test]
    fn changed_or_let_go_in_between() {
        let mut c = chord();
        c.shown(G);
        c.set_button(Some(VIEW));
        assert_eq!(c.shown(G), 0, "the same button changes nothing");
        c.set_button(None);
        assert_eq!(c.shown(G), G);
        assert_eq!(c.shown(0), 0);
        let mut c = chord();
        c.shown(G);
        c.reset();
        assert_eq!(c.shown(0), 0, "no tap from a controller that left");
        assert_eq!(c.wait(), None);
    }

    /// Whatever is pressed: with everything let go and the time over,
    /// nothing stays shown.
    #[test]
    fn nothing_sticks() {
        for seed in 1..2000u32 {
            let mut c = chord();
            let mut x = seed;
            for _ in 0..12 {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let bits = x >> 24;
                let pick = |n: u32, bit: u32| if bits & (1 << n) == 0 { 0 } else { bit };
                let pressed = pick(0, G) | pick(1, V) | pick(2, A);
                let shown = c.shown(pressed);
                assert_eq!(shown & A, pressed & A);
                assert_eq!(c.shown(pressed), shown, "asked again");
                if bits & 8 != 0 {
                    c.due();
                }
            }
            c.shown(0);
            c.due();
            assert_eq!(c.shown(0), 0);
            assert_eq!(c.wait(), None);
        }
    }
}
