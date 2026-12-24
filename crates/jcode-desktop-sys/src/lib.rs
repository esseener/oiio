//! Platform layer for Jcode Desktop.
//!
//! Every raw OS call that needs `unsafe` belongs here (or in `jcode-sys`,
//! re-exported below), behind a safe function whose `// SAFETY:` comment
//! explains why callers cannot misuse it. Other crates deny `unsafe_code`.
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

pub use jcode_sys::*;

mod process;
pub use process::is_process_running_matching_image;
#[cfg(windows)]
pub use process::process_image_name_if_running;

#[cfg(windows)]
mod taskbar;
#[cfg(windows)]
pub use taskbar::set_taskbar_progress;

/// Taskbar button state for the top-level window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskbarProgress {
    None,
    Indeterminate,
}

/// No-op taskbar progress on platforms without the Windows taskbar.
#[cfg(not(windows))]
pub fn set_taskbar_progress(_hwnd: isize, _progress: TaskbarProgress) {}

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
