// SPDX-License-Identifier: GPL-2.0-or-later
//! The ruxone-us runtime: everything between the receiver and the
//! input devices that the `ruxone-usd` daemon and the `ruxone-dev`
//! developer tool share. Moved from ruxone-dev, where it was developed and
//! run on hardware.
//!
//! - [`log`]: private debug log, console and status lines.
//! - [`device`]: the receiver over USB, confirmed MCU commands, firmware load.
//! - [`gip`]: the host side of GIP for one controller.
//! - [`identity`]: stable controller IDs from the GIP serial.
//! - [`runtime`]: the session (xone's event handlers), pads, event loop,
//!   cleanup.

pub mod audio;
mod channel;
pub mod control;
pub mod device;
pub mod gip;
pub mod identity;
mod idle;
mod light;
pub mod log;
pub mod power;
pub mod runtime;

pub use log::{Console, Log, SharedLog};
pub use runtime::{Link, Owned, Pad, Session};
