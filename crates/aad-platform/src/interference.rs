//! What a person at the computer would notice of an action meant to run beside
//! them: where the pointer, the keyboard focus and the clipboard are, and which
//! window is in front. Read, never changed.

/// One reading. `None` is what the system did not say, or was not asked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    pub pointer: Option<(i32, i32)>,
    /// The window that keys go to.
    pub keyboard_focus: Option<u64>,
    /// The window in front.
    pub active_window: Option<u64>,
    /// The process that owns the window in front.
    pub active_process: Option<u32>,
    pub workspace: Option<u32>,
    /// Changes with the clipboard's content or owner; says nothing of either.
    pub clipboard: Option<u64>,
}
