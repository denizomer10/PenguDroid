//! Sparse little-endian guest memory for the AArch64 interpreter.

use std::collections::HashMap;
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};

/// Small fast hasher for page keys (multiplicative/rotate mix, like FxHash).
/// Page keys are page-aligned addresses, so the low bits carry no entropy;
/// HashMap's default SipHash would dominate the cost of every guest load.
#[derive(Default)]
struct FxHasher {
    hash: usize,
}

const FX_SEED: usize = 0x517c_c1b7_2722_0a95;

impl FxHasher {
    fn add(&mut self, word: usize) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(FX_SEED);
    }
}

impl Hasher for FxHasher {
    fn finish(&self) -> u64 {
        self.hash as u64
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.add(b as usize);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.add((i >> 12) as usize);
    }
    fn write_usize(&mut self, i: usize) {
        self.add(i);
    }
}

type FxBuildHasher = BuildHasherDefault<FxHasher>;

/// Size of a guest memory page.
pub const PAGE_SIZE: usize = 4096;

/// Highest exclusive address accepted in the low (user) canonical half.
pub const MAX_USER_ADDR: u64 = 1 << 48;

/// Sanity cap for a single mapping request (256 MiB).
pub const MAX_MAP_BYTES: u64 = 256 * 1024 * 1024;

/// Errors produced by guest memory accesses and mappings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryError {
    /// The access is outside the architected/canonical address range.
    InvalidAddress(u64),
    /// The requested region includes address zero or is otherwise forbidden.
    ForbiddenAddress(u64),
    /// The region is unreasonably large.
    RegionTooLarge(u64),
    /// An accessed page has not been mapped.
    Unmapped(u64),
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MemoryError::InvalidAddress(a) => write!(f, "invalid guest address 0x{a:x}"),
            MemoryError::ForbiddenAddress(a) => write!(f, "forbidden guest address 0x{a:x}"),
            MemoryError::RegionTooLarge(n) => write!(f, "guest region too large ({n} bytes)"),
            MemoryError::Unmapped(a) => write!(f, "unmapped guest address 0x{a:x}"),
        }
    }
}

impl std::error::Error for MemoryError {}

/// A simple little-endian memory interface.
pub trait Memory {
    fn read_bytes(&self, addr: u64, dst: &mut [u8]) -> Result<(), MemoryError>;
    fn write_bytes(&mut self, addr: u64, src: &[u8]) -> Result<(), MemoryError>;

    fn read_u8(&self, addr: u64) -> Result<u8, MemoryError> {
        let mut b = [0u8; 1];
        self.read_bytes(addr, &mut b)?;
        Ok(b[0])
    }

