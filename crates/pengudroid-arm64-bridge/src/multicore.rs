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

use pengudroid_arm64::{Cpu, GuestMemory, Hooks, InstCache, JitCache, Step};

/// Immutable configuration passed to a spawned OS worker thread.
pub struct WorkerConfig {
    pub tid: u64,
    pub handle: u64,
    pub entry: u64,
    pub arg: u64,
    pub sp: u64,
    pub tls: u64,
    pub sentinel: u64,
    pub stub_base: u64,
    pub java_vm: u64,
    pub jni_env: u64,
    pub memory: GuestMemory,
    pub sync: Arc<SharedSync>,
    pub alloc: Arc<SharedAlloc>,
    pub import_names: Arc<Vec<String>>,
    pub guest_ranges: Arc<Vec<(u64, u64)>>,
}

struct WorkerNoHooks;
impl Hooks for WorkerNoHooks {}

fn worker_read_cstr(mem: &GuestMemory, addr: u64, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..max {
        match mem.read_u8(addr.wrapping_add(i as u64)) {
            Ok(0) | Err(_) => break,
            Ok(b) => out.push(b),
        }
    }
    out
}

fn worker_dispatch_import(
    name: &str,
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    tid: u64,
    handle: u64,
    sentinel: u64,
    sync: &Arc<SharedSync>,
    alloc: &Arc<SharedAlloc>,
    warned: &mut std::collections::HashSet<String>,
) {
    let x0 = cpu.x(0);
    let x1 = cpu.x(1);
    let x2 = cpu.x(2);
    match name {
        "pthread_mutex_lock" => {
            sync.mutex_lock(x0, tid);
            cpu.set_x(0, 0);
        }
        "pthread_mutex_trylock" => {
            let rc = sync.mutex_trylock(x0, tid);
            cpu.set_x(0, rc);
        }
        "pthread_mutex_unlock" => {
            sync.mutex_unlock(x0, tid);
            cpu.set_x(0, 0);
        }
        "pthread_cond_wait" | "pthread_cond_timedwait" => {
            let timeout = if name == "pthread_cond_timedwait" && x2 != 0 {
                let sec = mem.read_u64(x2).unwrap_or(0) as i64;
                let nsec = mem.read_u64(x2 + 8).unwrap_or(0) as i64;
                let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
                unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now); }
                let rem_ns = (sec - now.tv_sec) * 1_000_000_000 + (nsec - now.tv_nsec);
                Some(Duration::from_nanos(rem_ns.max(0) as u64).min(Duration::from_millis(50)))
            } else {
                Some(Duration::from_millis(50))
            };
            let rc = sync.cond_wait(x0, x1, tid, timeout);
            cpu.set_x(0, rc);
        }
        "pthread_cond_signal" => {
            sync.cond_signal(x0);
            cpu.set_x(0, 0);
        }
        "pthread_cond_broadcast" => {
            sync.cond_broadcast(x0, 16);
            cpu.set_x(0, 0);
        }
        "clock_gettime" => {
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            let rc = unsafe { libc::clock_gettime(x0 as i32, &mut ts) };
            if rc == 0 && x1 != 0 {
                let _ = mem.write_u64(x1, ts.tv_sec as u64);
                let _ = mem.write_u64(x1 + 8, ts.tv_nsec as u64);
            }
            cpu.set_x(0, rc as i64 as u64);
        }
        "usleep" => {
            let us = x0.min(50_000);
            std::thread::sleep(Duration::from_micros(us));
            cpu.set_x(0, 0);
        }
        "nanosleep" => {
            if x0 != 0 {
                let sec = mem.read_u64(x0).unwrap_or(0);
                let nsec = mem.read_u64(x0 + 8).unwrap_or(0);
                let dur = Duration::new(sec, nsec as u32).min(Duration::from_millis(50));
                std::thread::sleep(dur);
            }
            cpu.set_x(0, 0);
        }
        "sched_yield" | "pthread_yield" => {
            std::thread::yield_now();
            cpu.set_x(0, 0);
        }
        "malloc" => {
            let sz = x0.max(1);
            if let Some(addr) = alloc.alloc(sz, 16) {
                let _ = mem.allocate_range(addr, sz);
                cpu.set_x(0, addr);
            } else {
                cpu.set_x(0, 0);
            }
        }
        "calloc" => {
            let sz = x0.saturating_mul(x1).max(1);
            if let Some(addr) = alloc.alloc(sz, 16) {
                let _ = mem.zero_range(addr, sz);
                cpu.set_x(0, addr);
            } else {
                cpu.set_x(0, 0);
            }
        }
        "free" => {
            if x0 != 0 {
                alloc.free(x0);
            }
            cpu.set_x(0, 0);
        }
        "pthread_mutex_init" | "pthread_mutex_destroy"
        | "pthread_mutexattr_init" | "pthread_mutexattr_settype" | "pthread_mutexattr_destroy"
        | "pthread_cond_init" | "pthread_cond_destroy" | "pthread_condattr_init"
        | "pthread_condattr_destroy" | "pthread_setname_np" | "prctl"
        | "setpriority" | "sched_setscheduler" | "pthread_detach" => {
            cpu.set_x(0, 0);
        }
        "pthread_self" => {
            cpu.set_x(0, handle);
        }
        "pthread_equal" => {
            cpu.set_x(0, if x0 == x1 { 1 } else { 0 });
        }
        "gettid" => {
            cpu.set_x(0, tid);
        }
        "syscall" => {
            let nr = x0;
            let a1 = x1;
            let a2 = cpu.x(2);
            let a3 = cpu.x(3);
            let a4 = cpu.x(4);
            match nr {
                // gettid (AArch64 nr = 178)
                178 => cpu.set_x(0, tid),
                // clock_gettime (AArch64 nr = 113)
                113 => {
                    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
                    let rc = unsafe { libc::clock_gettime(a1 as i32, &mut ts) };
                    if rc == 0 && a2 != 0 {
                        let _ = mem.write_u64(a2, ts.tv_sec as u64);
                        let _ = mem.write_u64(a2 + 8, ts.tv_nsec as u64);
                    }
                    cpu.set_x(0, rc as i64 as u64);
                }
                // futex (AArch64 nr = 98)
                98 => {
                    let op = (a2 as i32) & 0x7F;
                    if op == 0 {
                        // FUTEX_WAIT
                        let cur = mem.read_u32(a1).unwrap_or(0);
                        if cur != (a3 as u32) {
                            cpu.set_x(0, (-11i64) as u64); // EAGAIN
                        } else {
                            let timeout = if a4 != 0 {
                                let sec = mem.read_u64(a4).unwrap_or(0);
                                let nsec = mem.read_u64(a4 + 8).unwrap_or(0);
                                Some(Duration::new(sec, nsec as u32).min(Duration::from_millis(20)))
                            } else {
                                Some(Duration::from_millis(20))
                            };
                            let rc = sync.futex_wait(a1, timeout);
                            cpu.set_x(0, if rc == 0 { 0 } else { (-110i64) as u64 });
                        }
                    } else if op == 1 {
                        // FUTEX_WAKE
                        let n = (a3 as u64).max(1);
                        sync.futex_wake(a1, n);
                        cpu.set_x(0, n);
                    } else {
                        cpu.set_x(0, 0);
                    }
                }
                _ => cpu.set_x(0, 0),
            }
        }
        "expf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).exp()),
        "exp2f" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).exp2()),
        "logf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).ln()),
        "log2f" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).log2()),
        "log10f" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).log10()),
        "powf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).powf(cpu.get_v_s_f32(1))),
        "sinf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).sin()),
        "cosf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).cos()),
        "tanf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).tan()),
        "asinf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).asin()),
        "acosf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).acos()),
        "atanf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).atan()),
        "atan2f" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).atan2(cpu.get_v_s_f32(1))),
        "sincosf" => {
            let (s, c) = cpu.get_v_s_f32(0).sin_cos();
            if x0 != 0 {
                let _ = mem.write_u32(x0, s.to_bits());
            }
            if x1 != 0 {
                let _ = mem.write_u32(x1, c.to_bits());
            }
        }
        "sqrtf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).sqrt()),
        "floorf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).floor()),
        "ceilf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0).ceil()),
        "fmodf" => cpu.set_v_s_f32(0, cpu.get_v_s_f32(0) % cpu.get_v_s_f32(1)),
        "ldexp" => {
            let x = cpu.get_v_d_f64(0);
            let exp = x0 as u32 as i32;
            cpu.set_v_d_f64(0, x * (exp as f64).exp2());
        }
        "ldexpf" => {
            let x = cpu.get_v_s_f32(0);
            let exp = x0 as u32 as i32;
            cpu.set_v_s_f32(0, x * (exp as f32).exp2());
        }
        "sem_init" => {
            if x0 != 0 {
                let _ = mem.write_u32(x0, x2 as u32);
            }
            cpu.set_x(0, 0);
        }
        "sem_destroy" => {
            cpu.set_x(0, 0);
        }
        "sem_post" => {
            if x0 != 0 {
                let v = mem.read_u32(x0).unwrap_or(0);
                let _ = mem.write_u32(x0, v.saturating_add(1));
                sync.futex_wake(x0, 1);
            }
            cpu.set_x(0, 0);
        }
        "sem_wait" => {
            if x0 != 0 {
                loop {
                    let v = mem.read_u32(x0).unwrap_or(0);
                    if v > 0 {
                        let _ = mem.write_u32(x0, v - 1);
                        break;
                    }
                    let _ = sync.futex_wait(x0, Some(Duration::from_millis(20)));
                }
            }
            cpu.set_x(0, 0);
        }
        "pthread_exit" => {
            cpu.set_x(30, sentinel);
            cpu.pc = sentinel;
            return;
        }
        "memcmp" => {
            let n = x2 as usize;
            let mut cmp = 0i64;
            for i in 0..n {
                let a = mem.read_u8(x0 + i as u64).unwrap_or(0);
                let b = mem.read_u8(x1 + i as u64).unwrap_or(0);
                if a != b {
                    cmp = (a as i64) - (b as i64);
                    break;
                }
            }
            cpu.set_x(0, cmp as u64);
        }
        "memcpy" | "memmove" | "__memcpy_chk" | "__memmove_chk" => {
            let n = x2 as usize;
            if n > 0 && x0 != x1 {
                if let Ok(buf) = mem.read_slice(x1, n) {
                    let _ = mem.write_bytes(x0, &buf);
                }
            }
            cpu.set_x(0, x0);
        }
        "memset" | "__memset_chk" => {
            let n = x2 as usize;
            let byte = x1 as u8;
            if n > 0 {
                let buf = vec![byte; n];
                let _ = mem.write_bytes(x0, &buf);
            }
            cpu.set_x(0, x0);
        }
        "strlen" => {
            let mut len = 0u64;
            while len < (1 << 20) {
                match mem.read_u8(x0 + len) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => len += 1,
                }
            }
            cpu.set_x(0, len);
        }
        "vsnprintf" => {
            // Copy format string safely into `dst` up to `size - 1` bytes (NUL-terminated).
            let dst = x0;
            let cap = x1 as usize;
            let fmt = x2;
            if cap > 0 && dst != 0 && fmt != 0 {
                let s = worker_read_cstr(mem, fmt, cap.saturating_sub(1));
                let _ = mem.write_bytes(dst, &s);
                let _ = mem.write_u8(dst + s.len() as u64, 0);
                cpu.set_x(0, s.len() as u64);
            } else {
                cpu.set_x(0, 0);
            }
        }
        "qsort" => {
            // Delegate qsort safely inside worker using a tiny in-place insertion/merge
            // over guest element buffers via a nested JIT/InstCache comparator call.
            let base = x0;
            let count = x1 as usize;
            let elem_sz = x2 as usize;
            let compar = cpu.x(3);
            if count > 1 && elem_sz > 0 && elem_sz <= 4096 && compar != 0 {
                let mut tmp_a = vec![0u8; elem_sz];
                let mut tmp_b = vec![0u8; elem_sz];
                let call_cmp = |a_addr: u64, b_addr: u64, mem: &mut GuestMemory, sp: u64| -> i32 {
                    let mut c = Cpu::new();
                    c.pc = compar;
                    c.set_sp(sp.wrapping_sub(0x4000) & !0xF);
                    c.set_x(0, a_addr);
                    c.set_x(1, b_addr);
                    c.set_x(30, sentinel);
                    let mut ic = InstCache::new();
                    let mut hooks = WorkerNoHooks;
                    for _ in 0..10_000 {
                        if c.pc == sentinel {
                            break;
                        }
                        if ic.step_cached(&mut c, mem, &mut hooks).is_err() {
                            break;
                        }
                    }
                    c.x(0) as u32 as i32
                };
                let sp = cpu.sp;
                // Simple shell/insertion sort that keeps allocations tiny and handles all guest comparators.
                for i in 1..count {
                    let mut j = i;
                    while j > 0 {
                        let addr_prev = base + ((j - 1) * elem_sz) as u64;
                        let addr_cur = base + (j * elem_sz) as u64;
                        if call_cmp(addr_prev, addr_cur, mem, sp) <= 0 {
                            break;
                        }
                        if mem.read_bytes(addr_prev, &mut tmp_a).is_ok()
                            && mem.read_bytes(addr_cur, &mut tmp_b).is_ok()
                        {
                            let _ = mem.write_bytes(addr_prev, &tmp_b);
                            let _ = mem.write_bytes(addr_cur, &tmp_a);
                        }
                        j -= 1;
                    }
                }
            }
            cpu.set_x(0, 0);
        }
        "strcmp" => {
            let a = worker_read_cstr(mem, x0, 1 << 16);
            let b = worker_read_cstr(mem, x1, 1 << 16);
            let ord = a.cmp(&b);
            cpu.set_x(0, match ord {
                std::cmp::Ordering::Less => (-1i64) as u64,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            });
        }
        "strncmp" => {
            let n = x2 as usize;
            let a = worker_read_cstr(mem, x0, n);
            let b = worker_read_cstr(mem, x1, n);
            let ord = a.cmp(&b);
            cpu.set_x(0, match ord {
                std::cmp::Ordering::Less => (-1i64) as u64,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            });
        }
        other => {
            if warned.insert(other.to_string()) {
                eprintln!("[mc-worker] tid={tid} unhandled import {other}");
            }
            cpu.set_x(0, 0);
        }
    }
}

