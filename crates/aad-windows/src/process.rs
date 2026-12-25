//! Starting processes that outlive the one that started them.
use std::os::windows::io::AsRawHandle;
use windows::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT};

/// Keep this process's own standard streams out of the children it starts.
///
/// Windows copies every inheritable handle into a child, whatever streams the
/// child is given. A lasting child would hold the caller's pipe open, and the
/// caller would wait for the end of an output that is long complete.
pub fn keep_standard_streams() {
    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        // A stream may be absent or a console, which has nothing to keep.
        let _ =
            unsafe { SetHandleInformation(HANDLE(handle), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) };
    }
}
