//! Interrupt each underlying read, including the next chunk of a partial line.
//! Each pipe has one reader, so readiness cannot be consumed by another thread.

use std::io::{self, Read};

#[cfg(unix)]
type StopSignal = std::os::unix::net::UnixStream;
#[cfg(not(unix))]
type StopSignal = super::Shared;

pub(super) struct Reader<R>(pub R, pub std::sync::Arc<StopSignal>);

#[cfg(unix)]
impl<R: Read + std::os::fd::AsRawFd> Read for Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::fd::AsRawFd;

        let watch = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [watch(self.0.as_raw_fd()), watch(self.1.as_raw_fd())];
        loop {
            // Both descriptors stay open for this entire read. Dropping the
            // peer of stop_signal leaves a persistent hangup for both readers.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if fds[1].revents != 0 {
                return Ok(0);
            }
            return self.0.read(buf);
        }
    }
}

#[cfg(windows)]
impl<R: Read + std::os::windows::io::AsRawHandle> Read for Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::ptr::null_mut;
        use windows_sys::Win32::{Foundation::ERROR_BROKEN_PIPE, System::Pipes::PeekNamedPipe};

        while !self.1.reader_stop.load(std::sync::atomic::Ordering::SeqCst) {
            let mut available = 0;
            // Probe our own pipe handle without consuming or logging data.
            let ok = unsafe {
                PeekNamedPipe(
                    self.0.as_raw_handle(),
                    null_mut(),
                    0,
                    null_mut(),
                    &mut available,
                    null_mut(),
                )
            };
            if ok == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
                    return Ok(0);
                }
                return Err(error);
            }
            if available != 0 {
                let count = buf.len().min(available as usize);
                return self.0.read(&mut buf[..count]);
            }
            // close() unparks this specific reader immediately.
            std::thread::park_timeout(std::time::Duration::from_millis(5));
        }
        Ok(0)
    }
}

#[cfg(not(any(unix, windows)))]
impl<R: Read> Read for Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