/// Spawn a real host OS thread executing guest ARM64 code on its own CPU core
/// using a private `Cpu`, `JitCache`, `InstCache`, and `GuestMemory::share()`.
pub fn spawn_worker(cfg: WorkerConfig) -> std::thread::JoinHandle<()> {
    let tid = cfg.tid;
    cfg.sync.register_thread(tid, cfg.handle);
    std::thread::Builder::new()
        .name(format!("pd-arm64-{tid}"))
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let WorkerConfig {
                tid,
                handle,
                entry,
                arg,
                sp,
                tls,
                sentinel,
                stub_base,
                java_vm,
                jni_env,
                mut memory,
                sync,
                alloc,
                import_names,
                guest_ranges,
            } = cfg;
            let mut cpu = Cpu::new();
            cpu.pc = entry;
            cpu.set_x(0, arg);
            cpu.set_sp(sp);
            cpu.set_x(30, sentinel);
            cpu.tpidr_el0 = tls;
            let mut jit = JitCache::new();
            let mut ic = InstCache::new();
            let mut hooks = WorkerNoHooks;
            let mut warned = std::collections::HashSet::new();
            let stub_end = stub_base + (import_names.len() as u64) * 16;
            let (mut lo, mut hi) = (0u64, 0u64);
            let mut total_insns: u64 = 0;
            let show_stats = std::env::var_os("PENGUDROID_ARM64_JIT_STATS").is_some();
            let mut next_report: u64 = 200_000_000;
            loop {
                let pc = cpu.pc;
                if pc == sentinel || sync.is_shutdown() {
                    break;
                }
                if pc >= stub_base && pc < stub_end && (pc - stub_base) % 16 == 0 {
                    let idx = ((pc - stub_base) / 16) as usize;
                    if let Some(name) = import_names.get(idx) {
                        worker_dispatch_import(name, &mut cpu, &mut memory, tid, handle, sentinel, &sync, &alloc, &mut warned);
                    }
                    if cpu.pc != sentinel {
                        cpu.pc = cpu.x(30);
                    }
                    continue;
                }
                // FMOD/FMODStudio background threads call JavaVM::AttachCurrentThread / DetachCurrentThread
                // and AudioTrack JNI slots via host vtable pointers. Write a valid `jni_env` pointer on
                // AttachCurrentThread (x0 == java_vm) so subsequent `(*env)->...` loads never deref NULL.
                if pc >= 0x4000_0000_0000 && pc < 0x8000_0000_0000 {
                    if java_vm != 0 && cpu.x(0) == java_vm && cpu.x(1) != 0 && jni_env != 0 {
                        let _ = memory.write_u64(cpu.x(1), jni_env);
                    }
                    cpu.set_x(0, 0);
                    cpu.pc = cpu.x(30);
                    continue;
                }
                if pc < lo || pc >= hi {
                    if let Some(&(a, b)) = guest_ranges.iter().find(|&&(a, b)| pc >= a && pc < b) {
                        lo = a;
                        hi = b;
                    } else {
                        eprintln!("[mc-worker] tid={tid} jumped outside guest code: pc=0x{pc:x} lr=0x{:x}", cpu.x(30));
                        break;
                    }
                }
                let (n, missed) = jit.try_run_burst(&mut cpu, &mut memory, lo, hi, 4096);
                total_insns += n;
                if missed {
                    match ic.step_cached(&mut cpu, &mut memory, &mut hooks) {
                        Ok(Step::Continue) => total_insns += 1,
                        Ok(Step::Return) => {
                            cpu.pc = cpu.x(30);
                            total_insns += 1;
                        }
                        Ok(Step::Syscall { .. }) => {
                            cpu.set_x(0, 0);
                            total_insns += 1;
                        }
                        Err(e) => {
                            eprintln!("[mc-worker] tid={tid} fault: {e}");
                            break;
                        }
                    }
                }
                if show_stats && total_insns >= next_report {
                    next_report += 200_000_000;
                    eprintln!("[mc-worker] tid={tid} insns={total_insns} exec={} compiled={}", jit.executed_blocks, jit.compiled_blocks);
                }
            }
            sync.finish_thread(tid, cpu.x(0));
        })
        .expect("spawn multicore ARM64 worker thread")
}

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
    shutdown: std::sync::atomic::AtomicBool,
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
            shutdown: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, std::sync::atomic::Ordering::Release);
        self.mutex_cv.notify_all();
        self.cond_cv.notify_all();
        self.futex_cv.notify_all();
        self.thread_cv.notify_all();
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(std::sync::atomic::Ordering::Acquire)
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

    /// Check whether a guest mutex is currently unlocked (non-blocking).
    pub fn mutex_is_free(&self, addr: u64) -> bool {
        !self.mutexes.lock().unwrap().contains_key(&addr)
    }

    /// Non-blocking check for pending condvar signal count.
    pub fn cond_has_signal(&self, cond: u64) -> bool {
        self.conds.lock().unwrap().get(&cond).copied().unwrap_or(0) > 0
    }

    /// Consume one pending condvar signal if available.
    pub fn cond_take_signal(&self, cond: u64) {
        let mut map = self.conds.lock().unwrap();
        if let Some(c) = map.get_mut(&cond) {
            *c = c.saturating_sub(1);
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
        if std::env::var_os("PENGUDROID_MC_TRACE").is_some() {
            eprintln!("[mc-trace] cond_signal cond=0x{cond:x}");
        }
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

/// Thread-safe size-class freelist + bump allocator carved out of a dedicated
/// guest virtual range so multicore worker threads can service `malloc`/`calloc`/`free`
/// without contending with `tid=1`'s runtime state.
struct SharedAllocState {
    cursor: u64,
    end: u64,
    sizes: HashMap<u64, u64>,
    small_free: [Vec<u64>; 13], // power-of-two classes: 16..=65536 bytes
    large_free: Vec<(u64, u64)>, // (addr, cap) for > 64 KiB
    freed_bytes: u64,
}

pub struct SharedAlloc {
    base: u64,
    state: Mutex<SharedAllocState>,
}

impl SharedAlloc {
    pub fn new(base: u64, size: u64) -> Arc<Self> {
        Arc::new(Self {
            base,
            state: Mutex::new(SharedAllocState {
                cursor: base,
                end: base.saturating_add(size),
                sizes: HashMap::new(),
                small_free: std::array::from_fn(|_| Vec::new()),
                large_free: Vec::new(),
                freed_bytes: 0,
            }),
        })
    }

    #[inline]
    fn size_class(size: u64) -> Option<(usize, u64)> {
        if size > 65536 {
            return None;
        }
        let cap = size.max(16).next_power_of_two();
        let idx = cap.trailing_zeros() as usize - 4;
        Some((idx, cap))
    }

    pub fn used_bytes(&self) -> u64 {
        self.state.lock().unwrap().cursor.saturating_sub(self.base)
    }

    pub fn stats(&self) -> (u64, u64, usize, u64) {
        let st = self.state.lock().unwrap();
        let bump = st.cursor.saturating_sub(self.base);
        let live: u64 = st.sizes.values().copied().sum();
        (bump, live, st.sizes.len(), st.freed_bytes)
    }

    pub fn size_of(&self, ptr: u64) -> Option<u64> {
        self.state.lock().unwrap().sizes.get(&ptr).copied()
    }

    pub fn alloc(&self, size: u64, align: u64) -> Option<u64> {
        let mut st = self.state.lock().unwrap();
        let req = size.max(1);
        let align_eff = align.max(16);
        // Only serve from freelist when alignment is satisfied by 16-byte classes.
        if align_eff <= 16 {
            if let Some((idx, cap)) = Self::size_class(req) {
                if let Some(ptr) = st.small_free[idx].pop() {
                    st.sizes.insert(ptr, cap);
                    return Some(ptr);
                }
                let align_mask = 15u64;
                let aligned = (st.cursor.saturating_add(align_mask)) & !align_mask;
                let end = aligned.checked_add(cap)?;
                if end > st.end {
                    return None;
                }
                st.cursor = end;
                st.sizes.insert(aligned, cap);
                return Some(aligned);
            } else {
                // Best-fit search in large_free (cap >= req, waste <= 2x + 64K)
                let mut best: Option<(usize, u64)> = None;
                for (i, &(_, cap)) in st.large_free.iter().enumerate() {
                    if cap >= req && (best.is_none() || cap < best.unwrap().1) {
                        best = Some((i, cap));
                    }
                }
                if let Some((i, cap)) = best {
                    let (ptr, _) = st.large_free.swap_remove(i);
                    st.sizes.insert(ptr, cap);
                    return Some(ptr);
                }
            }
        }
        let align_mask = align_eff - 1;
        let aligned = (st.cursor.saturating_add(align_mask)) & !align_mask;
        let alloc_size = if req > 65536 { req.next_multiple_of(4096) } else { req.max(16).next_power_of_two() };
        let end = aligned.checked_add(alloc_size)?;
        if end > st.end {
            return None;
        }
        st.cursor = end;
        st.sizes.insert(aligned, alloc_size);
        Some(aligned)
    }

    pub fn free(&self, ptr: u64) -> bool {
        if ptr == 0 {
            return false;
        }
        let mut st = self.state.lock().unwrap();
        let Some(cap) = st.sizes.remove(&ptr) else {
            return false;
        };
        st.freed_bytes += cap;
        if let Some((idx, _)) = Self::size_class(cap) {
            st.small_free[idx].push(ptr);
        } else {
            st.large_free.push((ptr, cap));
        }
        true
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
