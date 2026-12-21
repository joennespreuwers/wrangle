//! Single-instance lock and sleep prevention.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Mutex;

/// An exclusive lock on a file, held for the daemon's lifetime. A second
/// daemon for the same data folder can't take it and exits.
pub struct InstanceLock {
    _file: File,
}

#[cfg(unix)]
impl Drop for InstanceLock {
    /// Unlocks explicitly. Closing the file is not enough: a child process
    /// being started right now (`hostname`, `sw_vers`) holds a copy of it
    /// until its exec, and the lock with it.
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: a valid open file descriptor.
        unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl InstanceLock {
    /// `Ok(None)`: another daemon holds it.
    pub fn try_acquire(path: &Path) -> io::Result<Option<InstanceLock>> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        if try_lock(&file)? {
            Ok(Some(InstanceLock { _file: file }))
        } else {
            Ok(None)
        }
    }
}

#[cfg(unix)]
fn try_lock(f: &File) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: a valid open file descriptor.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(e)
    }
}

#[cfg(windows)]
fn try_lock(f: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    // SAFETY: a valid handle and a zeroed OVERLAPPED.
    let ok = unsafe {
        let mut ov: OVERLAPPED = std::mem::zeroed();
        LockFileEx(
            f.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Ok(false)
    } else {
        Err(e)
    }
}

/// Keeps the machine awake while at least one job runs (plan §2).
#[derive(Default)]
pub struct Power {
    held: Mutex<Option<imp::Assertion>>,
}

impl Power {
    /// Sets whether work is running. Failures are only logged: an offload
    /// never fails because sleep could not be prevented.
    pub fn set_busy(&self, busy: bool) {
        let mut g = self.held.lock().expect("power");
        match (busy, g.is_some()) {
            (true, false) => match imp::Assertion::take() {
                Ok(a) => *g = Some(a),
                Err(e) => eprintln!("wrangled: cannot prevent sleep: {e}"),
            },
            (false, true) => *g = None,
            _ => {}
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;
    use std::io;

    type CFStringRef = *const c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            s: *const std::ffi::c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }
    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMAssertionCreateWithName(
            kind: CFStringRef,
            level: u32,
            name: CFStringRef,
            id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
    }
    const UTF8: u32 = 0x0800_0100;

    pub struct Assertion(u32);

    fn cfstr(s: &std::ffi::CStr) -> CFStringRef {
        // SAFETY: a NUL-terminated UTF-8 string.
        unsafe { CFStringCreateWithCString(std::ptr::null(), s.as_ptr(), UTF8) }
    }

    impl Assertion {
        pub fn take() -> io::Result<Assertion> {
            let kind = cfstr(c"PreventUserIdleSystemSleep");
            let name = cfstr(c"Wrangle offload running");
            let mut id = 0u32;
            // SAFETY: valid CFStrings; 255 = kIOPMAssertionLevelOn.
            let r = unsafe { IOPMAssertionCreateWithName(kind, 255, name, &mut id) };
            unsafe {
                CFRelease(kind);
                CFRelease(name);
            }
            if r == 0 {
                Ok(Assertion(id))
            } else {
                Err(io::Error::other(format!(
                    "IOPMAssertionCreateWithName: {r:#x}"
                )))
            }
        }
    }

    impl Drop for Assertion {
        fn drop(&mut self) {
            // SAFETY: an assertion id we created.
            unsafe {
                IOPMAssertionRelease(self.0);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io;
    use std::process::{Child, Command, Stdio};

    /// `systemd-inhibit` holding a sleep lock until it is killed.
    pub struct Assertion(Child);

    impl Assertion {
        pub fn take() -> io::Result<Assertion> {
            Command::new("systemd-inhibit")
                .args([
                    "--what=idle:sleep",
                    "--who=Wrangle",
                    "--why=Offload running",
                    "--mode=block",
                    "sleep",
                    "infinity",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map(Assertion)
        }
    }

    impl Drop for Assertion {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(windows)]
mod imp {
    use crossbeam_channel::Sender;
    use std::io;
    use windows_sys::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
    };

    /// The execution state belongs to a thread: one thread holds it until
    /// the assertion is dropped.
    pub struct Assertion(Option<Sender<()>>);

    impl Assertion {
        pub fn take() -> io::Result<Assertion> {
            let (tx, rx) = crossbeam_channel::bounded::<()>(0);
            std::thread::Builder::new()
                .name("wrangled-awake".into())
                .spawn(move || {
                    // SAFETY: plain flags.
                    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
                    let _ = rx.recv();
                    unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
                })?;
            Ok(Assertion(Some(tx)))
        }
    }

    impl Drop for Assertion {
        fn drop(&mut self) {
            drop(self.0.take());
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    pub struct Assertion;
    impl Assertion {
        pub fn take() -> std::io::Result<Assertion> {
            Ok(Assertion)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_lock_is_free_even_while_a_child_holds_a_copy_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("lock");
        let lock = InstanceLock::try_acquire(&p).unwrap().unwrap();
        assert!(InstanceLock::try_acquire(&p).unwrap().is_none());
        let _copy = lock._file.try_clone().unwrap();
        drop(lock);
        assert!(InstanceLock::try_acquire(&p).unwrap().is_some());
    }
}
