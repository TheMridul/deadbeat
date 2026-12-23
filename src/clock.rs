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
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
    }

    /// The boot-time clock counts suspend and the monotonic one does not.
    fn asleep(&self) -> i64 {
        let read = |clock| {
            let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: clock_gettime only writes the timespec it is given.
            unsafe { libc::clock_gettime(clock, &raw mut time) };
            time
        };
        seconds_between(read(libc::CLOCK_MONOTONIC), read(libc::CLOCK_BOOTTIME))
    }
}

/// Whole seconds from one reading to a later one, and 0 if it is not later.
/// The parts of a second count: without them, clocks that tick over at
/// different moments give a second more or less from one call to the next.
fn seconds_between(from: libc::timespec, to: libc::timespec) -> i64 {
    let borrow = i64::from(to.tv_nsec < from.tv_nsec);
    (to.tv_sec - from.tv_sec - borrow).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_sleep_is_the_same_seconds_whenever_it_is_read() {
        let at = |millis: i64| libc::timespec { tv_sec: millis / 1000, tv_nsec: millis % 1000 * 1_000_000 };
        // 90.6 seconds asleep in all, read every 0.3 seconds. A job adds up
        // each rise it sees and no fall, so a reading that wavers forgives it
        // time that nobody slept.
        let readings = (0..100).map(|i| 5_000_000 + i * 300).map(|awake| seconds_between(at(awake), at(awake + 90_600)));
        let readings: Vec<i64> = readings.collect();
        assert_eq!(readings, [90; 100]);
        assert_eq!(seconds_between(at(1999), at(2000)), 0);
        assert_eq!(seconds_between(at(1999), at(2999)), 1);
        assert_eq!(seconds_between(at(2000), at(1999)), 0);
    }

    #[test]
    fn the_suspend_clock_reads() {
        assert!(System.asleep() >= 0);
    }

    #[test]
    fn the_suspend_clock_is_the_time_since_boot_less_the_time_awake() {
        let read = |clock| {
            let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: clock_gettime only writes the timespec it is given.
            assert_eq!(unsafe { libc::clock_gettime(clock, &raw mut time) }, 0);
            time.tv_sec
        };
        let (awake, asleep) = (read(libc::CLOCK_MONOTONIC), System.asleep());
        let since_boot = read(libc::CLOCK_BOOTTIME);
        // Each reading drops its part of a second, and time passes between them.
        let difference = since_boot - awake - asleep;
        assert!((-2..=30).contains(&difference), "{since_boot} {awake} {asleep}");
    }

    #[test]
    fn the_wall_clock_agrees_with_file_times() {
        // A stall is this clock less a log's mtime, so the two must share an
        // epoch and a unit.
        let file = tempfile::NamedTempFile::new().unwrap();
        let wrote = crate::probe::mtime(file.path()).unwrap();
        let now = System.now();
        assert!((wrote..wrote + 60).contains(&now), "wrote {wrote}, now {now}");
    }

    #[test]
    fn the_suspend_clock_stands_still_while_the_machine_is_awake() {
        // The two clocks it subtracts tick over at different moments, so
        // readings may differ by a second, but time awake never adds up.
        let readings: Vec<i64> = (0..24)
            .map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                System.asleep()
            })
            .collect();
        let (low, high) = (readings.iter().min().unwrap(), readings.iter().max().unwrap());
        assert!(high - low <= 1, "{readings:?}");
    }
}
