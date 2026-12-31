use aemu_core::{AemuError, Result};
use std::collections::HashSet;
use std::net::TcpListener;
use std::sync::Mutex;

/// Emulator console port pairs live on even ports starting at 5554; ADB is the
/// following odd port. Default allocator range: 5554..=5682.
pub const FIRST_CONSOLE_PORT: u16 = 5554;
pub const LAST_CONSOLE_PORT: u16 = 5682;

/// Reserves emulator console/ADB port pairs.
///
/// A pair is considered free when both ports can be bound on the loopback
/// interface AND have not already been handed out by this allocator. Reserving
/// does not hold the listening sockets open: the emulator binds them itself
/// moments later, and holding them would block it.
pub struct PortAllocator {
    first: u16,
    last: u16,
    next: Mutex<u16>,
    reserved: Mutex<HashSet<u16>>,
}

impl PortAllocator {
    pub fn new(first: u16, last: u16) -> Self {
        let first = first.max(2) & !1;
        let last = last | 1;
        Self {
            first,
            last,
            next: Mutex::new(first),
            reserved: Mutex::new(HashSet::new()),
        }
    }

    pub fn default_range() -> Self {
        Self::new(FIRST_CONSOLE_PORT, LAST_CONSOLE_PORT)
    }

    /// Reserve a free (console, adb) pair. Returns `Unavailable` when the
    /// configured range is exhausted.
    pub fn reserve_pair(&self) -> Result<(u16, u16)> {
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let mut reserved = self.reserved.lock().unwrap_or_else(|e| e.into_inner());
        let span = ((self.last - self.first) / 2) as usize + 1;
        for _ in 0..span {
            let candidate = *next;
            *next = if candidate + 2 > self.last.saturating_sub(1) {
                self.first
            } else {
                candidate + 2
            };
            if reserved.contains(&candidate) {
                continue;
            }
            if port_is_free(candidate) && port_is_free(candidate + 1) {
                reserved.insert(candidate);
                reserved.insert(candidate + 1);
                return Ok((candidate, candidate + 1));
            }
        }
        Err(AemuError::Unavailable(format!(
            "no free emulator console/ADB port pair in {}..={}",
            self.first, self.last
        )))
    }

    /// Reserve an explicit pair requested by the caller (e.g. restored from a
    /// persisted instance record). Fails if either port is already reserved.
    pub fn reserve_explicit(&self, console: u16, adb: u16) -> Result<()> {
        if console == 0 || adb == 0 || console == adb {
            return Err(AemuError::InvalidInput(format!(
                "invalid console/adb port pair {console}/{adb}"
            )));
        }
        let mut reserved = self.reserved.lock().unwrap_or_else(|e| e.into_inner());
        if reserved.contains(&console) || reserved.contains(&adb) {
            return Err(AemuError::Conflict(format!(
                "port pair {console}/{adb} is already reserved"
            )));
        }
        if !port_is_free(console) || !port_is_free(adb) {
            return Err(AemuError::Conflict(format!(
                "port pair {console}/{adb} is already in use by another process"
            )));
        }
        reserved.insert(console);
        reserved.insert(adb);
        Ok(())
    }

    /// Release a pair previously returned by [`reserve_pair`] or reserved via
    /// [`reserve_explicit`].
    pub fn release(&self, console: u16, adb: u16) {
        let mut reserved = self.reserved.lock().unwrap_or_else(|e| e.into_inner());
        reserved.remove(&console);
        reserved.remove(&adb);
    }

    pub fn reserved_count(&self) -> usize {
        self.reserved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

fn port_is_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_distinct_pairs_and_releases_them() {
        let alloc = PortAllocator::new(5600, 5608);
        let (c1, a1) = alloc.reserve_pair().unwrap();
        let (c2, a2) = alloc.reserve_pair().unwrap();
        assert_eq!(a1, c1 + 1);
        assert_eq!(a2, c2 + 1);
        assert_ne!(c1, c2);
        assert_eq!(alloc.reserved_count(), 4);
        alloc.release(c1, a1);
        assert_eq!(alloc.reserved_count(), 2);
        // Releasing an unknown pair is harmless.
        alloc.release(9998, 9999);
    }

    #[test]
    fn wraps_and_exhausts_the_range() {
        let alloc = PortAllocator::new(5600, 5603);
        let pairs: Vec<_> = (0..2).map(|_| alloc.reserve_pair().unwrap()).collect();
        assert_eq!(pairs.len(), 2);
        let err = alloc.reserve_pair().unwrap_err();
        assert_eq!(err.code(), "unavailable");
        alloc.release(pairs[0].0, pairs[0].1);
        let again = alloc.reserve_pair().unwrap();
        assert_eq!(again, pairs[0]);
    }

    #[test]
    fn explicit_reservation_conflicts_are_detected() {
        let alloc = PortAllocator::default_range();
        alloc.reserve_explicit(5660, 5661).unwrap();
        let err = alloc.reserve_explicit(5660, 5665).unwrap_err();
        assert_eq!(err.code(), "conflict");
        assert!(alloc.reserve_explicit(0, 1).is_err());
        assert!(alloc.reserve_explicit(5662, 5662).is_err());
        alloc.release(5660, 5661);
        alloc.reserve_explicit(5660, 5661).unwrap();
    }

    #[test]
    fn skips_ports_held_by_another_listener() {
        let listener = TcpListener::bind(("127.0.0.1", 5610)).unwrap();
        let alloc = PortAllocator::new(5610, 5613);
        let (c, _) = alloc.reserve_pair().unwrap();
        assert_eq!(c, 5612, "must skip the occupied port 5610/5611");
        drop(listener);
    }
}
