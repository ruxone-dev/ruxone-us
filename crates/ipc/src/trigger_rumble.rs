// SPDX-License-Identifier: GPL-2.0-or-later
//! Which controllers play a game's rumble on their triggers too: the file
//! `controller-trigger-rumble`, changed with `SetTriggerRumble`.

crate::switches::store! {
    /// Cheap to clone; every clone sees the same settings.
    TriggerRumble, "controller-trigger-rumble", "ruxone trigger rumble v1"
}
