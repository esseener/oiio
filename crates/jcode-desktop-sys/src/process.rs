//! Native, zero-subprocess process liveness and image-name checks.
//!
//! Spawning `tasklist` on Windows takes hundreds of milliseconds per call and
//! stalls the UI thread when invoked from periodic housekeeping timers. Using
//! `OpenProcess` + `GetExitCodeProcess` + `QueryFullProcessImageNameW` checks
//! both liveness and image identity in tens of microseconds.

/// Whether `pid` is alive and (on Windows) its executable image name contains
/// `image_substring` (case-insensitive), preventing false positives when the
/// OS reuses a PID for an unrelated process.
#[cfg(windows)]
pub fn is_process_running_matching_image(pid: u32, image_substring: &str) -> bool {
    if pid == 0 || image_substring.is_empty() {
        return false;
    }
    let Some(path) = process_image_name_if_running(pid) else {
        return false;
    };
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let needle = image_substring.to_ascii_lowercase();
    file_name.to_ascii_lowercase().contains(&needle)
}

/// Whether `pid` exists on Unix (signal-0 probe via `jcode_sys::pid_exists`).
#[cfg(unix)]
pub fn is_process_running_matching_image(pid: u32, _image_substring: &str) -> bool {
    if pid == 0 {
        return false;
    }
    i32::try_from(pid).ok().is_some_and(jcode_sys::pid_exists)
}

/// Fallback for targets that are neither Windows nor Unix.
#[cfg(not(any(windows, unix)))]
pub fn is_process_running_matching_image(_pid: u32, _image_substring: &str) -> bool {
    false
}

/// Return the full executable path of `pid` if it is currently running.
#[cfg(windows)]
pub fn process_image_name_if_running(pid: u32) -> Option<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, GetLastError, HANDLE, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };

    if pid == 0 {
        return None;
    }

    struct OwnedProcessHandle(HANDLE);
    impl Drop for OwnedProcessHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` was returned as a non-null handle by `OpenProcess`
            // and is closed exactly once when this guard drops.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    // SAFETY: `OpenProcess` takes only integer arguments; a null return is
    // checked immediately before wrapping in `OwnedProcessHandle`.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    let handle = OwnedProcessHandle(raw);

    let mut exit_code: u32 = 0;
    // SAFETY: `handle.0` is a valid, owned process handle with
    // `PROCESS_QUERY_LIMITED_INFORMATION`; `exit_code` is a valid out-pointer.
    let exit_ok = unsafe { GetExitCodeProcess(handle.0, &mut exit_code) };
    if exit_ok == 0 || exit_code != STILL_ACTIVE as u32 {
        return None;
    }

    let mut capacity: usize = 512;
    loop {
        let mut buf = vec![0u16; capacity];
        let mut len = buf.len() as u32;
        // SAFETY: `handle.0` is valid, `buf` has length `len` UTF-16 code units,
        // and `QueryFullProcessImageNameW` writes at most `len` elements and
        // updates `len` to the character count excluding the NUL terminator.
        let ok = unsafe { QueryFullProcessImageNameW(handle.0, 0, buf.as_mut_ptr(), &mut len) };
        if ok != 0 {
            let count = (len as usize).min(buf.len());
            if count == 0 {
                return None;
            }
            return Some(PathBuf::from(OsString::from_wide(&buf[..count])));
        }
        // SAFETY: `GetLastError` takes no arguments and reads thread-local state.
        let err = unsafe { GetLastError() };
        if err == ERROR_INSUFFICIENT_BUFFER && capacity < 32_768 {
            capacity *= 2;
            continue;
        }
        return None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_pid_zero_and_nonexistent_pid() {
        assert!(!is_process_running_matching_image(0, "jcode"));
        assert!(!is_process_running_matching_image(u32::MAX - 1, "jcode"));
    }

    #[cfg(windows)]
    #[test]
    fn current_process_matches_own_image_and_rejects_unrelated_name() {
        let pid = std::process::id();
        let exe = std::env::current_exe().expect("current_exe");
        let stem = exe
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("utf8 exe stem");
        assert!(is_process_running_matching_image(pid, stem));
        assert!(is_process_running_matching_image(pid, &stem.to_ascii_uppercase()));
        assert!(!is_process_running_matching_image(
            pid,
            "__definitely_not_this_process_image__"
        ));
        assert!(!is_process_running_matching_image(pid, ""));
    }
}
