//! What Windows offers ai-auto-desktop: the screen as pixels with what
//! changed (DXGI desktop duplication, GDI where it is missing) and a window's
//! own rendering, input through SendInput, the pointer, the clipboard, text
//! recognition, and the probe's checks. Built on Windows only; elsewhere
//! this crate is empty.
#![cfg(windows)]

pub mod browser_picker;
pub mod capture;
pub mod clipboard;
pub mod com;
mod desktop;
pub mod excel;
pub mod input;
pub mod interference;
pub mod ocr;
pub mod own_desktop;
pub mod probe;
pub mod process;
mod screen;
pub mod uia;

pub use desktop::{open, screens};
pub use screen::dpi_aware;

type Result<T> = std::result::Result<T, String>;