    fn read_u16(&self, addr: u64) -> Result<u16, MemoryError> {
        let mut b = [0u8; 2];
        self.read_bytes(addr, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    fn read_u32(&self, addr: u64) -> Result<u32, MemoryError> {
        let mut b = [0u8; 4];
        self.read_bytes(addr, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&self, addr: u64) -> Result<u64, MemoryError> {
        let mut b = [0u8; 8];
        self.read_bytes(addr, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn write_u8(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        self.write_bytes(addr, &[value])
    }

    fn write_u16(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        self.write_bytes(addr, &value.to_le_bytes())
    }

    fn write_u32(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        self.write_bytes(addr, &value.to_le_bytes())
    }

    fn write_u64(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        self.write_bytes(addr, &value.to_le_bytes())
    }

    fn read_slice(&self, addr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
        let mut out = vec![0u8; len];
        self.read_bytes(addr, &mut out)?;
        Ok(out)
    }

    fn write_slice(&mut self, addr: u64, data: &[u8]) -> Result<(), MemoryError> {
        self.write_bytes(addr, data)
    }
}

/// Sparse 4 KiB page map backed by a hash map.
///
/// Each mapped page is an individually boxed `[u8; 4096]`, so placing ELF
/// segments at arbitrary user virtual addresses does not require a huge
/// contiguous allocation. Address zero (the first page) is intentionally
/// rejected to catch null-pointer load bugs.
/// Lowest address treated as host-process memory when `host_access` is enabled. Guest
/// segments/heaps stay well below this; Linux executable/heap/stack mappings live above it.
pub const HOST_ACCESS_MIN: u64 = 0x4000_0000_0000;

/// Number of entries in the direct-mapped guest TLB (must be a power of two).
pub const TLB_SIZE: usize = 1024;
pub const TLB_MASK: usize = TLB_SIZE - 1;

/// One direct-mapped TLB entry mapping a 4 KiB guest page address to the host
/// pointer of its backing `[u8; PAGE_SIZE]`. `tag == u64::MAX` means empty.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TlbEntry {
    pub tag: u64,
    pub ptr: u64,
}

impl Default for TlbEntry {
    fn default() -> Self {
        Self { tag: u64::MAX, ptr: 0 }
    }
}

pub struct GuestMemory {
    /// Shared page table. Each mapped 4 KiB page lives inside a heap `Box` that
    /// is never replaced or dropped while mapped (`map_zero` zeroes existing
    /// boxes in place), so raw page pointers cached in per-thread TLBs stay
    /// valid even when other threads map new pages concurrently.
    pages: std::sync::Arc<std::sync::RwLock<HashMap<u64, Box<[u8; PAGE_SIZE]>, FxBuildHasher>>>,
    /// Direct-mapped 1024-entry per-thread TLB for fast interpreter and
    /// inline-JIT loads/stores (zero locks on TLB hit).
    pub tlb: Box<[TlbEntry; TLB_SIZE]>,
    /// Per-thread last-page caches. See `pages` safety note above.
    read_cache: std::cell::UnsafeCell<Option<(u64, usize)>>,
    write_cache: std::cell::UnsafeCell<Option<(u64, usize)>>,
    fetch_cache: std::cell::UnsafeCell<Option<(u64, usize)>>,
    /// When true, reads/writes to high host addresses (JNIEnv tables, Java objects held by the
    /// in-process JNI host) are forwarded to the live host process memory. Off by default.
    pub host_access: bool,
}

impl Default for GuestMemory {
    fn default() -> Self {
        Self {
            pages: std::sync::Arc::new(std::sync::RwLock::new(HashMap::default())),
            tlb: vec![TlbEntry::default(); TLB_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
            read_cache: std::cell::UnsafeCell::new(None),
            write_cache: std::cell::UnsafeCell::new(None),
            fetch_cache: std::cell::UnsafeCell::new(None),
            host_access: false,
        }
    }
}

impl Clone for GuestMemory {
    fn clone(&self) -> Self {
        let pages_copy = self.pages.read().unwrap().clone();
        Self {
            pages: std::sync::Arc::new(std::sync::RwLock::new(pages_copy)),
            host_access: self.host_access,
            // Never copy raw-pointer caches: they point into `self.pages`.
            tlb: vec![TlbEntry::default(); TLB_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
            read_cache: std::cell::UnsafeCell::new(None),
            write_cache: std::cell::UnsafeCell::new(None),
            fetch_cache: std::cell::UnsafeCell::new(None),
        }
    }
}

// SAFETY: `pages` is `Arc<RwLock<_>>`, and the raw-pointer caches (`tlb`,
// `read_cache`, `write_cache`, `fetch_cache`) are strictly per-instance and
// only ever point to heap-pinned `[u8; PAGE_SIZE]` boxes owned by `pages`.
unsafe impl Send for GuestMemory {}

impl fmt::Debug for GuestMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let len = self.pages.read().map(|p| p.len()).unwrap_or(0);
        f.debug_struct("GuestMemory")
            .field("pages", &len)
            .finish()
    }
}

impl GuestMemory {
    /// Create an empty guest address space.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a thread-local view sharing the same backing guest RAM with a
    /// fresh private TLB and page caches (for real multicore execution).
    pub fn share(&self) -> Self {
        Self {
            pages: std::sync::Arc::clone(&self.pages),
            host_access: self.host_access,
            tlb: vec![TlbEntry::default(); TLB_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
            read_cache: std::cell::UnsafeCell::new(None),
            write_cache: std::cell::UnsafeCell::new(None),
            fetch_cache: std::cell::UnsafeCell::new(None),
        }
    }

    /// Number of mapped 4 KiB pages.
    pub fn page_count(&self) -> usize {
        self.pages.read().unwrap().len()
    }

    /// Whether the page containing `addr` is mapped.
    pub fn is_mapped(&self, addr: u64) -> bool {
        if addr >= MAX_USER_ADDR {
            return false;
        }
        let page = addr & !(PAGE_SIZE as u64 - 1);
        self.pages.read().unwrap().contains_key(&page)
    }

    fn validate_range(addr: u64, len: usize) -> Result<u64, MemoryError> {
        if addr >= MAX_USER_ADDR {
            return Err(MemoryError::InvalidAddress(addr));
        }
        let len64 = len as u64;
        let end = addr
            .checked_add(len64)
            .ok_or(MemoryError::InvalidAddress(addr))?;
        if end > MAX_USER_ADDR {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Ok(end)
    }

    fn validate_map(addr: u64, size: u64) -> Result<u64, MemoryError> {
        if size > MAX_MAP_BYTES {
            return Err(MemoryError::RegionTooLarge(size));
        }
        if addr == 0 {
            return Err(MemoryError::ForbiddenAddress(addr));
        }
        if addr >= MAX_USER_ADDR {
            return Err(MemoryError::InvalidAddress(addr));
        }
        let end = addr
            .checked_add(size)
            .ok_or(MemoryError::InvalidAddress(addr))?;
        if end > MAX_USER_ADDR {
            return Err(MemoryError::InvalidAddress(addr));
        }
        if (addr & !((PAGE_SIZE as u64) - 1)) == 0 {
            return Err(MemoryError::ForbiddenAddress(addr));
        }
        Ok(end)
    }

    fn new_page() -> Box<[u8; PAGE_SIZE]> {
        Box::new([0u8; PAGE_SIZE])
    }

    /// Ensure all pages covering `[addr, addr + size)` exist, zeroing only
    /// newly allocated pages. Existing page contents are preserved.
    pub fn allocate_range(&mut self, addr: u64, size: u64) -> Result<(), MemoryError> {
        if size == 0 {
            return Ok(());
        }
        let end = Self::validate_map(addr, size)?;
        let start_page = addr & !(PAGE_SIZE as u64 - 1);
        let last_page = (end - 1) & !(PAGE_SIZE as u64 - 1);
        let mut page = start_page;
        let mut pages = self.pages.write().unwrap();
        loop {
            pages.entry(page).or_insert_with(Self::new_page);
            if page == last_page {
                break;
            }
            page += PAGE_SIZE as u64;
        }
        Ok(())
    }

    /// Zero `[addr, addr + size)` exactly without disturbing adjacent live
    /// allocations that share the same 4 KiB page.
    pub fn zero_range(&mut self, addr: u64, size: u64) -> Result<(), MemoryError> {
        if size == 0 {
            return Ok(());
        }
        self.allocate_range(addr, size)?;
        let end = addr.checked_add(size).ok_or(MemoryError::InvalidAddress(addr))?;
        let mut cur = addr;
        let pages = self.pages.read().unwrap();
        while cur < end {
            let page_addr = cur & !(PAGE_SIZE as u64 - 1);
            let off = (cur - page_addr) as usize;
            let n = (end - cur).min((PAGE_SIZE - off) as u64) as usize;
            let page = pages.get(&page_addr).ok_or(MemoryError::Unmapped(page_addr))?;
            // SAFETY: single-page range verified above; we hold `pages` read lock
            // and this writes only the caller's owned `[cur, cur + n)` byte slice.
            unsafe {
                std::ptr::write_bytes(page.as_ptr().add(off) as *mut u8, 0, n);
            }
            cur += n as u64;
        }
        Ok(())
    }

    /// Map `[addr, addr + size)` as zero-filled pages, zeroing any previously
    /// mapped pages in place (keeping backing `Box` pointers valid across
    /// concurrent `GuestMemory::share()` views).
    pub fn map_zero(&mut self, addr: u64, size: u64) -> Result<(), MemoryError> {
        if size == 0 {
            return Ok(());
        }
        let end = Self::validate_map(addr, size)?;
        let start_page = addr & !(PAGE_SIZE as u64 - 1);
        let last_page = (end - 1) & !(PAGE_SIZE as u64 - 1);
        let mut page = start_page;
        let mut pages = self.pages.write().unwrap();
        loop {
            match pages.get_mut(&page) {
                Some(existing) => existing.fill(0),
                None => { pages.insert(page, Self::new_page()); }
            }
            if page == last_page {
                break;
            }
            page += PAGE_SIZE as u64;
        }
        Ok(())
    }

    /// Map and populate a region from a byte slice.
    pub fn map_region(&mut self, addr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.map_zero(addr, bytes.len() as u64)?;
        self.write_bytes(addr, bytes)
    }

    /// Map a single page containing `addr` if it is not already mapped.
    pub fn map_page_for(&mut self, addr: u64) -> Result<(), MemoryError> {
        let page = addr & !(PAGE_SIZE as u64 - 1);
        if page == 0 || page >= MAX_USER_ADDR {
            return Err(MemoryError::ForbiddenAddress(addr));
        }
        self.pages.write().unwrap().entry(page).or_insert_with(Self::new_page);
        Ok(())
    }

    fn check_mapped(&self, addr: u64, len: usize) -> Result<(), MemoryError> {
        if len == 0 {
            return Self::validate_range(addr, 0).map(|_| ());
        }
        let end = Self::validate_range(addr, len)?;
        let start_page = addr & !(PAGE_SIZE as u64 - 1);
        let last_page = (end - 1) & !(PAGE_SIZE as u64 - 1);
        let mut page = start_page;
        let pages = self.pages.read().unwrap();
        loop {
            if !pages.contains_key(&page) {
                return Err(MemoryError::Unmapped(page));
            }
            if page == last_page {
                break;
            }
            page += PAGE_SIZE as u64;
        }
        Ok(())
    }

    fn cached_page_ptr(&self, page_addr: u64) -> Result<*const [u8; PAGE_SIZE], MemoryError> {
        // SAFETY: see `read_cache` field docs.
        let cached = unsafe { &*self.read_cache.get() };
        if let Some((cached_page, addr)) = cached {
            if *cached_page == page_addr {
                return Ok(*addr as *const [u8; PAGE_SIZE]);
            }
        }
        let pages = self.pages.read().unwrap();
        let page = pages.get(&page_addr).ok_or(MemoryError::Unmapped(page_addr))?;
        let ptr: *const [u8; PAGE_SIZE] = &**page;
        unsafe { *self.read_cache.get() = Some((page_addr, ptr as usize)); }
        Ok(ptr)
    }

    /// Fast instruction fetch: single-page unaligned-safe u32 read via the
    /// read cache, falling back to `read_bytes` across page boundaries.
    pub fn fetch_u32(&self, addr: u64) -> Result<u32, MemoryError> {
        if self.host_access && addr >= HOST_ACCESS_MIN {
            // SAFETY: caller opted into shared host-memory access.
            return Ok(unsafe { std::ptr::read_unaligned(addr as *const u32) });
        }
        Self::validate_range(addr, 4)?;
        let page_addr = addr & !(PAGE_SIZE as u64 - 1);
        let off = (addr - page_addr) as usize;
        if off + 4 <= PAGE_SIZE {
            // SAFETY: see `read_cache` docs; backing boxes are pinned in place.
            let cached = unsafe { &*self.fetch_cache.get() };
            let ptr: *const [u8; PAGE_SIZE] = match cached {
                Some((cached_page, a)) if *cached_page == page_addr => *a as *const [u8; PAGE_SIZE],
                _ => {
                    let pages = self.pages.read().unwrap();
                    let page = pages.get(&page_addr).ok_or(MemoryError::Unmapped(page_addr))?;
                    let ptr: *const [u8; PAGE_SIZE] = &**page;
                    unsafe { *self.fetch_cache.get() = Some((page_addr, ptr as usize)); }
                    ptr
                }
            };
            let bytes = unsafe { &*ptr };
            // SAFETY: `off + 4 <= PAGE_SIZE` is checked immediately above.
            let raw = unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(off) as *const u32) };
            return Ok(u32::from_le(raw));
        }
        let mut b = [0u8; 4];
        self.read_bytes(addr, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    /// Populate the direct-mapped TLB slot for `page_addr` if mapped.
    #[inline]
    pub fn fill_tlb(&mut self, page_addr: u64) -> Option<*mut u8> {
        if page_addr >= MAX_USER_ADDR {
            return None;
        }
        let pages = self.pages.read().unwrap();
        let page = pages.get(&page_addr)?;
        let ptr = page.as_ptr() as *mut u8;
        let slot = ((page_addr >> 12) as usize) & TLB_MASK;
        self.tlb[slot] = TlbEntry { tag: page_addr, ptr: ptr as u64 };
        Some(ptr)
    }

    /// Fast little-endian integer read for sizes 1..=8 within one page.
    /// Returns `None` for cross-page or unmapped accesses (caller falls back
    /// to `read_bytes`, which produces the proper error).
    pub fn read_int(&self, addr: u64, size: usize) -> Option<u64> {
        if size == 0 || size > 8 {
            return None;
        }
        let mask = if size == 8 { u64::MAX } else { (1u64 << (size * 8)) - 1 };
        if self.host_access && addr >= HOST_ACCESS_MIN {
            // SAFETY: caller opted into shared host-memory access.
            let v = unsafe { std::ptr::read_unaligned(addr as *const u64) };
            return Some(v & mask);
        }
        if addr >= MAX_USER_ADDR {
            return None;
        }
        let page_addr = addr & !(PAGE_SIZE as u64 - 1);
        let off = (addr - page_addr) as usize;
        if off + size > PAGE_SIZE {
            return None;
        }
        let slot = ((page_addr >> 12) as usize) & TLB_MASK;
        let entry = self.tlb[slot];
        if entry.tag == page_addr {
            // SAFETY: single-page range verified above; page box outlives the read.
            let v = unsafe { std::ptr::read_unaligned((entry.ptr as *const u8).add(off) as *const u64) };
            return Some(v & mask);
        }
        let ptr = self.cached_page_ptr(page_addr).ok()?;
        // SAFETY: single-page range verified above; page box outlives the read.
        let v = unsafe { std::ptr::read_unaligned((ptr as *const u8).add(off) as *const u64) };
        Some(v & mask)
    }

    /// Fast little-endian integer read for sizes 1..=8 within one page,
    /// populating the direct-mapped TLB on miss (used by the JIT slow path).
    pub fn read_int_fill_tlb(&mut self, addr: u64, size: usize) -> Option<u64> {
        if size == 0 || size > 8 {
            return None;
        }
        let mask = if size == 8 { u64::MAX } else { (1u64 << (size * 8)) - 1 };
        if self.host_access && addr >= HOST_ACCESS_MIN {
            let v = unsafe { std::ptr::read_unaligned(addr as *const u64) };
            return Some(v & mask);
        }
        if addr >= MAX_USER_ADDR {
            return None;
        }
        let page_addr = addr & !(PAGE_SIZE as u64 - 1);
        let off = (addr - page_addr) as usize;
        if off + size > PAGE_SIZE {
            let mut buf = [0u8; 8];
            self.read_bytes(addr, &mut buf[..size]).ok()?;
            return Some(u64::from_le_bytes(buf) & mask);
        }
        let ptr = self.fill_tlb(page_addr)?;
        let mut buf = [0u8; 8];
        // SAFETY: single-page range verified above; page box owned by `self.pages`.
        unsafe {
            std::ptr::copy_nonoverlapping(ptr.add(off), buf.as_mut_ptr(), size);
        }
        Some(u64::from_le_bytes(buf))
    }

    /// Fast little-endian integer write for sizes 1..=8 within one page.
    /// Returns `false` for cross-page or unmapped accesses.
    pub fn write_int(&mut self, addr: u64, size: usize, val: u64) -> bool {
        if size == 0 || size > 8 {
            return false;
        }
        if self.host_access && addr >= HOST_ACCESS_MIN {
            // SAFETY: caller opted into shared host-memory access.
            unsafe {
                std::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), addr as *mut u8, size);
            }
            return true;
        }
        if addr >= MAX_USER_ADDR {
            return false;
        }
        let page_addr = addr & !(PAGE_SIZE as u64 - 1);
        let off = (addr - page_addr) as usize;
        if off + size > PAGE_SIZE {
            return self.write_bytes(addr, &val.to_le_bytes()[..size]).is_ok();
        }
        let slot = ((page_addr >> 12) as usize) & TLB_MASK;
        let entry = self.tlb[slot];
        let ptr = if entry.tag == page_addr {
            entry.ptr as *mut u8
        } else {
            let Some(p) = self.fill_tlb(page_addr) else { return false };
            p
        };
        // SAFETY: single-page range verified above; page box owned by `self.pages`.
        unsafe {
            std::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), ptr.add(off), size);
        }
        true
    }

    /// Read exactly `dst.len()` bytes, little-endian address order.
    pub fn read_bytes(&self, addr: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        if self.host_access && addr >= HOST_ACCESS_MIN && dst.len() > 0 {
            // SAFETY: caller opted into shared host-memory access; this is the in-process JNI
            // object/vtable region supplied by the host runtime.
            unsafe { std::ptr::copy_nonoverlapping(addr as *const u8, dst.as_mut_ptr(), dst.len()) };
            return Ok(());
        }
        Self::validate_range(addr, dst.len())?;
        {
            let page_addr = addr & !(PAGE_SIZE as u64 - 1);
            let off = (addr - page_addr) as usize;
            if off + dst.len() <= PAGE_SIZE {
                let page_ptr = self.cached_page_ptr(page_addr)?;
                // SAFETY: pointer from `cached_page_ptr` (see `read_cache` docs).
                let page = unsafe { &*page_ptr };
                dst.copy_from_slice(&page[off..off + dst.len()]);
                return Ok(());
            }
        }
        self.check_mapped(addr, dst.len())?;
        let mut cur = addr;
        let mut out = 0usize;
        let pages = self.pages.read().unwrap();
        while out < dst.len() {
            let page_addr = cur & !(PAGE_SIZE as u64 - 1);
            let off = (cur - page_addr) as usize;
            let take = (PAGE_SIZE - off).min(dst.len() - out);
            let page = pages
                .get(&page_addr)
                .ok_or(MemoryError::Unmapped(page_addr))?;
            dst[out..out + take].copy_from_slice(&page[off..off + take]);
            cur += take as u64;
            out += take;
        }
        Ok(())
    }

    /// Write exactly `src.len()` bytes, little-endian address order.
    pub fn write_bytes(&mut self, addr: u64, src: &[u8]) -> Result<(), MemoryError> {
        if self.host_access && addr >= HOST_ACCESS_MIN && !src.is_empty() {
            // SAFETY: see `read_bytes`.
            unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, src.len()) };
            return Ok(());
        }
        Self::validate_range(addr, src.len())?;
        {
            let page_addr = addr & !(PAGE_SIZE as u64 - 1);
            let off = (addr - page_addr) as usize;
            if off + src.len() <= PAGE_SIZE {
                // SAFETY: backing boxes are heap-pinned for the lifetime of `pages`.
                let ptr: *mut [u8; PAGE_SIZE] = {
                    let cached = unsafe { &*self.write_cache.get() };
                    match cached {
                        Some((cached_page, addr)) if *cached_page == page_addr => *addr as *mut [u8; PAGE_SIZE],
                        _ => {
                            let pages = self.pages.read().unwrap();
                            let page = pages.get(&page_addr).ok_or(MemoryError::Unmapped(page_addr))?;
                            let ptr = page.as_ptr() as *mut [u8; PAGE_SIZE];
                            unsafe { *self.write_cache.get() = Some((page_addr, ptr as usize)); }
                            ptr
                        }
                    }
                };
                let page = unsafe { &mut *ptr };
                page[off..off + src.len()].copy_from_slice(src);
                return Ok(());
            }
        }
        self.check_mapped(addr, src.len())?;
        let mut cur = addr;
        let mut input = 0usize;
        let mut pages = self.pages.write().unwrap();
        while input < src.len() {
            let page_addr = cur & !(PAGE_SIZE as u64 - 1);
            let off = (cur - page_addr) as usize;
            let take = (PAGE_SIZE - off).min(src.len() - input);
            let page = pages
                .get_mut(&page_addr)
                .ok_or(MemoryError::Unmapped(page_addr))?;
            page[off..off + take].copy_from_slice(&src[input..input + take]);
            cur += take as u64;
            input += take;
        }
        Ok(())
    }

