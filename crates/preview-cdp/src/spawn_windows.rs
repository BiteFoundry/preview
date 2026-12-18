//! Windows browser launch with the DevTools pipe on two inherited anonymous pipe handles.
//!
//! Adapted from `graiz/KittyBrowser` v0.4.0 `src/engine/windows.rs` and
//! `src/platform/windows.rs` (MIT, Copyright (c) 2026 Gregory Raiz).
#![allow(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `handle` was just returned open by a Win32 call and nothing else owns it.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// A non-inheritable anonymous pipe: `(read, write)`.
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: both out-pointers are valid locals; null security attributes = not inheritable.
    check(unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) })?;
    Ok((owned(read)?, owned(write)?))
}

/// Terminates every process of the browser's Job Object.
#[derive(Clone)]
pub(crate) struct Killer(Arc<OwnedHandle>);

impl Killer {
    pub(crate) fn kill(&self) -> io::Result<()> {
        // SAFETY: the job handle stays open for as long as this `Arc` lives.
        check(unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) })
    }
}

pub(crate) struct Child {
    process: OwnedHandle,
    job: Killer,
}

impl Child {
    pub(crate) fn killer(&self) -> Killer {
        self.job.clone()
    }

    /// Waits up to `timeout`; true once the browser process has exited.
    pub(crate) fn wait_timeout(&mut self, timeout: Duration) -> bool {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1);
        // SAFETY: `process` is an open process handle owned by `self`.
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), ms) == WAIT_OBJECT_0 }
    }

    /// Kills the whole Job (browser, renderers, GPU and crashpad) and waits for the browser.
    pub(crate) fn kill_and_wait(&mut self) -> io::Result<()> {
        self.job.kill()?;
        // SAFETY: `process` is an open process handle owned by `self`.
        check(
            (unsafe { WaitForSingleObject(self.process.as_raw_handle(), INFINITE) }
                == WAIT_OBJECT_0) as i32,
        )
    }
}

/// Quotes one command-line argument for `CommandLineToArgvW`-style parsing.
fn argument(value: &OsStr, out: &mut Vec<u16>) {
    out.push(b'"' as u16);
    let mut slashes = 0;
    for unit in value.encode_wide() {
        if unit == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        let repeat = if unit == b'"' as u16 {
            slashes * 2 + 1
        } else {
            slashes
        };
        out.extend(std::iter::repeat_n(b'\\' as u16, repeat));
        slashes = 0;
        out.push(unit);
    }
    out.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    out.push(b'"' as u16);
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

/// Launches `program args… --remote-debugging-io-pipes=<in>,<out>` suspended, puts it in a
/// kill-on-close Job Object and resumes it. Returns the child, the pipe the browser reads
/// commands from and the pipe it writes replies to.
pub(crate) fn spawn(program: &Path, args: &[OsString]) -> io::Result<(Child, File, File)> {
    let (child_in, to_browser) = pipe()?;
    let (from_browser, child_out) = pipe()?;

    // SAFETY: null attributes and name create a fresh, non-inheritable, unnamed job.
    let job = owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
    // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a valid "no limits" value.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `limits` is a live struct of the size passed for this information class.
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    })?;

    // Without valid stdio Chromium can reconnect to the parent's console.
    let nul_read = OpenOptions::new().read(true).open("NUL")?;
    let nul_write = OpenOptions::new().write(true).open("NUL")?;
    let handles = [
        child_in.as_raw_handle(),
        child_out.as_raw_handle(),
        nul_read.as_raw_handle(),
        nul_write.as_raw_handle(),
    ];
    let mut line = Vec::new();
    argument(program.as_os_str(), &mut line);
    let io_pipes = format!(
        "--remote-debugging-io-pipes={},{}",
        handles[0] as usize as u32, handles[1] as usize as u32
    );
    for arg in args
        .iter()
        .map(OsString::as_os_str)
        .chain([OsStr::new(&io_pipes)])
    {
        line.push(b' ' as u16);
        argument(arg, &mut line);
    }
    line.push(0);

    let mut size = 0;
    // SAFETY: a null list with count 1 only queries the required size (expected to "fail").
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let attributes = storage.as_mut_ptr().cast();
    // SAFETY: `storage` is at least `size` bytes, aligned, and outlives the list.
    check(unsafe { InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) })?;

    let launched = (|| {
        for &handle in &handles {
            // SAFETY: each pipe or NUL handle is open and owned by this function.
            check(unsafe {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
            })?;
        }
        // SAFETY: the four distinct handles stay open through CreateProcessW.
        check(unsafe {
            UpdateProcThreadAttribute(
                attributes,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(&handles),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        })?;
        // SAFETY: an all-zero STARTUPINFOEXW is valid once `cb` and the list are set.
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = size_of_val(&startup) as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = nul_read.as_raw_handle();
        startup.StartupInfo.hStdOutput = nul_write.as_raw_handle();
        startup.StartupInfo.hStdError = nul_write.as_raw_handle();
        startup.lpAttributeList = attributes;
        // SAFETY: an all-zero PROCESS_INFORMATION is a valid out-parameter.
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let program = wide(program.as_os_str());
        // SAFETY: every pointer refers to a live, NUL-terminated buffer or initialized struct;
        // `line` is mutable as CreateProcessW requires. Only the listed handles inherit.
        check(unsafe {
            CreateProcessW(
                program.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_NO_WINDOW,
                std::ptr::null(),
                std::ptr::null(),
                &startup.StartupInfo,
                &mut info,
            )
        })?;
        let process = owned(info.hProcess)?;
        let thread = owned(info.hThread)?;
        let started = (|| {
            // SAFETY: both handles are open and owned here.
            check(unsafe {
                AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle())
            })?;
            // SAFETY: `thread` is the suspended primary thread of `process`.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })();
        if let Err(err) = started {
            // SAFETY: `process` is open; the never-resumed child is terminated and reaped.
            unsafe {
                TerminateProcess(process.as_raw_handle(), 1);
                WaitForSingleObject(process.as_raw_handle(), INFINITE);
            }
            return Err(err);
        }
        Ok(process)
    })();
    // SAFETY: the list was initialized above and is no longer used.
    unsafe { DeleteProcThreadAttributeList(attributes) };
    // The child's copies are the only ones it needs; ours close here so EOF reaches the reader.
    drop((child_in, child_out, nul_read, nul_write));
    let child = Child {
        process: launched?,
        job: Killer(Arc::new(job)),
    };
    Ok((child, File::from(to_browser), File::from(from_browser)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_arguments_keep_quotes_and_trailing_slashes() {
        let mut out = Vec::new();
        super::argument(std::ffi::OsStr::new("a b\\\"c\\"), &mut out);
        assert_eq!(String::from_utf16(&out).unwrap(), "\"a b\\\\\\\"c\\\\\"");
    }
}
