//! The account's session and the host's power actions — lock, log out, suspend, hibernate, reboot, power
//! off, keep awake — as a Yoke Plugin.
//!
//! `logind` speaks to systemd-logind and knows nothing of Yoke; `plugin` is the Plugin around it.

pub mod logind;
pub mod plugin;
