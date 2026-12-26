//! What Linux offers ai-auto-desktop: the X11 screen with what changed
//! (DAMAGE), input through XTest, the pointer (XFixes), displays (RandR),
//! windows and the clipboard. Built on Linux only; elsewhere this crate is
//! empty.
#![cfg(target_os = "linux")]

pub mod atspi;
pub mod browser_picker;
pub mod chromium_temp;
mod desktop;
pub mod interference;
pub mod probe;
pub mod upload_tree;
pub mod wayland_portal;
pub mod window_geometry;
mod x11;
mod x11_clip;

pub use desktop::{open, screens};

type Result<T> = std::result::Result<T, String>;
