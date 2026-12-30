//! fip-menubar-light — a player for the FIP webradios in the macOS menu bar.
//!
//! *Light* version: listen to the 13 FIP webradios with display of the current
//! track via the Radio France open API, plus a local like (display only). No
//! downloads, no local playback, no third-party services, unless it is built to
//! also send the likes to a fip-server. An independent project from
//! `fip-menubar` (the full version).

/// `eprintln!`, except that it cannot panic: the terminal the app was started
/// from may be gone, and losing a message must not take a thread down.
macro_rules! log {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod audio;
mod config;
mod i18n;
mod likes;
mod media_keys;
mod metadata;
mod model;
mod server;
mod stations;
mod ui;

/// `User-Agent` sent with every HTTP request (API etiquette).
pub const USER_AGENT: &str = concat!("Fiplet/", env!("CARGO_PKG_VERSION"));

fn main() {
    ui::run();
}
