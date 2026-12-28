// SPDX-License-Identifier: GPL-2.0-or-later
//! On which controllers a Chatpad (a keyboard plugged into the controller)
//! may type: the file `controller-chatpad`, changed with `SetChatpad`. Off for
//! all others, as the radio does not prove who a controller is.

crate::switches::store! {
    /// Cheap to clone; every clone sees the same settings.
    Chatpads, "controller-chatpad", "ruxone chatpads v1"
}
