//! The X11 reading of [`aad_platform::interference`].
use aad_platform::interference::Sample;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

/// Where the person's pointer, focus and clipboard are now. Everything stays
/// unknown under Wayland: Xwayland only knows of the X11 windows.
pub fn sample() -> Sample {
    if crate::wayland_portal::is_wayland_session() {
        return Sample::default();
    }
    read().unwrap_or_default()
}

fn read() -> Option<Sample> {
    let (connection, screen) = x11rb::connect(None).ok()?;
    let root = connection.setup().roots.get(screen)?.root;
    let atom = |name: &str| -> Option<u32> {
        let atom = connection.intern_atom(true, name.as_bytes()).ok()?;
        Some(atom.reply().ok()?.atom).filter(|atom| *atom != 0)
    };
    let word = |window: Window, name: &str, kind: AtomEnum| -> Option<u32> {
        let asked = connection.get_property(false, window, atom(name)?, kind, 0, 1);
        let value = asked.ok()?.reply().ok()?.value32()?.next();
        value
    };
    let pointer = connection
        .query_pointer(root)
        .ok()
        .and_then(|asked| asked.reply().ok())
        .map(|at| (i32::from(at.root_x), i32::from(at.root_y)));
    let keyboard_focus = connection
        .get_input_focus()
        .ok()
        .and_then(|asked| asked.reply().ok())
        .map(|focus| u64::from(focus.focus));
    let active = word(root, "_NET_ACTIVE_WINDOW", AtomEnum::WINDOW);
    Some(Sample {
        pointer,
        keyboard_focus,
        active_window: active.map(u64::from),
        active_process: active
            .filter(|window| *window != 0)
            .and_then(|window| word(window, "_NET_WM_PID", AtomEnum::CARDINAL)),
        workspace: word(root, "_NET_CURRENT_DESKTOP", AtomEnum::CARDINAL),
        clipboard: clipboard(&connection, atom("CLIPBOARD")),
    })
}

/// Who owns the copied text, and who the selected text.
fn clipboard(connection: &RustConnection, copied: Option<u32>) -> Option<u64> {
    let owner = |selection: u32| -> Option<u32> {
        let asked = connection.get_selection_owner(selection).ok()?;
        Some(asked.reply().ok()?.owner)
    };
    let selected = owner(AtomEnum::PRIMARY.into())?;
    let copied = copied.map_or(Some(0), owner)?;
    Some(u64::from(copied) << 32 | u64::from(selected))
}
