//! Multicore synchronization and allocation primitives shared between the main
//! ARM64 execution thread (`tid=1`) and dedicated host worker threads.
//!
//! Each worker thread executes pure ARM64 code on its own CPU core using a
//! private `Cpu`, `JitCache`, `InstCache`, and `GuestMemory::share()` view
//! (lock-free on TLB hits). Only POSIX sync operations (`mutex`, `cond`,
//! `futex`, `join`) and guest heap allocations acquire the fine-grained locks
//! in [`SharedSync`] and [`SharedAlloc`].

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Cross-thread POSIX synchronization backing tables with real host condvars.
pub struct SharedSync {
    mutexes: Mutex<HashMap<u64, (u64, u32)>>,
    mutex_cv: Condvar,
    conds: Mutex<HashMap<u64, u64>>,
    cond_cv: Condvar,
    futexes: Mutex<HashMap<u64, u64>>,
    futex_cv: Condvar,
    threads: Mutex<HashMap<u64, ThreadStatus>>,
    thread_cv: Condvar,
}

#[derive(Clone, Copy, Debug)]
pub struct ThreadStatus {
    pub handle: u64,
    pub done: bool,
    pub retval: u64,
    pub detached: bool,
}

impl Default for SharedSync {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedSync {
    pub fn new() -> Self {
        Self {
            mutexes: Mutex::new(HashMap::new()),
            mutex_cv: Condvar::new(),
            conds: Mutex::new(HashMap::new()),
            cond_cv: Condvar::new(),
            futexes: Mutex::new(HashMap::new()),
            futex_cv: Condvar::new(),
            threads: Mutex::new(HashMap::new()),
            thread_cv: Condvar::new(),
        }
    }

    /// Acquire a guest mutex (recursive-safe for the same `tid`).
    pub fn mutex_lock(&self, addr: u64, tid: u64) {
        let mut map = self.mutexes.lock().unwrap();
        loop {
            match map.get(&addr).copied() {
                None => {
                    map.insert(addr, (tid, 1));
                    return;
                }
                Some((owner, count)) if owner == tid => {
                    map.insert(addr, (owner, count.saturating_add(1)));
                    return;
                }
                Some(_) => {
                    map = self.mutex_cv.wait(map).unwrap();
                }
            }
        }
    }

    /// Non-blocking trylock. Returns `0` on success, `EBUSY` (16) if held by another thread.
    pub fn mutex_trylock(&self, addr: u64, tid: u64) -> u64 {
        let mut map = self.mutexes.lock().unwrap();
        match map.get(&addr).copied() {
            None => {
                map.insert(addr, (tid, 1));
                0
            }
            Some((owner, count)) if owner == tid => {
                map.insert(addr, (owner, count.saturating_add(1)));
                0
            }
            Some(_) => 16, // EBUSY
        }
    }

    /// Release a guest mutex held by `tid`.
    pub fn mutex_unlock(&self, addr: u64, tid: u64) {
        let mut map = self.mutexes.lock().unwrap();
        let wake = match map.get(&addr).copied() {
            Some((owner, count)) if owner == tid => {
                if count <= 1 {
                    map.remove(&addr);
                    true
                } else {
                    map.insert(addr, (owner, count - 1));
                    false
                }
            }
            Some((_, count)) if count <= 1 => {
                map.remove(&addr);
                true
            }
            _ => false,
        };
        if wake {
            self.mutex_cv.notify_one();
        }
    }

    /// Release `mux`, wait until `cond` is signaled (or `timeout` expires), and re-acquire `mux`.
    /// Returns `0` if signaled, `ETIMEDOUT` (110) on timeout.
    pub fn cond_wait(&self, cond: u64, mux: u64, tid: u64, timeout: Option<Duration>) -> u64 {
        self.mutex_unlock(mux, tid);
        let rc = {
            let mut map = self.conds.lock().unwrap();
            let deadline = timeout.map(|d| Instant::now() + d);
            loop {
                let pending = map.get(&cond).copied().unwrap_or(0);
                if pending > 0 {
                    map.insert(cond, pending - 1);
                    break 0u64;
                }
                match deadline {
                    Some(dl) => {
                        let now = Instant::now();
                        if now >= dl {
                            break 110u64; // ETIMEDOUT
                        }
                        let (g, _) = self.cond_cv.wait_timeout(map, dl - now).unwrap();
                        map = g;
                    }
                    None => {
                        map = self.cond_cv.wait(map).unwrap();
                    }
                }
            }
        };
        self.mutex_lock(mux, tid);
        rc
    }

    pub fn cond_signal(&self, cond: u64) {
        let mut map = self.conds.lock().unwrap();
        *map.entry(cond).or_insert(0) += 1;
        self.cond_cv.notify_one();
    }

    pub fn cond_broadcast(&self, cond: u64, n: u64) {
        let mut map = self.conds.lock().unwrap();
        *map.entry(cond).or_insert(0) += n.max(1);
        self.cond_cv.notify_all();
    }