    pub fn read_u8(&self, addr: u64) -> Result<u8, MemoryError> {
        let mut b = [0u8; 1];
        self.read_bytes(addr, &mut b)?;
        Ok(b[0])
    }

    pub fn read_u16(&self, addr: u64) -> Result<u16, MemoryError> {
        let mut b = [0u8; 2];
        self.read_bytes(addr, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    pub fn read_u32(&self, addr: u64) -> Result<u32, MemoryError> {
        let mut b = [0u8; 4];
        self.read_bytes(addr, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    pub fn read_u64(&self, addr: u64) -> Result<u64, MemoryError> {
        let mut b = [0u8; 8];
        self.read_bytes(addr, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    pub fn write_u8(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        self.write_bytes(addr, &[value])
    }

    pub fn write_u16(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        self.write_bytes(addr, &value.to_le_bytes())
    }

    pub fn write_u32(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        self.write_bytes(addr, &value.to_le_bytes())
    }

    pub fn write_u64(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        self.write_bytes(addr, &value.to_le_bytes())
    }

    pub fn read_slice(&self, addr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
        let mut out = vec![0u8; len];
        self.read_bytes(addr, &mut out)?;
        Ok(out)
    }

    pub fn write_slice(&mut self, addr: u64, data: &[u8]) -> Result<(), MemoryError> {
        self.write_bytes(addr, data)
    }
}

impl Memory for GuestMemory {
    fn read_bytes(&self, addr: u64, dst: &mut [u8]) -> Result<(), MemoryError> {
        GuestMemory::read_bytes(self, addr, dst)
    }

    fn write_bytes(&mut self, addr: u64, src: &[u8]) -> Result<(), MemoryError> {
        GuestMemory::write_bytes(self, addr, src)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_boundary_rw() {
        let mut mem = GuestMemory::new();
        let base = 0x1_0000_0000u64;
        mem.map_zero(base, 2 * PAGE_SIZE as u64).unwrap();
        let addr = base + PAGE_SIZE as u64 - 4;
        mem.write_u32(addr, 0x1122_3344).unwrap();
        assert_eq!(mem.read_u32(addr).unwrap(), 0x1122_3344);
        // Bytes straddle the page boundary in little-endian order.
        assert_eq!(mem.read_u8(addr).unwrap(), 0x44);
        assert_eq!(mem.read_u8(addr + 3).unwrap(), 0x11);
        mem.write_u16(addr + 2, 0xAABB).unwrap();
        assert_eq!(mem.read_u8(addr + 2).unwrap(), 0xBB);
        assert_eq!(mem.read_u8(addr + 3).unwrap(), 0xAA);
        let data = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let start = base + PAGE_SIZE as u64 - 5;
        mem.write_slice(start, &data).unwrap();
        assert_eq!(mem.read_slice(start, data.len()).unwrap(), data);
    }

    #[test]
    fn out_of_bounds_faults() {
        let mut mem = GuestMemory::new();
        assert_eq!(mem.read_u8(0x1000), Err(MemoryError::Unmapped(0x1000)));
        assert!(matches!(mem.map_zero(0, 4096), Err(MemoryError::ForbiddenAddress(0))));
        assert!(matches!(
            mem.map_zero(MAX_USER_ADDR, 4096),
            Err(MemoryError::InvalidAddress(_))
        ));
        assert_eq!(
            mem.map_zero(0x10000, MAX_MAP_BYTES + 1),
            Err(MemoryError::RegionTooLarge(MAX_MAP_BYTES + 1))
        );
        mem.map_zero(0x10000, 4096).unwrap();
        // Access that crosses into an unmapped page fails and does not panic.
        assert_eq!(mem.read_u32(0x10FFE), Err(MemoryError::Unmapped(0x11000)));
        assert_eq!(mem.write_u32(0x10FFE, 1), Err(MemoryError::Unmapped(0x11000)));
        // Failed cross-page write must not partially modify memory.
        mem.write_u32(0x10FFC, 0).unwrap();
        assert_eq!(mem.write_u32(0x10FFE, 0xdeadbeef), Err(MemoryError::Unmapped(0x11000)));
        assert_eq!(mem.read_u32(0x10FFC).unwrap(), 0);
    }

    #[test]
    fn shared_memory_multicore_views() {
        let mut main_mem = GuestMemory::new();
        let base = 0x5_0000_0000u64;
        main_mem.map_zero(base, 4 * PAGE_SIZE as u64).unwrap();
        let mut handles = Vec::new();
        for t in 0..4u64 {
            let mut view = main_mem.share();
            handles.push(std::thread::spawn(move || {
                // Concurrent map of a fresh private page + write/read via shared view.
                let priv_page = base + (10 + t) * PAGE_SIZE as u64;
                view.map_zero(priv_page, PAGE_SIZE as u64).unwrap();
                view.write_u64(priv_page, 0xCAFE_0000 + t).unwrap();
                assert_eq!(view.read_u64(priv_page).unwrap(), 0xCAFE_0000 + t);
                // Write disjoint slot on shared page 0.
                view.write_u64(base + t * 8, 0xBEEF_0000 + t).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        for t in 0..4u64 {
            assert_eq!(main_mem.read_u64(base + t * 8).unwrap(), 0xBEEF_0000 + t);
            let priv_page = base + (10 + t) * PAGE_SIZE as u64;
            assert_eq!(main_mem.read_u64(priv_page).unwrap(), 0xCAFE_0000 + t);
        }
    }

    #[test]
    fn little_endian_and_trait() {
        let mut mem = GuestMemory::new();
        mem.map_zero(0x20000, 4096).unwrap();
        mem.write_u64(0x20000, 0x0102030405060708).unwrap();
        let bytes = Memory::read_slice(&mem, 0x20000, 8).unwrap();
        assert_eq!(bytes, vec![8, 7, 6, 5, 4, 3, 2, 1]);
        assert_eq!(Memory::read_u32(&mem, 0x20000).unwrap(), 0x05060708);
        assert_eq!(Memory::read_u16(&mem, 0x20004).unwrap(), 0x0304);
        Memory::write_u16(&mut mem, 0x20006, 0xbeef).unwrap();
        assert_eq!(mem.read_u64(0x20000).unwrap(), 0xbeef030405060708);
    }
}
