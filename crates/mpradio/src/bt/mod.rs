//! Bluetooth A2DP sink.

pub mod ring;

use std::sync::mpsc::Sender;

use crate::config::Config;
use crate::engine::{BtLink, Event};

/// Start the Bluetooth side. Returns `None` when Bluetooth is unavailable.
pub fn start(_cfg: &Config, _events: Sender<Event>) -> Option<BtLink> {
    None
}