    pub fn futex_wake(&self, addr: u64, count: u64) {
        let mut map = self.futexes.lock().unwrap();
        *map.entry(addr).or_insert(0) += count.max(1);
        if count <= 1 {
            self.futex_cv.notify_one();
        } else {
            self.futex_cv.notify_all();
        }
    }

    /// Wait on a futex token with optional timeout. Returns `0` on wake, `110` on timeout.
    pub fn futex_wait(&self, addr: u64, timeout: Option<Duration>) -> u64 {
        let mut map = self.futexes.lock().unwrap();
        let deadline = timeout.map(|d| Instant::now() + d);
        loop {
            let pending = map.get(&addr).copied().unwrap_or(0);
            if pending > 0 {
                map.insert(addr, pending - 1);
                return 0;
            }
            match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return 110;
                    }
                    let (g, _) = self.futex_cv.wait_timeout(map, dl - now).unwrap();
                    map = g;
                }
                None => {
                    map = self.futex_cv.wait(map).unwrap();
                }
            }
        }
    }

    pub fn register_thread(&self, tid: u64, handle: u64) {
        let mut map = self.threads.lock().unwrap();
        map.insert(tid, ThreadStatus { handle, done: false, retval: 0, detached: false });
    }

    pub fn finish_thread(&self, tid: u64, retval: u64) {
        let mut map = self.threads.lock().unwrap();
        if let Some(st) = map.get_mut(&tid) {
            st.done = true;
            st.retval = retval;
        }
        self.thread_cv.notify_all();
    }

    pub fn join_thread(&self, handle: u64) -> Option<u64> {
        let mut map = self.threads.lock().unwrap();
        loop {
            let found = map.iter().find(|(_, st)| st.handle == handle).map(|(&tid, st)| (tid, *st));
            match found {
                Some((tid, st)) if st.done => {
                    map.remove(&tid);
                    return Some(st.retval);
                }
                Some(_) => {
                    map = self.thread_cv.wait(map).unwrap();
                }
                None => return None,
            }
        }
    }
}

/// Thread-safe bump allocator carved out of a dedicated guest virtual range
/// so multicore worker threads can service `malloc`/`calloc` without contending
/// with `tid=1`'s runtime state.
pub struct SharedAlloc {
    state: Mutex<(u64, u64)>, // (cursor, end)
}

impl SharedAlloc {
    pub fn new(base: u64, size: u64) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new((base, base.saturating_add(size))) })
    }

    pub fn alloc(&self, size: u64, align: u64) -> Option<u64> {
        let mut st = self.state.lock().unwrap();
        let align_mask = align.max(16) - 1;
        let aligned = (st.0.saturating_add(align_mask)) & !align_mask;
        let end = aligned.checked_add(size.max(1))?;
        if end > st.1 {
            return None;
        }
        st.0 = end;
        Some(aligned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn shared_sync_mutex_cond_futex_cross_thread() {
        let sync = Arc::new(SharedSync::new());
        let counter = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for tid in 2..=5u64 {
            let s = Arc::clone(&sync);
            let c = Arc::clone(&counter);
            handles.push(std::thread::spawn(move || {
                for _ in 0..500 {
                    s.mutex_lock(0x1000, tid);
                    let v = c.load(Ordering::Relaxed);
                    c.store(v + 1, Ordering::Relaxed);
                    s.mutex_unlock(0x1000, tid);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(counter.load(Ordering::Relaxed), 2000);

        // Cond signal/wait across threads.
        let s2 = Arc::clone(&sync);
        let waiter = std::thread::spawn(move || {
            s2.mutex_lock(0x2000, 10);
            let rc = s2.cond_wait(0x3000, 0x2000, 10, Some(Duration::from_secs(2)));
            s2.mutex_unlock(0x2000, 10);
            rc
        });
        std::thread::sleep(Duration::from_millis(10));
        sync.cond_signal(0x3000);
        assert_eq!(waiter.join().unwrap(), 0);

        // Thread register / finish / join across threads.
        sync.register_thread(99, 0x7000_0000_0063);
        let s3 = Arc::clone(&sync);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            s3.finish_thread(99, 42);
        });
        assert_eq!(sync.join_thread(0x7000_0000_0063), Some(42));
    }

    #[test]
    fn shared_alloc_disjoint_parallel() {
        let alloc = SharedAlloc::new(0x1_0000_0000, 0x1000_0000);
        let mut handles = Vec::new();
        for _ in 0..4 {
            let a = Arc::clone(&alloc);
            handles.push(std::thread::spawn(move || {
                let mut addrs = Vec::new();
                for _ in 0..250 {
                    addrs.push(a.alloc(64, 16).unwrap());
                }
                addrs
            }));
        }
        let mut all = Vec::new();
        for h in handles {
            all.extend(h.join().unwrap());
        }
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 1000);
    }
}
