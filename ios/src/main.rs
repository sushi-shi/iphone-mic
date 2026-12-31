//! iPhone side of iphone-mic. One app, three ways out of the phone:
//!
//! - USB: mic → TCP server on port 50505, tunnelled over Lightning by usbmuxd
//!   to the Linux daemon (also reachable over Wi-Fi).
//! - Jack: mic → headphone output → cable → PC line-in.
//! - Bluetooth: mic → A2DP output → PC acting as a Bluetooth speaker.
//!
//! Next to any of these, the camera: H.264 → TCP server on port 50506, tunnelled
//! the same way, to the daemon's virtual webcam.

#[cfg(target_os = "ios")]
mod app;
#[cfg(target_os = "ios")]
mod audio;
#[cfg(target_os = "ios")]
mod camera;
#[cfg(target_os = "ios")]
mod panel;
#[cfg(target_os = "ios")]
mod server;

#[cfg(target_os = "ios")]
fn main() {
    app::run();
}

#[cfg(not(target_os = "ios"))]
fn main() {
    eprintln!("the iPhone app only builds for aarch64-apple-ios (see `just ipa`)");
    std::process::exit(1);
}
