//! Input limits apply during compilation. Inspect and edit share the same file and batch limits.

pub(super) const MAX_PLAN_BYTES: usize = 64 * 1024;
pub(super) const MAX_PLAN_STEPS: usize = 16;
pub(super) const MAX_RANGES: usize = 64;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) const MAX_SCAN_BYTES: usize = 64 * 1024 * 1024;
