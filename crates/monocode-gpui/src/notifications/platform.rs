//! OS bridge. Call initialization and Dock updates on the UI thread. All other
//! results are channels so authorization/dispatch never block the UI thread;
//! the UI awaits them.

use std::sync::mpsc::{self, Receiver};

use super::delivery::{Permission, Target};

pub struct Notification {
    pub tag: String,
    pub subtitle: String,
    pub body: String,
    pub sound: bool,
}

#[cfg(target_os = "macos")]
#[path = "platform_macos.rs"]
mod implementation;

#[cfg(target_os = "macos")]
pub use implementation::*;

#[cfg(not(target_os = "macos"))]
pub fn initialize() -> bool {
    false
}
#[cfg(not(target_os = "macos"))]
pub fn permission() -> async_channel::Receiver<Permission> {
    resolved_async(Permission::Unsupported)
}
#[cfg(not(target_os = "macos"))]
pub fn request_permission() -> async_channel::Receiver<Permission> {
    permission()
}
#[cfg(not(target_os = "macos"))]
pub fn show(_: Notification) -> Receiver<Result<(), String>> {
    resolved(Err(
        "Native notifications are unavailable on this platform".into()
    ))
}
#[cfg(not(target_os = "macos"))]
pub fn clicks_received() -> async_channel::Receiver<Target> {
    async_channel::unbounded().1
}
#[cfg(not(target_os = "macos"))]
pub fn request_badge_authorization() -> Option<async_channel::Receiver<Permission>> {
    None
}
#[cfg(not(target_os = "macos"))]
pub fn set_dock_badge(_: usize) {}
#[cfg(not(target_os = "macos"))]
pub fn idle_seconds() -> Option<f64> {
    None
}
#[cfg(not(target_os = "macos"))]
pub fn screen_locked() -> bool {
    false
}
#[cfg(not(target_os = "macos"))]
pub fn dismiss(_: &str) {}
#[cfg(not(target_os = "macos"))]
pub fn open_settings() -> Result<(), String> {
    Err("Notification settings are unavailable on this platform".into())
}

fn resolved_async<T>(value: T) -> async_channel::Receiver<T> {
    let (sender, receiver) = async_channel::unbounded();
    let _ = sender.try_send(value);
    receiver
}

fn resolved<T>(value: T) -> Receiver<T> {
    let (sender, receiver) = mpsc::channel();
    let _ = sender.send(value);
    receiver
}
