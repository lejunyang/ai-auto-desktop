//! A desktop of its own for this program and everything it starts.
//!
//! Windows shows one desktop at a time and gives the keyboard and pointer to
//! that one. Windows on another are as real to UI Automation; nobody sees them
//! and they come in nobody's way. A process keeps the desktop it was started
//! on, so the program starts itself again over there with the same command
//! line and standard streams, and waits.
use std::io;
use std::os::windows::io::AsRawHandle;
use std::sync::OnceLock;
use windows::core::{Owned, PCWSTR, PWSTR};
use windows::Win32::Foundation::{SetHandleInformation, GENERIC_ALL, HANDLE, HANDLE_FLAG_INHERIT};
use windows::Win32::System::Environment::GetCommandLineW;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, GetThreadDesktop, GetUserObjectInformationW, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentThreadId, GetExitCodeProcess, ResumeThread, TerminateProcess,
    WaitForSingleObject, CREATE_SUSPENDED, INFINITE, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
    STARTUPINFOW,
};

const PREFIX: &str = "aad-";

/// Whether this program is the one on a desktop of its own.
pub fn here() -> bool {
    static HERE: OnceLock<bool> = OnceLock::new();
    *HERE.get_or_init(|| name().is_some_and(|name| name.starts_with(PREFIX)))
}

fn name() -> Option<String> {
    let mut text = [0u16; 256];
    unsafe {
        let desktop = GetThreadDesktop(GetCurrentThreadId()).ok()?;
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(text.as_mut_ptr().cast()),
            std::mem::size_of_val(&text) as u32,
            None,
        )
        .ok()?;
    }
    let end = text.iter().position(|unit| *unit == 0)?;
    Some(String::from_utf16_lossy(&text[..end]))
}

struct Desktop(HDESK);
impl Drop for Desktop {
    fn drop(&mut self) {
        let _ = unsafe { CloseDesktop(self.0) };
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Run this same command on a new desktop and return its exit code. Whatever
/// it started there ends with it: nobody could reach those windows any more.
pub fn run_again() -> io::Result<u32> {
    let mut name = wide(&format!("{PREFIX}{}", std::process::id()));
    let program = wide(&std::env::current_exe()?.to_string_lossy());
    let failed =
        |error: windows::core::Error| io::Error::from_raw_os_error(error.code().0 & 0xffff);
    unsafe {
        let desktop = CreateDesktopW(
            PCWSTR(name.as_ptr()),
            None,
            None,
            Default::default(),
            GENERIC_ALL.0,
            None,
        );
        let _desktop = Desktop(desktop.map_err(failed)?);
        // Closed with this process however that ends, and all in it with that.
        let job = Owned::new(CreateJobObjectW(None, None).map_err(failed)?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            *job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
        .map_err(failed)?;
        let stream = |handle: std::os::windows::io::RawHandle| {
            let handle = HANDLE(handle);
            let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT);
            handle
        };
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(name.as_mut_ptr()),
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: stream(io::stdin().as_raw_handle()),
            hStdOutput: stream(io::stdout().as_raw_handle()),
            hStdError: stream(io::stderr().as_raw_handle()),
            ..Default::default()
        };
        // CreateProcessW may write into the command line it is given.
        let mut command = GetCommandLineW().as_wide().to_vec();
        command.push(0);
        let mut started = PROCESS_INFORMATION::default();
        CreateProcessW(
            PCWSTR(program.as_ptr()),
            PWSTR(command.as_mut_ptr()),
            None,
            None,
            true,
            CREATE_SUSPENDED,
            None,
            None,
            &startup,
            &mut started,
        )
        .map_err(failed)?;
        let process = Owned::new(started.hProcess);
        let thread = Owned::new(started.hThread);
        if let Err(error) = AssignProcessToJobObject(*job, *process) {
            let _ = TerminateProcess(*process, 1);
            return Err(failed(error));
        }
        ResumeThread(*thread);
        WaitForSingleObject(*process, INFINITE);
        let mut code = 0;
        GetExitCodeProcess(*process, &mut code).map_err(failed)?;
        Ok(code)
    }
}
