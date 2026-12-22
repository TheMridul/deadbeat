//! The two clocks a check reads, behind a trait so tests can move them.

use std::time::{SystemTime, UNIX_EPOCH};

pub trait Clock {
    /// The wall clock, in epoch seconds.
    fn now(&self) -> i64;

    /// Seconds this machine has spent suspended since it booted.
    fn asleep(&self) -> i64;
}

/// The machine's own clocks.
pub struct System;

impl Clock for System {
    fn now(&self) -> i64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
    }

    /// The boot-time clock counts suspend and the monotonic one does not.
    fn asleep(&self) -> i64 {
        let read = |clock| {
            let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: clock_gettime only writes the timespec it is given.
            unsafe { libc::clock_gettime(clock, &mut time) };
            time.tv_sec
        };
        (read(libc::CLOCK_BOOTTIME) - read(libc::CLOCK_MONOTONIC)).max(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_suspend_clock_reads() {
        assert!(System.asleep() >= 0);
    }
}
