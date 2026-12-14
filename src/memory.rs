//! Keeps the server's memory resident.
//!
//! When the machine runs short of RAM, Windows trims idle processes and pages
//! their memory out to disk. Reading it back during a disk stall freezes the
//! server for as long as the stall lasts. A hard working-set minimum stops
//! Windows from trimming the server below that size.

#[cfg(windows)]
pub fn reserve() {
    use std::ffi::c_void;

    const MIN_BYTES: usize = 256 * 1024 * 1024;
    const MAX_BYTES: usize = 1024 * 1024 * 1024;
    const QUOTA_LIMITS_HARDWS_MIN_ENABLE: u32 = 0x1;
    const QUOTA_LIMITS_HARDWS_MAX_DISABLE: u32 = 0x8;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn SetProcessWorkingSetSizeEx(process: *mut c_void, min: usize, max: usize, flags: u32) -> i32;
    }

    // SAFETY: both calls only change this process's memory-manager limits.
    let ok = unsafe {
        SetProcessWorkingSetSizeEx(
            GetCurrentProcess(),
            MIN_BYTES,
            MAX_BYTES,
            QUOTA_LIMITS_HARDWS_MIN_ENABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE,
        )
    };
    if ok == 0 {
        crate::error!(
            "Could not reserve memory for the server: {}",
            std::io::Error::last_os_error()
        );
    } else {
        crate::info!("Reserved {} MB of resident memory", MIN_BYTES / (1024 * 1024));
    }
}

#[cfg(not(windows))]
pub fn reserve() {}
