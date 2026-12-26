//! Monotonic clock based on QueryPerformanceCounter (CLOCK_MONOTONIC on
//! Linux).
//!
//! All engine timestamps are microseconds on the QPC timeline, so video
//! frames (paced by QPC) and WASAPI packets (stamped with QPC positions)
//! share one time base and stay in sync over long sessions.

#[cfg(windows)]
use std::sync::OnceLock;
#[cfg(windows)]
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

#[cfg(windows)]
fn freq() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe { QueryPerformanceFrequency(&mut f).ok() };
        f.max(1)
    })
}

/// Raw QPC ticks.
#[cfg(windows)]
pub fn qpc() -> i64 {
    let mut t = 0i64;
    unsafe { QueryPerformanceCounter(&mut t).ok() };
    t
}

#[cfg(windows)]
pub fn qpc_to_us(ticks: i64) -> i64 {
    (ticks as i128 * 1_000_000 / freq() as i128) as i64
}

#[cfg(windows)]
pub fn us_to_qpc(us: i64) -> i64 {
    (us as i128 * freq() as i128 / 1_000_000) as i64
}

/// Current time in microseconds on the QPC timeline.
#[cfg(windows)]
pub fn now_us() -> i64 {
    qpc_to_us(qpc())
}

#[cfg(target_os = "linux")]
pub fn now_us() -> i64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as i64 * 1_000_000 + t.tv_nsec as i64 / 1000
}
