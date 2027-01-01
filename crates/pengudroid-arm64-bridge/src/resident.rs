//! In-process guest runtime for PenguDroid's own ARM64 bridge: loads AArch64 ELF
//! modules into the shared sparse guest memory, resolves imports to internal stubs or
//! other guest modules, and runs guest code with the `pengudroid-arm64` interpreter.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Mutex, OnceLock};

use pengudroid_arm64::{
    Cpu, GuestMemory, Hooks, InstCache, JitCache, LoadedModule, Step, load_elf64, step,
};
use crate::hostcall::pd_call_host;
use crate::trampoline::HostRegs;

const SENTINEL: u64 = 0xDEAD_0000_0000_0000;
const STUB_BASE: u64 = 0x2000_0000_0000;
const STACK_TOP: u64 = 0x3000_0000_0000;
const STACK_SIZE: u64 = 8 << 20;
const HEAP_BASE: u64 = 0x1000_0000_0000;
const MODULE_BIAS_BASE: u64 = 0x1_0000_0000;
const MODULE_STRIDE: u64 = 0x2000_0000;

#[derive(Clone, Debug)]
struct TrampolineTarget {
    #[allow(dead_code)]
    module: usize,
    pc: u64,
    shorty: String,
}

#[inline]
fn trace_imports() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var_os("PENGUDROID_ARM64_TRACE_IMPORTS").is_some())
}

#[inline]
fn trace_exit() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var_os("PENGUDROID_TRACE_EXIT").is_some())
}

#[inline]
fn trace_progress() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var_os("PENGUDROID_ARM64_TRACE_PROGRESS").is_some())
}

#[inline]
fn trace_gl() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var_os("PENGUDROID_TRACE_GL").is_some())
}

#[inline]
fn trace_tick() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("PENGUDROID_TRACE_TICK").is_some())
}

#[inline]
fn trace_mb() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("PENGUDROID_TRACE_MB").is_some())
}

static MB_TRACE_ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn use_jit() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("PENGUDROID_ARM64_JIT")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

fn multicore_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("PENGUDROID_MULTICORE")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

fn main_slice_limit() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("PENGUDROID_MAIN_SLICE")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&v| v >= 50_000)
            .unwrap_or(1_000_000)
    })
}

#[inline]
fn trace_jni() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var_os("PENGUDROID_ARM64_TRACE_JNI").is_some())
}

static TRAMPOLINES: OnceLock<Mutex<HashMap<u64, TrampolineTarget>>> = OnceLock::new();

fn trampolines() -> &'static Mutex<HashMap<u64, TrampolineTarget>> {
    TRAMPOLINES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn register_trampoline(id: u64, module: usize, pc: u64, shorty: &str) {
    trampolines()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, TrampolineTarget { module, pc, shorty: shorty.to_string() });
}

pub struct Module {
    pub loaded: LoadedModule,
    pub path: String,
    pub unloaded: bool,
}

impl Module {
    pub fn symbol(&self, name: &str) -> Option<u64> {
        self.loaded.symbol_address(name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArgType {
    Void,
    Int,
    Long,
    Float,
    Double,
    Ref,
}

fn parse_type(c: u8) -> Option<ArgType> {
    Some(match c {
        b'V' => ArgType::Void,
        b'Z' | b'B' | b'C' | b'S' | b'I' => ArgType::Int,
        b'J' => ArgType::Long,
        b'F' => ArgType::Float,
        b'D' => ArgType::Double,
        b'L' | b'[' => ArgType::Ref,
        _ => return None,
    })
}

fn parse_signature(s: &str) -> (ArgType, Vec<ArgType>) {
    let bytes = s.as_bytes();
    if bytes.first() == Some(&b'(') {
        let mut args = Vec::new();
        let mut i = 1;
        while i < bytes.len() && bytes[i] != b')' {
            match bytes[i] {
                b'L' => {
                    while i < bytes.len() && bytes[i] != b';' {
                        i += 1;
                    }
                    args.push(ArgType::Ref);
                }
                b'[' => {
                    i += 1;
                    while i < bytes.len() && (bytes[i] == b'[' || bytes[i] == b'L') {
                        if bytes[i] == b'L' {
                            while i < bytes.len() && bytes[i] != b';' {
                                i += 1;
                            }
                            break;
                        }
                        i += 1;
                    }
                    args.push(ArgType::Ref);
                }
                c => {
                    if let Some(t) = parse_type(c) {
                        args.push(t);
                    }
                }
            }
            i += 1;
        }
        let ret = bytes.get(i + 1).and_then(|c| parse_type(*c)).unwrap_or(ArgType::Int);
        return (ret, args);
    }
    let ret = bytes.first().and_then(|c| parse_type(*c)).unwrap_or(ArgType::Int);
    let args = bytes
        .iter()
        .skip(1)
        .filter_map(|c| parse_type(*c))
        .collect();
    (ret, args)
}

fn host_dlsym(name: &str) -> Option<u64> {
    let c = std::ffi::CString::new(name).ok()?;
    // SAFETY: RTLD_DEFAULT (null on glibc) is valid and `c` is NUL-terminated.
    let p = unsafe { libc::dlsym(std::ptr::null_mut(), c.as_ptr()) };
    if p.is_null() { None } else { Some(p as usize as u64) }
}

fn host_egl_get_proc_address(name: &str) -> Option<u64> {
    let target = host_dlsym("eglGetProcAddress")?;
    let c = std::ffi::CString::new(name).ok()?;
    let mut frame = HostRegs::default();
    frame.rdi = c.as_ptr() as u64;
    // SAFETY: eglGetProcAddress takes one C string argument.
    unsafe { pd_call_host(target as usize, &mut frame) };
    if frame.ret_rax == 0 { None } else { Some(frame.ret_rax) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastImport {
    Other,
    MutexLock,
    MutexUnlock,
    ClockGettime,
    Memcmp,
    Memcpy,
    Memset,
    Strcmp,
    Strlen,
    Noop0,
}

impl FastImport {
    fn from_name(name: &str) -> Self {
        match name {
            "pthread_mutex_lock" => Self::MutexLock,
            "pthread_mutex_unlock" => Self::MutexUnlock,
            "clock_gettime" => Self::ClockGettime,
            "memcmp" => Self::Memcmp,
            "memcpy" | "memmove" | "__memcpy_chk" | "__memmove_chk" => Self::Memcpy,
            "memset" | "__memset_chk" => Self::Memset,
            "strcmp" => Self::Strcmp,
            "strlen" => Self::Strlen,
            "__cxa_atexit" | "__cxa_finalize" | "__cxa_thread_atexit"
            | "__cxa_guard_release" | "__cxa_guard_abort" | "__cxa_end_catch"
            | "pthread_mutex_init" | "pthread_mutex_destroy"
            | "pthread_mutexattr_init" | "pthread_mutexattr_settype" | "pthread_mutexattr_destroy" => Self::Noop0,
            _ => Self::Other,
        }
    }
}

pub struct Runtime {
    pub memory: GuestMemory,
    pub modules: Vec<Module>,
    symbols: HashMap<String, u64>,
    imports: HashMap<String, u64>,
    import_names: Vec<String>,
    import_fast: Vec<FastImport>,
    warned: HashSet<String>,
    next_bias_index: u64,
    heap_next: u64,
    errno_addr: u64,
    files: HashMap<i32, std::fs::File>,
    next_fd: i32,
    env_vars: HashMap<String, String>,
    stack_mapped: bool,
    pub java_vm: u64,
    pub jni_env: u64,
    tls_addr: u64,
    jni_funcs: HashMap<u64, u32>,
    kept_cstrings: Vec<std::ffi::CString>,
    method_sigs: HashMap<u64, String>,
    alloc_sizes: HashMap<u64, u64>,
    free_small: [Vec<u64>; 13],
    free_large: Vec<(u64, u64)>,
    host_libs: HashMap<u64, String>,
    next_host_lib: u64,
    window_map: HashMap<u64, u64>,
    file_ptrs: HashMap<u64, i32>,
    file_eof: HashSet<i32>,
    strtok_ptr: u64,
    stdio_ptrs: [u64; 3],
    pthread_keys: HashMap<u32, HashMap<u64, u64>>,
    next_pthread_key: u32,
    assets_map: HashMap<u64, AssetState>,
    asset_dirs: HashMap<u64, AssetDirState>,
    zip_cache: HashMap<std::path::PathBuf, Vec<ZipEntryInfo>>,
    inflate_states: HashMap<u64, InflateState>,
    deflate_states: HashMap<u64, InflateState>,
    guest_ranges: Vec<(u64, u64)>,
    guest_ranges_dirty: bool,
    last_guest_lo: u64,
    last_guest_hi: u64,
    guest_threads: HashMap<u64, GuestThread>,
    next_guest_tid: u64,
    current_tid: u64,
    main_ctx: Option<Cpu>,
    main_blocked: BlockedState,
    scheduling_active: bool,
    nested_depth: usize,
    yield_requested: bool,
    slice_steps: u64,
    mutex_table: HashMap<u64, (u64, u32)>,
    cond_table: HashMap<u64, u64>,
    string_chars_map: HashMap<u64, u64>,
    futex_table: HashMap<u64, u64>,
    shared_sync: std::sync::Arc<crate::multicore::SharedSync>,
    shared_alloc: std::sync::Arc<crate::multicore::SharedAlloc>,
    sdl_class_obj: u64,
    sdl_touch_fn: u64,
    sdl_mouse_fn: u64,
    sdl_keydown_fn: u64,
    sdl_keyup_fn: u64,
    swap_frame_count: u64,
}

#[derive(Clone, Debug)]
enum BlockedState {
    Runnable,
    Join(u64, u64),
    Sem(u64),
    Mutex(u64),
    Cond(u64, u64),
    Futex(u64),
    SleepUntil(std::time::Instant),
}

struct GuestThread {
    handle: u64,
    cpu: Cpu,
    done: bool,
    retval: u64,
    detached: bool,
    blocked: BlockedState,
}

struct InflateState {
    inbuf: Vec<u8>,
    out: Option<Vec<u8>>,
    out_pos: usize,
    last_try_len: usize,
    failed: bool,
}

impl InflateState {
    fn new() -> Self { Self { inbuf: Vec::new(), out: None, out_pos: 0, last_try_len: usize::MAX, failed: false } }
}

fn try_inflate_all(data: &[u8]) -> Option<Vec<u8>> {
    if let Ok(v) = miniz_oxide::inflate::decompress_to_vec_zlib(data) {
        return Some(v);
    }
    miniz_oxide::inflate::decompress_to_vec(data).ok()
}

fn crc32_ieee(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB88320 } else { c >> 1 };
        }
    }
    !c
}

enum AssetBacking {
    Memory(Vec<u8>),
    FileSlice {
        file: std::fs::File,
        base: u64,
        len: usize,
    },
}

impl AssetBacking {
    fn len(&self) -> usize {
        match self {
            AssetBacking::Memory(v) => v.len(),
            AssetBacking::FileSlice { len, .. } => *len,
        }
    }

    fn resident_bytes(&self) -> u64 {
        match self {
            AssetBacking::Memory(v) => v.len() as u64,
            AssetBacking::FileSlice { .. } => 0,
        }
    }

    fn read_slice(&self, pos: usize, count: usize) -> Vec<u8> {
        let n = count.min(self.len().saturating_sub(pos));
        if n == 0 {
            return Vec::new();
        }
        match self {
            AssetBacking::Memory(v) => v[pos..pos + n].to_vec(),
            AssetBacking::FileSlice { file, base, .. } => {
                use std::os::unix::fs::FileExt;
                let mut buf = vec![0u8; n];
                let got = file.read_at(&mut buf, base + pos as u64).unwrap_or(0);
                buf.truncate(got);
                buf
            }
        }
    }

    fn read_all(&self) -> Vec<u8> {
        self.read_slice(0, self.len())
    }
}

struct AssetState {
    data: AssetBacking,
    pos: usize,
    buffer_guest: u64,
    name: String,
}

struct AssetDirState {
    names: Vec<(String, u8)>,
    pos: usize,
    buffer_guest: u64,
}

#[derive(Clone)]
struct ZipEntryInfo {
    name: String,
    method: u16,
    comp_size: u64,
    local_offset: u64,
}

fn zip_read_central_dir(path: &std::path::Path) -> Option<Vec<ZipEntryInfo>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len < 22 { return None; }
    let tail_len = len.min(65557 + 22);
    f.seek(SeekFrom::Start(len - tail_len)).ok()?;
    let mut tail = vec![0u8; tail_len as usize];
    f.read_exact(&mut tail).ok()?;
    let mut eocd = None;
    for i in (0..tail.len().saturating_sub(21)).rev() {
        if tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] { eocd = Some(i); break; }
    }
    let e = eocd?;
    let rd = |b: &[u8], off: usize| -> u64 {
        let mut v = 0u64;
        for k in 0..4 {
            if off + k < b.len() { v |= (b[off + k] as u64) << (8 * k); }
        }
        v
    };
    let cd_size = rd(&tail, e + 12) as usize;
    let cd_offset = rd(&tail, e + 16) as usize;
    if cd_size == 0 || cd_offset as u64 >= len { return None; }
    f.seek(SeekFrom::Start(cd_offset as u64)).ok()?;
    let mut cd = vec![0u8; cd_size.min(64 << 20)];
    f.read_exact(&mut cd).ok()?;
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 46 <= cd.len() {
        if cd[off..off + 4] != [0x50, 0x4b, 0x01, 0x02] { break; }
        let method = (cd[off + 10] as u16) | ((cd[off + 11] as u16) << 8);
        let comp_size = rd(&cd, off + 20) as usize;
        let name_len = (cd[off + 28] as usize) | ((cd[off + 29] as usize) << 8);
        let extra_len = (cd[off + 30] as usize) | ((cd[off + 31] as usize) << 8);
        let comment_len = (cd[off + 32] as usize) | ((cd[off + 33] as usize) << 8);
        let local_offset = rd(&cd, off + 42);
        let name_start = off + 46;
        if name_start + name_len > cd.len() { break; }
        let name = String::from_utf8_lossy(&cd[name_start..name_start + name_len]).into_owned();
        out.push(ZipEntryInfo { name, method, comp_size: comp_size as u64, local_offset });
        off = name_start + name_len + extra_len + comment_len;
    }
    Some(out)
}

fn zip_open_entry(path: &std::path::Path, entry: &ZipEntryInfo) -> Option<AssetBacking> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(entry.local_offset)).ok()?;
    let mut hdr = [0u8; 30];
    f.read_exact(&mut hdr).ok()?;
    if hdr[0..4] != [0x50, 0x4b, 0x03, 0x04] { return None; }
    let name_len = (hdr[26] as u64) | ((hdr[27] as u64) << 8);
    let extra_len = (hdr[28] as u64) | ((hdr[29] as u64) << 8);
    let data_base = entry.local_offset + 30 + name_len + extra_len;
    if entry.method == 0 {
        return Some(AssetBacking::FileSlice {
            file: f,
            base: data_base,
            len: entry.comp_size as usize,
        });
    }
    f.seek(SeekFrom::Start(data_base)).ok()?;
    let mut comp = vec![0u8; entry.comp_size as usize];
    f.read_exact(&mut comp).ok()?;
    match entry.method {
        8 => miniz_oxide::inflate::decompress_to_vec(&comp).ok().map(AssetBacking::Memory),
        _ => None,
    }
}


const HOST_ACCESS_MIN_GUEST: u64 = pengudroid_arm64::memory::HOST_ACCESS_MIN;

fn is_host_ptr(v: u64) -> bool {
    v >= HOST_ACCESS_MIN_GUEST
}

fn gl_get_arity(pname: u32) -> usize {
    match pname {
        0x0BA2 | 0x0C10 => 4, // GL_VIEWPORT, GL_SCISSOR_BOX
        0x0BA6 | 0x0BA7 | 0x0BA8 | 0x0BA9 | 0x0BAA | 0x0BAB | 0x0BAC => 16,
        0x0B12 | 0x0D13 | 0x846E | 0x0B70 | 0x0B22 | 0x0B23 | 0x697E => 2,
        _ => 1,
    }
}

fn gl_type_bytes(ty: u32) -> usize {
    match ty {
        0x1400 | 0x1401 => 1, // BYTE, UNSIGNED_BYTE
        0x8C3B | 0x8C3C | 0x8C3D => 2, // packed 10/10/10 etc handled below too
        0x1402 | 0x1403 => 2, // SHORT, UNSIGNED_SHORT
        0x140B | 0x140C | 0x140D | 0x1405 => 4, // HALF_FLOAT(0x140B), INT, UNSIGNED_INT, FLOAT
        0x8D40 | 0x84F9 => 4,
        _ => 1,
    }
}

fn gl_tex_components(format: u32) -> Option<usize> {
    Some(match format {
        0x1906 | 0x1909 | 0x1903 | 0x8229 | 0x822E | 0x822F | 0x8230 => 1, // ALPHA/LUMINANCE/RED/R8...
        0x190A | 0x822B | 0x822A | 0x8D64 => 2,
        0x1907 | 0x80E0 | 0x8051 | 0x8D62 => 3,
        0x1908 | 0x80E1 | 0x8058 | 0x8056 | 0x8057 | 0x8814 | 0x8815 | 0x8816 | 0x8817 => 4,
        0x1902 => 1, // DEPTH_COMPONENT: bytes come from type
        0x84F9 => 4, // DEPTH_STENCIL
        0x8C41 | 0x8C42 | 0x8C43 => 4,
        _ => return None,
    })
}

fn gl_is_compressed(format: u32) -> bool {
    matches!(format,
        0x8D64 | 0x8D65 | 0x8D66 | 0x8D67 | 0x8D68 | 0x83F0 | 0x83F1 | 0x83F2 | 0x83F3
        | 0x8DBB | 0x8DBC | 0x8DBD | 0x9272 | 0x9274 | 0x9275 | 0x9276 | 0x9278 | 0x927A | 0x927C | 0x927E
        | 0x8C00 | 0x8C01 | 0x8C02 | 0x8C03 | 0x8C04 | 0x8C05 | 0x8C06 | 0x8C07)
}

fn gl_tex_bytes(format: u32, ty: u32, width: u64, height: u64) -> Option<usize> {
    if gl_is_compressed(format) {
        return None;
    }
    let comp = gl_tex_components(format)?;
    let tb = gl_type_bytes_for_texel(format, ty);
    let n = (width as usize).checked_mul(height as usize)?.checked_mul(comp)?.checked_mul(tb)?;
    if n > (64 << 20) { None } else { Some(n.max(1)) }
}

fn gl_type_bytes_for_texel(format: u32, ty: u32) -> usize {
    if format == 0x1902 {
        return match ty {
            0x1402 | 0x1403 | 0x140B => 2,
            _ => 4,
        };
    }
    if format == 0x84F9 {
        return 4;
    }
    gl_type_bytes(ty)
}

fn gl_uniform_elem_bytes(name: &str) -> Option<usize> {
    if let Some(rest) = name.strip_prefix("glUniformMatrix") {
        return Some(match rest {
            "2fv" => 16,
            "3fv" => 36,
            "4fv" => 64,
            "2x3fv" | "3x2fv" => 24,
            "2x4fv" | "4x2fv" => 32,
            "3x4fv" | "4x3fv" => 48,
            _ => return None,
        });
    }
    let rest = name.strip_prefix("glUniform")?;
    let mut chars = rest.chars();
    let digit = chars.next()?.to_digit(10)? as usize;
    let tail = chars.as_str();
    if matches!(tail, "fv" | "iv" | "uiv") && (1..=4).contains(&digit) {
        Some(digit * 4)
    } else {
        None
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.shared_sync.request_shutdown();
    }
}

impl Runtime {
    pub fn new() -> Self {
        let mut memory = GuestMemory::new();
        memory.host_access = true;
        Self {
            memory,
            modules: Vec::new(),
            symbols: HashMap::new(),
            imports: HashMap::new(),
            import_names: Vec::new(),
            import_fast: Vec::new(),
            warned: HashSet::new(),
            next_bias_index: 0,
            heap_next: HEAP_BASE,
            errno_addr: 0,
            files: HashMap::new(),
            next_fd: 64,
            env_vars: HashMap::new(),
            stack_mapped: false,
            java_vm: 0,
            jni_env: 0,
            tls_addr: 0,
            jni_funcs: HashMap::new(),
            kept_cstrings: Vec::new(),
            method_sigs: HashMap::new(),
            alloc_sizes: HashMap::new(),
            free_small: std::array::from_fn(|_| Vec::new()),
            free_large: Vec::new(),
            host_libs: HashMap::new(),
            next_host_lib: 1,
            window_map: HashMap::new(),
            file_ptrs: HashMap::new(),
            file_eof: HashSet::new(),
            strtok_ptr: 0,
            stdio_ptrs: [0; 3],
            pthread_keys: HashMap::new(),
            next_pthread_key: 1,
            assets_map: HashMap::new(),
            asset_dirs: HashMap::new(),
            zip_cache: HashMap::new(),
            inflate_states: HashMap::new(),
            deflate_states: HashMap::new(),
            guest_ranges: Vec::new(),
            guest_ranges_dirty: true,
            last_guest_lo: 0,
            last_guest_hi: 0,
            guest_threads: HashMap::new(),
            next_guest_tid: 2,
            current_tid: 1,
            main_ctx: None,
            main_blocked: BlockedState::Runnable,
            scheduling_active: false,
            nested_depth: 0,
            yield_requested: false,
            slice_steps: 0,
            mutex_table: HashMap::new(),
            cond_table: HashMap::new(),
            string_chars_map: HashMap::new(),
            futex_table: HashMap::new(),
            shared_sync: std::sync::Arc::new(crate::multicore::SharedSync::new()),
            shared_alloc: crate::multicore::SharedAlloc::new(0x2_0000_0000, 0x4000_0000),
            sdl_class_obj: 0,
            sdl_touch_fn: 0,
            sdl_mouse_fn: 0,
            sdl_keydown_fn: 0,
            sdl_keyup_fn: 0,
            swap_frame_count: 0,
        }
    }

    fn ensure_stack(&mut self) -> Result<(), String> {
        if !self.stack_mapped {
            self.memory
                .map_zero(STACK_TOP - STACK_SIZE, STACK_SIZE)
                .map_err(|e| format!("map guest stack: {e}"))?;
            self.errno_addr = self.alloc_guest(16, 8)?;
            self.tls_addr = self.alloc_guest(0x10000, 0x1000)? + 0x8000;
            // Map the synthetic import-stub region so data imports (environ, FILE
            // tables, guard words, ...) are readable/writable zero-initialized storage.
            self.memory
                .map_zero(STUB_BASE, 1 << 16)
                .map_err(|e| format!("map import stubs: {e}"))?;
            self.stack_mapped = true;
        }
        Ok(())
    }

    pub fn load_module(&mut self, path: &str, _flags: i32) -> Result<(), String> {
        self.ensure_stack()?;
        let image = std::fs::read(path).map_err(|e| format!("read {path}: {e}"))?;
        let bias = MODULE_BIAS_BASE + self.next_bias_index * MODULE_STRIDE;
        self.next_bias_index += 1;
        let existing_symbols = self.symbols.clone();
        let mut imports = self.imports.clone();
        let mut import_names = self.import_names.clone();
        let mut resolver = |name: &str| -> Option<u64> {
            if let Some(addr) = existing_symbols.get(name) {
                return Some(*addr);
            }
            if let Some(addr) = imports.get(name) {
                return Some(*addr);
            }
            let addr = STUB_BASE + import_names.len() as u64 * 16;
            import_names.push(name.to_string());
            imports.insert(name.to_string(), addr);
            Some(addr)
        };
        let loaded = load_elf64(&image, &mut self.memory, Some(bias), &mut resolver)
            .map_err(|e| format!("load {path}: {e}"))?;
        self.imports = imports;
        self.import_names = import_names;
        for sym in &loaded.symbols {
            if sym.is_defined() && !sym.name.is_empty() {
                self.symbols.entry(sym.name.clone()).or_insert(sym.value);
            }
        }
        eprintln!(
            "[pengudroid-arm64] loaded {} ({}): base=0x{:x}, entry=0x{:x}, {} symbols, {} segments",
            loaded.soname.as_deref().unwrap_or("<module>"),
            path,
            loaded.base,
            loaded.entry,
            loaded.symbols.len(),
            loaded.segments.len()
        );
        let inits = loaded.init_functions();
        self.modules.push(Module { loaded, path: path.to_string(), unloaded: false });
        self.guest_ranges_dirty = true;
        // Run ELF constructors (DT_INIT + DT_INIT_ARRAY), as dlopen does.
        for init in inits {
            let mut cpu = Cpu::new();
            cpu.pc = init;
            match self.run_function(cpu, 5_000_000) {
                Ok(_) => {}
                Err(e) => {
                    self.warn_once(format!("module initializer 0x{init:x} failed: {e}"));
                    break;
                }
            }
        }
        Ok(())
    }

    pub fn module_symbol(&self, module: usize, name: &str) -> Option<u64> {
        self.modules.get(module).and_then(|m| if m.unloaded { None } else { m.symbol(name) })
    }

    pub fn unload(&mut self, module: usize) {
        if let Some(m) = self.modules.get_mut(module) {
            m.unloaded = true;
        }
        self.guest_ranges_dirty = true;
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

    fn alloc_guest(&mut self, size: u64, align: u64) -> Result<u64, String> {
        let req = size.max(1);
        let align_eff = align.max(1);
        if align_eff <= 16 {
            if let Some((idx, cap)) = Self::size_class(req) {
                if let Some(at) = self.free_small[idx].pop() {
                    // Zero recycled small blocks so callers that implicitly relied on
                    // fresh bump-allocator zero pages never read stale pointers/flags.
                    let _ = self.memory.zero_range(at, cap);
                    self.alloc_sizes.insert(at, cap);
                    return Ok(at);
                }
                let at = self.heap_next.next_multiple_of(16);
                self.memory
                    .allocate_range(at, cap)
                    .map_err(|e| format!("guest alloc {cap} at 0x{at:x}: {e}"))?;
                self.heap_next = at + cap;
                self.alloc_sizes.insert(at, cap);
                return Ok(at);
            } else {
                let mut best: Option<(usize, u64)> = None;
                for (i, &(_, cap)) in self.free_large.iter().enumerate() {
                    if cap >= req && (best.is_none() || cap < best.unwrap().1) {
                        best = Some((i, cap));
                    }
                }
                if let Some((i, cap)) = best {
                    let (at, _) = self.free_large.swap_remove(i);
                    self.alloc_sizes.insert(at, cap);
                    return Ok(at);
                }
            }
        }
        let alloc_size = if req > 65536 { req.next_multiple_of(4096) } else { req.max(16).next_power_of_two() };
        let at = self.heap_next.next_multiple_of(align_eff.max(16));
        self.memory
            .allocate_range(at, alloc_size)
            .map_err(|e| format!("guest alloc {alloc_size} at 0x{at:x}: {e}"))?;
        self.heap_next = at + alloc_size;
        self.alloc_sizes.insert(at, alloc_size);
        Ok(at)
    }

    fn free_guest(&mut self, ptr: u64) {
        if ptr == 0 {
            return;
        }
        if let Some(cap) = self.alloc_sizes.remove(&ptr) {
            if let Some((idx, _)) = Self::size_class(cap) {
                self.free_small[idx].push(ptr);
            } else {
                self.free_large.push((ptr, cap));
            }
            return;
        }
        let _ = self.shared_alloc.free(ptr);
    }

    fn import_stub(&mut self, name: &str) -> u64 {
        if let Some(addr) = self.imports.get(name) {
            return *addr;
        }
        let addr = STUB_BASE + self.import_names.len() as u64 * 16;
        self.import_fast.push(FastImport::from_name(name));
        self.import_names.push(name.to_string());
        self.imports.insert(name.to_string(), addr);
        addr
    }

    fn ensure_host_lib(&mut self, path: &str) -> Option<u64> {
        let base = path.rsplit('/').next().unwrap_or(path);
        let lower = base.to_ascii_lowercase();
        let known = lower.starts_with("libgles")
            || lower.starts_with("libegl")
            || lower.starts_with("libvulkan")
            || lower == "libandroid.so"
            || lower == "libgl.so"
            || lower == "libgl.so.1";
        if !known {
            return None;
        }
        // Reuse the same synthetic handle for the same soname.
        if let Some((&handle, _)) = self.host_libs.iter().find(|(_, v)| **v == lower) {
            return Some(handle);
        }
        let handle = 0x7000_0000_0000u64 | self.next_host_lib;
        self.next_host_lib += 1;
        self.host_libs.insert(handle, lower);
        Some(handle)
    }


    fn guest_bytes(&self, addr: u64, len: usize) -> Vec<u8> {
        if addr == 0 || len == 0 {
            return Vec::new();
        }
        if let Ok(b) = self.memory.read_slice(addr, len) {
            return b;
        }
        let mut out = vec![0u8; len];
        let mut done = 0usize;
        while done < len {
            let chunk = (len - done).min(4096);
            if let Ok(b) = self.memory.read_slice(addr + done as u64, chunk) {
                out[done..done + chunk].copy_from_slice(&b);
            }
            done += chunk;
        }
        out
    }

    fn write_guest_bytes(&mut self, addr: u64, bytes: &[u8]) {
        if addr == 0 || bytes.is_empty() {
            return;
        }
        let mut done = 0usize;
        while done < bytes.len() {
            let chunk = (bytes.len() - done).min(4096);
            let _ = self.memory.write_bytes(addr + done as u64, &bytes[done..done + chunk]);
            done += chunk;
        }
    }

    fn guest_i32s_term(&self, addr: u64) -> Vec<i32> {
        let mut out = Vec::new();
        for i in 0..256u64 {
            let v = self.memory.read_u32(addr + i * 4).unwrap_or(0x3038) as i32;
            out.push(v);
            if v == 0x3038 {
                return out;
            }
        }
        out.push(0x3038);
        out
    }

    fn write_guest_i32s(&mut self, addr: u64, vals: &[i32]) {
        let mut bytes = Vec::with_capacity(vals.len() * 4);
        for v in vals {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        self.write_guest_bytes(addr, &bytes);
    }

    fn host_window(&mut self, guest: u64) -> u64 {
        if guest == 0 || is_host_ptr(guest) {
            return guest;
        }
        if let Some(&h) = self.window_map.get(&guest) {
            return h;
        }
        let boxed: Box<[u8; 64]> = Box::new([0u8; 64]);
        let ptr = Box::leak(boxed).as_mut_ptr() as u64;
        self.window_map.insert(guest, ptr);
        ptr
    }

    fn gl_vals(&self, cpu: &Cpu, sig: &[u8]) -> Vec<u64> {
        let mut vals = Vec::with_capacity(sig.len());
        let mut gi = 0usize;
        let mut fi = 0usize;
        let mut stack_off = 0u64;
        for &kind in sig {
            match kind {
                b'F' | b'D' => {
                    let v = if fi < 8 {
                        let v = cpu.get_v_q(fi as u32) as u64;
                        fi += 1;
                        v
                    } else {
                        let v = self.memory.read_u64(cpu.sp + stack_off).unwrap_or(0);
                        stack_off += 8;
                        v
                    };
                    vals.push(v);
                }
                _ => {
                    let v = if gi < 8 {
                        let v = cpu.x(gi as u32);
                        gi += 1;
                        v
                    } else {
                        let v = self.memory.read_u64(cpu.sp + stack_off).unwrap_or(0);
                        stack_off += 8;
                        v
                    };
                    vals.push(v);
                }
            }
        }
        vals
    }

    fn gl_call(&self, target: u64, sig: &[u8], vals: &[u64]) -> (u64, u128) {
        let mut int_regs = [0u64; 6];
        let mut fp_regs = [0u128; 8];
        let mut stack_args: Vec<u64> = Vec::new();
        let mut ic = 0usize;
        let mut fc = 0usize;
        for (i, &kind) in sig.iter().enumerate() {
            let v = vals.get(i).copied().unwrap_or(0);
            match kind {
                b'F' | b'D' => {
                    if fc < 8 { fp_regs[fc] = v as u128; } else { stack_args.push(v); }
                    fc += 1;
                }
                _ => {
                    if ic < 6 { int_regs[ic] = v; } else { stack_args.push(v); }
                    ic += 1;
                }
            }
        }
        let mut frame = HostRegs::default();
        frame.rdi = int_regs[0];
        frame.rsi = int_regs[1];
        frame.rdx = int_regs[2];
        frame.rcx = int_regs[3];
        frame.r8 = int_regs[4];
        frame.r9 = int_regs[5];
        frame.xmm = fp_regs;
        if !stack_args.is_empty() {
            frame.stack_args = stack_args.as_ptr();
            frame._pad = stack_args.len() as u64;
        }
        // SAFETY: target resolved from the host dynamic linker; argument
        // layout follows the Khronos signature for this entry point.
        unsafe { pd_call_host(target as usize, &mut frame) };
        (frame.ret_rax, frame.ret_xmm0)
    }

    fn gl_call_out_i32s(&mut self, target: u64, sig: &[u8], mut vals: Vec<u64>, idx: usize, guest: u64, n: usize) -> (u64, u128) {
        if guest == 0 || is_host_ptr(guest) {
            return self.gl_call(target, sig, &vals);
        }
        let mut buf = vec![0i32; n.max(1)];
        vals[idx] = buf.as_mut_ptr() as u64;
        let r = self.gl_call(target, sig, &vals);
        self.write_guest_i32s(guest, &buf);
        r
    }

    fn gl_call_out_bytes(&mut self, target: u64, sig: &[u8], mut vals: Vec<u64>, idx: usize, guest: u64, len: usize) -> (u64, u128) {
        if guest == 0 || is_host_ptr(guest) || len == 0 {
            return self.gl_call(target, sig, &vals);
        }
        let mut buf = vec![0u8; len.min(64 << 20)];
        vals[idx] = buf.as_mut_ptr() as u64;
        let r = self.gl_call(target, sig, &vals);
        self.write_guest_bytes(guest, &buf);
        r
    }

    fn gl_call_in_bytes(&mut self, target: u64, sig: &[u8], mut vals: Vec<u64>, idx: usize, guest: u64, len: usize) -> (u64, u128) {
        if guest == 0 || is_host_ptr(guest) || len == 0 {
            return self.gl_call(target, sig, &vals);
        }
        let buf = self.guest_bytes(guest, len.min(64 << 20));
        vals[idx] = buf.as_ptr() as u64;
        self.gl_call(target, sig, &vals)
    }

    fn gl_call_string_arg(&mut self, target: u64, sig: &[u8], mut vals: Vec<u64>, idx: usize, guest: u64) -> (u64, u128) {
        if guest == 0 || is_host_ptr(guest) {
            return self.gl_call(target, sig, &vals);
        }
        let text = self.read_guest_cstr(guest, 8192);
        let Ok(c) = std::ffi::CString::new(text) else {
            return self.gl_call(target, sig, &vals);
        };
        vals[idx] = c.as_ptr() as u64;
        self.gl_call(target, sig, &vals)
    }

    fn call_gl_marshalled(&mut self, name: &str, target: u64, cpu: &mut Cpu, sig: &'static [u8]) -> Option<(u64, u128)> {
        let mut vals = self.gl_vals(cpu, sig);
        match name {
            "eglInitialize" => {
                let g1 = vals[1];
                let g2 = vals[2];
                let (r, f) = {
                    let mut a = [0i32; 1];
                    let mut b = [0i32; 1];
                    if g1 != 0 && !is_host_ptr(g1) { vals[1] = a.as_mut_ptr() as u64; }
                    if g2 != 0 && !is_host_ptr(g2) { vals[2] = b.as_mut_ptr() as u64; }
                    let r = self.gl_call(target, sig, &vals);
                    if g1 != 0 && !is_host_ptr(g1) { self.write_guest_i32s(g1, &a); }
                    if g2 != 0 && !is_host_ptr(g2) { self.write_guest_i32s(g2, &b); }
                    r
                };
                Some((r, f))
            }
            "eglChooseConfig" => {
                let attribs_g = vals[1];
                let configs_g = vals[2];
                let size = (vals[3] as i32).clamp(0, 1024) as usize;
                let num_g = vals[4];
                let mut attribs_buf: Vec<i32> = Vec::new();
                if attribs_g != 0 && !is_host_ptr(attribs_g) {
                    attribs_buf = self.guest_i32s_term(attribs_g);
                    vals[1] = attribs_buf.as_ptr() as u64;
                }
                let mut configs_buf: Vec<u64> = Vec::new();
                if configs_g != 0 && !is_host_ptr(configs_g) {
                    configs_buf = vec![0u64; size];
                    vals[2] = configs_buf.as_mut_ptr() as u64;
                }
                let mut num_buf = [0i32; 1];
                if num_g != 0 && !is_host_ptr(num_g) {
                    vals[4] = num_buf.as_mut_ptr() as u64;
                }
                let _ = &attribs_buf;
                let r = self.gl_call(target, sig, &vals);
                if configs_g != 0 && !is_host_ptr(configs_g) {
                    let count = (num_buf[0].max(0) as usize).min(size);
                    let mut bytes = Vec::with_capacity(count * 8);
                    for v in &configs_buf[..count] { bytes.extend_from_slice(&v.to_le_bytes()); }
                    self.write_guest_bytes(configs_g, &bytes);
                }
                if num_g != 0 && !is_host_ptr(num_g) { self.write_guest_i32s(num_g, &num_buf); }
                Some(r)
            }
            "eglGetConfigAttrib" | "eglQuerySurface" | "eglQueryContext" => {
                let g = vals[3];
                Some(self.gl_call_out_i32s(target, sig, vals, 3, g, 1))
            }
            "eglCreateContext" => {
                let g = vals[3];
                let mut buf: Vec<i32> = Vec::new();
                if g != 0 && !is_host_ptr(g) {
                    buf = self.guest_i32s_term(g);
                    vals[3] = buf.as_ptr() as u64;
                }
                let _ = &buf;
                Some(self.gl_call(target, sig, &vals))
            }
            "eglCreateWindowSurface" => {
                let win = vals[2];
                if win != 0 && !is_host_ptr(win) { vals[2] = self.host_window(win); }
                let g = vals[3];
                let mut buf: Vec<i32> = Vec::new();
                if g != 0 && !is_host_ptr(g) {
                    buf = self.guest_i32s_term(g);
                    vals[3] = buf.as_ptr() as u64;
                }
                let _ = &buf;
                Some(self.gl_call(target, sig, &vals))
            }
            "eglCreatePbufferSurface" => {
                let g = vals[2];
                let mut buf: Vec<i32> = Vec::new();
                if g != 0 && !is_host_ptr(g) {
                    buf = self.guest_i32s_term(g);
                    vals[2] = buf.as_ptr() as u64;
                }
                let _ = &buf;
                Some(self.gl_call(target, sig, &vals))
            }
            "eglCreatePixmapSurface" => {
                let g = vals[3];
                let mut buf: Vec<i32> = Vec::new();
                if g != 0 && !is_host_ptr(g) {
                    buf = self.guest_i32s_term(g);
                    vals[3] = buf.as_ptr() as u64;
                }
                let _ = &buf;
                Some(self.gl_call(target, sig, &vals))
            }
            "eglGetPlatformDisplay" | "eglGetPlatformDisplayEXT" => {
                let g = vals[2];
                let mut buf: Vec<i32> = Vec::new();
                if g != 0 && !is_host_ptr(g) {
                    buf = self.guest_i32s_term(g);
                    vals[2] = buf.as_ptr() as u64;
                }
                let _ = &buf;
                Some(self.gl_call(target, sig, &vals))
            }
            "eglCreateImage" | "eglCreateImageKHR" => {
                let g = vals[4];
                let mut buf: Vec<i32> = Vec::new();
                if g != 0 && !is_host_ptr(g) {
                    buf = self.guest_i32s_term(g);
                    vals[4] = buf.as_ptr() as u64;
                }
                let _ = &buf;
                Some(self.gl_call(target, sig, &vals))
            }
            "eglCreateSync" | "eglCreateSyncKHR" => {
                let g = vals[2];
                let mut buf: Vec<i32> = Vec::new();
                if g != 0 && !is_host_ptr(g) {
                    buf = self.guest_i32s_term(g);
                    vals[2] = buf.as_ptr() as u64;
                }
                let _ = &buf;
                Some(self.gl_call(target, sig, &vals))
            }
            "eglSwapBuffersWithDamageKHR" | "eglSetDamageRegionKHR" => {
                let rects = vals[2];
                let n = vals[3] as usize;
                let g = rects;
                Some(self.gl_call_in_bytes(target, sig, vals, 2, g, n.saturating_mul(16)))
            }
            "glGetIntegerv" => { let g = vals[1]; let n = gl_get_arity(vals[0] as u32); Some(self.gl_call_out_i32s(target, sig, vals, 1, g, n)) }
            "glGetFloatv" => { let g = vals[1]; let n = gl_get_arity(vals[0] as u32); Some(self.gl_call_out_bytes(target, sig, vals, 1, g, n * 4)) }
            "glGetBooleanv" => { let g = vals[1]; let n = if (vals[0] as u32) == 0x0C23 { 4 } else { 1 }; Some(self.gl_call_out_bytes(target, sig, vals, 1, g, n)) }
            "glGetTexLevelParameteriv" | "glGetTexParameteriv" => { let g = vals[3]; Some(self.gl_call_out_i32s(target, sig, vals, 3, g, 1)) }
            "glGetTexLevelParameterfv" | "glGetTexParameterfv" => {
                let g = vals[3];
                let n = if (vals[2] as u32) == 0x0BA8 { 16 } else { 1 };
                Some(self.gl_call_out_bytes(target, sig, vals, 3, g, n * 4))
            }
            "glGetFramebufferAttachmentParameteriv" => { let g = vals[3]; Some(self.gl_call_out_i32s(target, sig, vals, 3, g, 1)) }
            "glGetRenderbufferParameteriv" => { let g = vals[2]; Some(self.gl_call_out_i32s(target, sig, vals, 2, g, 1)) }
            "glGetProgramiv" | "glGetShaderiv" => { let g = vals[2]; Some(self.gl_call_out_i32s(target, sig, vals, 2, g, 1)) }
            "glGetProgramInfoLog" | "glGetShaderInfoLog" | "glGetShaderSource" => {
                let bufsize = (vals[1] as i32).clamp(0, 1 << 20) as usize;
                let len_g = vals[2];
                let buf_g = vals[3];
                let mut len_buf = [0i32; 1];
                if len_g != 0 && !is_host_ptr(len_g) { vals[2] = len_buf.as_mut_ptr() as u64; }
                let r = self.gl_call_out_bytes(target, sig, vals.clone(), 3, buf_g, bufsize);
                if len_g != 0 && !is_host_ptr(len_g) { self.write_guest_i32s(len_g, &len_buf); }
                Some(r)
            }
            "glGetActiveAttrib" | "glGetActiveUniform" => {
                let bufsize = (vals[2] as i32).clamp(0, 1 << 16) as usize;
                let len_g = vals[3];
                let size_g = vals[4];
                let type_g = vals[5];
                let name_g = vals[6];
                let mut len_buf = [0i32; 1];
                let mut size_buf = [0i32; 1];
                let mut type_buf = [0i32; 1];
                if len_g != 0 && !is_host_ptr(len_g) { vals[3] = len_buf.as_mut_ptr() as u64; }
                if size_g != 0 && !is_host_ptr(size_g) { vals[4] = size_buf.as_mut_ptr() as u64; }
                if type_g != 0 && !is_host_ptr(type_g) { vals[5] = type_buf.as_mut_ptr() as u64; }
                let r = self.gl_call_out_bytes(target, sig, vals, 6, name_g, bufsize);
                if len_g != 0 && !is_host_ptr(len_g) { self.write_guest_i32s(len_g, &len_buf); }
                if size_g != 0 && !is_host_ptr(size_g) { self.write_guest_i32s(size_g, &size_buf); }
                if type_g != 0 && !is_host_ptr(type_g) { self.write_guest_i32s(type_g, &type_buf); }
                Some(r)
            }
            "glGetAttachedShaders" => {
                let max_count = (vals[1] as i32).clamp(0, 65536) as usize;
                let count_g = vals[2];
                let objs_g = vals[3];
                let mut count_buf = [0i32; 1];
                if count_g != 0 && !is_host_ptr(count_g) { vals[2] = count_buf.as_mut_ptr() as u64; }
                let r = self.gl_call_out_bytes(target, sig, vals, 3, objs_g, max_count * 4);
                if count_g != 0 && !is_host_ptr(count_g) { self.write_guest_i32s(count_g, &count_buf); }
                Some(r)
            }
            "glGetUniformLocation" | "glGetAttribLocation" | "glGetFragDataLocation" => {
                let g = vals[1];
                Some(self.gl_call_string_arg(target, sig, vals, 1, g))
            }
            "glBindAttribLocation" | "glBindFragDataLocation" => {
                let g = vals[2];
                Some(self.gl_call_string_arg(target, sig, vals, 2, g))
            }
            "glGetUniformfv" | "glGetUniformiv" | "glGetUniformuiv" => {
                let g = vals[2];
                Some(self.gl_call_out_bytes(target, sig, vals, 2, g, 4))
            }
            "glGetVertexAttribPointerv" | "glGetBufferPointerv" => {
                let g = vals[2];
                Some(self.gl_call_out_bytes(target, sig, vals, 2, g, 8))
            }
            "glGetVertexAttribfv" => {
                let g = vals[2];
                let n = if (vals[1] as u32) == 0x8866 { 4 } else { 1 };
                Some(self.gl_call_out_bytes(target, sig, vals, 2, g, n * 4))
            }
            "glGetVertexAttribiv" => { let g = vals[2]; Some(self.gl_call_out_bytes(target, sig, vals, 2, g, 4)) }
            "glGetVertexAttribdv" => {
                let g = vals[2];
                let n = if (vals[1] as u32) == 0x8866 { 4 } else { 1 };
                Some(self.gl_call_out_bytes(target, sig, vals, 2, g, n * 8))
            }
            "glGenTextures" | "glGenBuffers" | "glGenFramebuffers" | "glGenRenderbuffers"
            | "glGenVertexArrays" | "glGenVertexArraysOES" | "glGenQueries" | "glGenQueriesEXT"
            | "glGenSamplers" | "glGenTransformFeedbacks" | "glGenProgramPipelines" | "glGenFencesNV"
            | "glCreateBuffers" | "glCreateFramebuffers" | "glCreateRenderbuffers" | "glCreateVertexArrays"
            | "glCreateTextures" | "glCreateSamplers" | "glCreateQueries" | "glCreateTransformFeedbacks" => {
                let n = (vals[0] as i32).clamp(0, 65536) as usize;
                let g = vals[1];
                Some(self.gl_call_out_bytes(target, sig, vals, 1, g, n * 4))
            }
            "glDeleteTextures" | "glDeleteBuffers" | "glDeleteFramebuffers" | "glDeleteRenderbuffers"
            | "glDeleteVertexArrays" | "glDeleteVertexArraysOES" | "glDeleteQueries" | "glDeleteQueriesEXT"
            | "glDeleteSamplers" | "glDeleteTransformFeedbacks" | "glDeleteProgramPipelines" | "glDeleteFencesNV" => {
                let n = (vals[0] as i32).clamp(0, 65536) as usize;
                let g = vals[1];
                Some(self.gl_call_in_bytes(target, sig, vals, 1, g, n * 4))
            }
            "glShaderSource" => {
                let count = (vals[1] as i32).clamp(0, 4096) as usize;
                let strings_g = vals[2];
                let lengths_g = vals[3];
                let mut owned: Vec<std::ffi::CString> = Vec::new();
                let mut host_ptrs: Vec<*const std::ffi::c_char> = Vec::new();
                if strings_g != 0 && !is_host_ptr(strings_g) {
                    for i in 0..count {
                        let p = self.memory.read_u64(strings_g + (i as u64) * 8).unwrap_or(0);
                        let text = self.read_guest_cstr(p, 1 << 16);
                        let c = std::ffi::CString::new(text).unwrap_or_default();
                        owned.push(c);
                    }
                    for c in &owned { host_ptrs.push(c.as_ptr()); }
                    vals[2] = host_ptrs.as_ptr() as u64;
                }
                if lengths_g != 0 && !is_host_ptr(lengths_g) {
                    let lens = self.guest_bytes(lengths_g, count * 4);
                    // Keep a host copy alive through the call by leaking a boxed copy.
                    let boxed: Box<[u8]> = lens.into_boxed_slice();
                    let ptr = Box::leak(boxed).as_ptr() as u64;
                    vals[3] = ptr;
                }
                let _ = &owned;
                Some(self.gl_call(target, sig, &vals))
            }
            "glTexImage2D" => {
                let pixels = vals[8];
                if pixels == 0 || is_host_ptr(pixels) {
                    Some(self.gl_call(target, sig, &vals))
                } else {
                    match gl_tex_bytes(vals[6] as u32, vals[7] as u32, vals[3], vals[4]) {
                        Some(sz) => Some(self.gl_call_in_bytes(target, sig, vals, 8, pixels, sz)),
                        None => { vals[8] = 0; Some(self.gl_call(target, sig, &vals)) }
                    }
                }
            }
            "glTexSubImage2D" => {
                let pixels = vals[8];
                if pixels == 0 || is_host_ptr(pixels) {
                    Some(self.gl_call(target, sig, &vals))
                } else {
                    match gl_tex_bytes(vals[6] as u32, vals[7] as u32, vals[4], vals[5]) {
                        Some(sz) => Some(self.gl_call_in_bytes(target, sig, vals, 8, pixels, sz)),
                        None => { vals[8] = 0; Some(self.gl_call(target, sig, &vals)) }
                    }
                }
            }
            "glTexImage1D" => {
                let pixels = vals[7];
                if pixels == 0 || is_host_ptr(pixels) {
                    Some(self.gl_call(target, sig, &vals))
                } else {
                    match gl_tex_bytes(vals[5] as u32, vals[6] as u32, vals[3], 1) {
                        Some(sz) => Some(self.gl_call_in_bytes(target, sig, vals, 7, pixels, sz)),
                        None => { vals[7] = 0; Some(self.gl_call(target, sig, &vals)) }
                    }
                }
            }
            "glTexSubImage1D" => {
                let pixels = vals[6];
                if pixels == 0 || is_host_ptr(pixels) {
                    Some(self.gl_call(target, sig, &vals))
                } else {
                    match gl_tex_bytes(vals[4] as u32, vals[5] as u32, vals[3], 1) {
                        Some(sz) => Some(self.gl_call_in_bytes(target, sig, vals, 6, pixels, sz)),
                        None => { vals[6] = 0; Some(self.gl_call(target, sig, &vals)) }
                    }
                }
            }
            "glReadPixels" => {
                let pixels = vals[6];
                if pixels == 0 || is_host_ptr(pixels) {
                    Some(self.gl_call(target, sig, &vals))
                } else {
                    let sz = gl_tex_bytes(vals[4] as u32, vals[5] as u32, vals[2], vals[3]).unwrap_or(4);
                    Some(self.gl_call_out_bytes(target, sig, vals, 6, pixels, sz))
                }
            }
            "glBufferData" => {
                let g = vals[2];
                let sz = (vals[1] as i64).clamp(0, 64 << 20) as usize;
                Some(self.gl_call_in_bytes(target, sig, vals, 2, g, sz))
            }
            "glBufferSubData" => {
                let g = vals[3];
                let sz = (vals[2] as i64).clamp(0, 64 << 20) as usize;
                Some(self.gl_call_in_bytes(target, sig, vals, 3, g, sz))
            }
            "glNamedBufferData" | "glNamedBufferDataEXT" => {
                let g = vals[2];
                let sz = (vals[1] as i64).clamp(0, 64 << 20) as usize;
                Some(self.gl_call_in_bytes(target, sig, vals, 2, g, sz))
            }
            "glNamedBufferSubData" | "glNamedBufferSubDataEXT" => {
                let g = vals[3];
                let sz = (vals[2] as i64).clamp(0, 64 << 20) as usize;
                Some(self.gl_call_in_bytes(target, sig, vals, 3, g, sz))
            }
            "glBufferStorage" | "glBufferStorageEXT" => {
                let g = vals[2];
                let sz = (vals[1] as i64).clamp(0, 64 << 20) as usize;
                Some(self.gl_call_in_bytes(target, sig, vals, 2, g, sz))
            }
            "glCompressedTexImage2D" => {
                let g = vals[7];
                let sz = (vals[6] as i64).clamp(0, 64 << 20) as usize;
                Some(self.gl_call_in_bytes(target, sig, vals, 7, g, sz))
            }
            "glCompressedTexSubImage2D" => {
                let g = vals[8];
                let sz = (vals[7] as i64).clamp(0, 64 << 20) as usize;
                Some(self.gl_call_in_bytes(target, sig, vals, 8, g, sz))
            }
            "glDrawBuffers" => {
                let n = vals[0] as usize;
                let g = vals[1];
                Some(self.gl_call_in_bytes(target, sig, vals, 1, g, n * 4))
            }
            "glInvalidateFramebuffer" | "glInvalidateSubFramebuffer" => {
                let idx = if name.starts_with("glInvalidateSub") { 3 } else { 2 };
                let n = vals[1] as usize;
                let g = vals[idx];
                Some(self.gl_call_in_bytes(target, sig, vals, idx, g, n * 4))
            }
            "glVertexAttribPointer" | "glVertexAttribIPointer" | "glVertexAttribLPointer" => {
                let ptr = vals[5];
                if ptr >= (1 << 20) && !is_host_ptr(ptr) {
                    // Reuse a bounded slot buffer per vertex-attribute index instead of
                    // leaking 64 KiB on every single draw call (was ~1.7 GiB / 2000 frames).
                    let idx = (vals[0] as usize) & 31;
                    let buf = self.guest_bytes(ptr, 64 * 1024);
                    static ATTR_BUFS: std::sync::OnceLock<std::sync::Mutex<Vec<Vec<u8>>>> = std::sync::OnceLock::new();
                    let mut slots = ATTR_BUFS
                        .get_or_init(|| std::sync::Mutex::new(vec![Vec::new(); 32]))
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    slots[idx] = buf;
                    vals[5] = slots[idx].as_ptr() as u64;
                    drop(slots);
                    Some(self.gl_call(target, sig, &vals))
                } else {
                    Some(self.gl_call(target, sig, &vals))
                }
            }
            "glDrawElements" => {
                let indices = vals[3];
                if indices >= (1 << 20) && !is_host_ptr(indices) && indices != 0 {
                    let sz = (vals[1] as usize).saturating_mul(gl_type_bytes(vals[2] as u32));
                    Some(self.gl_call_in_bytes(target, sig, vals, 3, indices, sz))
                } else { Some(self.gl_call(target, sig, &vals)) }
            }
            "glDrawElementsBaseVertex" => {
                let indices = vals[4];
                if indices >= (1 << 20) && !is_host_ptr(indices) && indices != 0 {
                    let sz = (vals[1] as usize).saturating_mul(gl_type_bytes(vals[2] as u32));
                    Some(self.gl_call_in_bytes(target, sig, vals, 4, indices, sz))
                } else { Some(self.gl_call(target, sig, &vals)) }
            }
            "glGetActiveUniformsiv" => {
                let count = (vals[1] as i32).clamp(0, 65536) as usize;
                let idx_g = vals[2];
                let params_g = vals[4];
                let mut idx_buf: Vec<u8> = Vec::new();
                if idx_g != 0 && !is_host_ptr(idx_g) {
                    idx_buf = self.guest_bytes(idx_g, count * 4);
                    vals[2] = idx_buf.as_ptr() as u64;
                }
                let _ = &idx_buf;
                Some(self.gl_call_out_bytes(target, sig, vals, 4, params_g, count * 4))
            }
            "glGetUniformIndices" => {
                let count = (vals[1] as i32).clamp(0, 4096) as usize;
                let names_g = vals[2];
                let indices_g = vals[3];
                let mut owned: Vec<std::ffi::CString> = Vec::new();
                let mut host_ptrs: Vec<*const std::ffi::c_char> = Vec::new();
                if names_g != 0 && !is_host_ptr(names_g) {
                    for i in 0..count {
                        let p = self.memory.read_u64(names_g + (i as u64) * 8).unwrap_or(0);
                        let text = self.read_guest_cstr(p, 8192);
                        owned.push(std::ffi::CString::new(text).unwrap_or_default());
                    }
                    for c in &owned { host_ptrs.push(c.as_ptr()); }
                    vals[2] = host_ptrs.as_ptr() as u64;
                }
                let _ = &owned;
                let _ = &host_ptrs;
                Some(self.gl_call_out_bytes(target, sig, vals, 3, indices_g, count * 4))
            }
            _ => {
                if let Some(elem) = gl_uniform_elem_bytes(name) {
                    let count = vals[1] as usize;
                    let ptr_idx = if name.starts_with("glUniformMatrix") { 3 } else { 2 };
                    let g = vals[ptr_idx];
                    return Some(self.gl_call_in_bytes(target, sig, vals, ptr_idx, g, count.saturating_mul(elem)));
                }
                None
            }
        }
    }


    fn call_gl_import(&mut self, name: &str, cpu: &mut Cpu) -> Result<bool, String> {
        if name == "eglGetProcAddress" || name == "eglGetProcAddressKHR" {
            let ptr = cpu.x(0);
            let requested = self.read_guest_cstr(ptr, 1024);
            if requested.is_empty() {
                cpu.set_x(0, 0);
                return Ok(true);
            }
            let known = crate::gl_signatures::gl_signature(&requested).is_some()
                || host_dlsym(&requested).is_some()
                || host_egl_get_proc_address(&requested).is_some();
            if known {
                let stub = self.import_stub(&requested);
                cpu.set_x(0, stub);
            } else {
                cpu.set_x(0, 0);
            }
            return Ok(true);
        }
        let Some(sig) = crate::gl_signatures::gl_signature(name) else {
            return Ok(false);
        };
        let Some(target) = host_dlsym(name).or_else(|| host_egl_get_proc_address(name)) else {
            return Ok(false);
        };
        if trace_gl() {
            eprintln!("[gl-trace] {name} sig={} x0=0x{:x} x1=0x{:x} x2=0x{:x} x3=0x{:x}",
                String::from_utf8_lossy(sig), cpu.x(0), cpu.x(1), cpu.x(2), cpu.x(3));
        }
        {
            static TRACE_DEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            static DEEP_SWAPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if *TRACE_DEEP.get_or_init(|| std::env::var_os("PENGUDROID_TRACE_DEEP").is_some()) {
                let s = DEEP_SWAPS.load(std::sync::atomic::Ordering::Relaxed) + 1;
                if name == "glUniform4fv" && matches!(s, 1 | 25 | 50 | 51 | 60 | 100) {
                    let loc = cpu.x(0) as i32;
                    let count = cpu.x(1) as usize;
                    let ptr = cpu.x(2);
                    if count > 0 && ptr != 0 {
                        let r = f32::from_bits(self.memory.read_u32(ptr).unwrap_or(0));
                        let g = f32::from_bits(self.memory.read_u32(ptr + 4).unwrap_or(0));
                        let b = f32::from_bits(self.memory.read_u32(ptr + 8).unwrap_or(0));
                        let a = f32::from_bits(self.memory.read_u32(ptr + 12).unwrap_or(0));
                        eprintln!("[deep-log] f={s} glUniform4fv loc={loc} count={count} rgba=({r:.3},{g:.3},{b:.3},{a:.3})");
                    }
                } else if name == "glUniform4f" && matches!(s, 1 | 25 | 50 | 51 | 60 | 100) {
                    let loc = cpu.x(0) as i32;
                    let r = f32::from_bits(cpu.get_v_s(0));
                    let g = f32::from_bits(cpu.get_v_s(1));
                    let b = f32::from_bits(cpu.get_v_s(2));
                    let a = f32::from_bits(cpu.get_v_s(3));
                    eprintln!("[deep-log] f={s} glUniform4f loc={loc} rgba=({r:.3},{g:.3},{b:.3},{a:.3})");
                } else if name == "eglSwapBuffers" {
                    let n = DEEP_SWAPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if matches!(n, 1 | 25 | 50 | 51 | 60 | 100 | 300 | 600) {
                        eprintln!("[deep-log] eglSwapBuffers #{n} tid={} lr=0x{:x}", self.current_tid, cpu.x(30));
                    }
                }
            }
        }
        if name == "eglSwapBuffers" {
            static TRACE_SWAP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            static SWAP_CNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if *TRACE_SWAP.get_or_init(|| std::env::var_os("PENGUDROID_TRACE_SWAP_STACK").is_some()) {
                let n = SWAP_CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if matches!(n, 1 | 25 | 50 | 51 | 60 | 100 | 200 | 500 | 1000) {
                    let mut chain: Vec<String> = Vec::new();
                    for i in 0..96u64 {
                        if let Ok(v) = self.memory.read_u64(cpu.sp + i * 8) {
                            if (0x180000000..0x180d8e5b0).contains(&v) {
                                chain.push(format!("0x{:x}", v - 0x180000000));
                                if chain.len() >= 10 { break; }
                            }
                        }
                    }
                    eprintln!("[swap-xray] #{n} tid={} lr=0x{:x} main_chain={chain:?}", self.current_tid, cpu.x(30));
                    let mut tids: Vec<u64> = self.guest_threads.keys().copied().collect();
                    tids.sort_unstable();
                    for tid in tids {
                        if let Some(t) = self.guest_threads.get(&tid) {
                            eprintln!("  [swap-xray] tid={tid} pc=0x{:x} done={} blocked={:?}", t.cpu.pc, t.done, t.blocked);
                        }
                    }
                }
            }
        }
        if let Some((ret, fp)) = self.call_gl_marshalled(name, target, cpu, sig) {
            cpu.set_x(0, ret);
            cpu.set_v_q(0, fp);
            return Ok(true);
        }
        let vals = self.gl_vals(cpu, sig);
        let (ret, fp) = self.gl_call(target, sig, &vals);
        cpu.set_x(0, ret);
        cpu.set_v_q(0, fp);
        if name == "eglSwapBuffers" {
            self.drain_x11_input(cpu);
        }
        Ok(true)
    }

    fn x11_keycode_to_android(kc: i32) -> Option<i32> {
        // Standard evdev+8 X11 keycodes on Linux
        match kc {
            111 => Some(19), // Up -> KEYCODE_DPAD_UP
            116 => Some(20), // Down -> KEYCODE_DPAD_DOWN
            113 => Some(21), // Left -> KEYCODE_DPAD_LEFT
            114 => Some(22), // Right -> KEYCODE_DPAD_RIGHT
            36 | 104 => Some(66), // Return / KP_Enter -> KEYCODE_ENTER
            65 => Some(62), // Space -> KEYCODE_SPACE
            9 => Some(4),   // Escape -> KEYCODE_BACK
            22 => Some(67), // BackSpace -> KEYCODE_DEL
            25 => Some(51), // W
            38 => Some(29), // A
            39 => Some(47), // S
            40 => Some(32), // D
            _ => None,
        }
    }

    fn dispatch_sdl_mouse(&mut self, outer_sp: u64, button: i32, action: i32, px: f32, py: f32) {
        let fn_ptr = self.sdl_mouse_fn;
        if fn_ptr == 0 || self.jni_env == 0 {
            return;
        }
        let mut sub = Cpu::new();
        sub.set_sp((outer_sp.saturating_sub(0x4000)) & !0xF);
        sub.set_x(0, self.jni_env);
        sub.set_x(1, self.sdl_class_obj);
        sub.set_x(2, button as u32 as u64);
        sub.set_x(3, action as u32 as u64);
        sub.set_x(4, 0); // relative = false
        sub.set_v_q(0, px.to_bits() as u128);
        sub.set_v_q(1, py.to_bits() as u128);
        sub.pc = fn_ptr;
        self.nested_depth += 1;
        let res = self.run_function_inner(sub, 200_000, false);
        self.nested_depth = self.nested_depth.saturating_sub(1);
        if action == 0 || action == 1 {
            eprintln!("[input-mouse] btn={button} action={action} ({px:.1},{py:.1}) -> {:?}", res.map(|(r, _)| r));
        }
    }

    fn dispatch_sdl_touch(&mut self, outer_sp: u64, action: i32, nx: f32, ny: f32) {
        let fn_ptr = self.sdl_touch_fn;
        if fn_ptr == 0 || self.jni_env == 0 {
            return;
        }
        let pressure = if action == 1 { 0.0f32 } else { 1.0f32 };
        let mut sub = Cpu::new();
        sub.set_sp((outer_sp.saturating_sub(0x4000)) & !0xF);
        sub.set_x(0, self.jni_env);
        sub.set_x(1, self.sdl_class_obj);
        sub.set_x(2, 0); // touchDevId
        sub.set_x(3, 0); // pointerFingerId
        sub.set_x(4, action as u32 as u64);
        sub.set_v_q(0, nx.to_bits() as u128);
        sub.set_v_q(1, ny.to_bits() as u128);
        sub.set_v_q(2, pressure.to_bits() as u128);
        sub.pc = fn_ptr;
        self.nested_depth += 1;
        let res = self.run_function_inner(sub, 200_000, false);
        self.nested_depth = self.nested_depth.saturating_sub(1);
        if action == 0 || action == 1 {
            eprintln!("[input-touch] action={action} ({nx:.3},{ny:.3}) -> {:?}", res.map(|(r, _)| r));
        }
    }

    fn dispatch_sdl_key(&mut self, outer_sp: u64, down: bool, keycode: i32) {
        let fn_ptr = if down { self.sdl_keydown_fn } else { self.sdl_keyup_fn };
        if fn_ptr == 0 || self.jni_env == 0 {
            return;
        }
        let mut sub = Cpu::new();
        sub.set_sp((outer_sp.saturating_sub(0x4000)) & !0xF);
        sub.set_x(0, self.jni_env);
        sub.set_x(1, self.sdl_class_obj);
        sub.set_x(2, keycode as u32 as u64);
        sub.pc = fn_ptr;
        self.nested_depth += 1;
        let _ = self.run_function_inner(sub, 200_000, false);
        self.nested_depth = self.nested_depth.saturating_sub(1);
    }

    fn drain_x11_input(&mut self, cpu: &mut Cpu) {
        self.swap_frame_count += 1;
        let frame = self.swap_frame_count;
        let outer_sp = cpu.sp;
        // Optional automated tap for headless/CI UI testing:
        // PENGUDROID_TEST_CLICK_AT=frame:x:y (normalized 0.0..=1.0)
        static TEST_CLICK: std::sync::OnceLock<Option<(u64, f32, f32)>> = std::sync::OnceLock::new();
        if let Some((tf, tx, ty)) = *TEST_CLICK.get_or_init(|| {
            let s = std::env::var("PENGUDROID_TEST_CLICK_AT").ok()?;
            let mut it = s.split(':');
            let f = it.next()?.parse().ok()?;
            let x = it.next()?.parse().ok()?;
            let y = it.next()?.parse().ok()?;
            Some((f, x, y))
        }) {
            if frame == tf {
                eprintln!("[input-test] click DOWN at frame={frame} ({tx:.3}, {ty:.3})");
                self.dispatch_sdl_mouse(outer_sp, 1, 0, tx * 1280.0, ty * 720.0);
                self.dispatch_sdl_touch(outer_sp, 0, tx, ty);
            } else if frame == tf + 3 {
                eprintln!("[input-test] click UP at frame={frame} ({tx:.3}, {ty:.3})");
                self.dispatch_sdl_mouse(outer_sp, 1, 1, tx * 1280.0, ty * 720.0);
                self.dispatch_sdl_touch(outer_sp, 1, tx, ty);
            }
        }
        type PollFn = unsafe extern "C" fn(*mut i32, *mut i32, *mut f32, *mut f32) -> i32;
        static POLL: std::sync::OnceLock<Option<PollFn>> = std::sync::OnceLock::new();
        let Some(poll) = *POLL.get_or_init(|| unsafe {
            let sym = libc::dlsym(
                libc::RTLD_DEFAULT,
                b"pengudroid_gleshim_poll_x11_event\0".as_ptr() as *const libc::c_char,
            );
            if sym.is_null() { None } else { Some(std::mem::transmute::<*mut libc::c_void, PollFn>(sym)) }
        }) else {
            return;
        };
        let (mut kind, mut arg, mut nx, mut ny) = (0i32, 0i32, 0f32, 0f32);
        while unsafe { poll(&mut kind, &mut arg, &mut nx, &mut ny) } != 0 {
            match kind {
                1 => {
                    self.dispatch_sdl_mouse(outer_sp, arg.max(1), 0, nx * 1280.0, ny * 720.0);
                    self.dispatch_sdl_touch(outer_sp, 0, nx, ny);
                }
                2 => {
                    self.dispatch_sdl_mouse(outer_sp, arg.max(1), 1, nx * 1280.0, ny * 720.0);
                    self.dispatch_sdl_touch(outer_sp, 1, nx, ny);
                }
                3 => {
                    self.dispatch_sdl_mouse(outer_sp, 0, 2, nx * 1280.0, ny * 720.0);
                    self.dispatch_sdl_touch(outer_sp, 2, nx, ny);
                }
                4 => if let Some(ak) = Self::x11_keycode_to_android(arg) { self.dispatch_sdl_key(outer_sp, true, ak); },
                5 => if let Some(ak) = Self::x11_keycode_to_android(arg) { self.dispatch_sdl_key(outer_sp, false, ak); },
                _ => {}
            }
        }
    }


    #[inline]
    fn is_guest_pc(&mut self, pc: u64) -> bool {
        if !self.guest_ranges_dirty && pc >= self.last_guest_lo && pc < self.last_guest_hi {
            return true;
        }
        if self.guest_ranges_dirty {
            self.guest_ranges.clear();
            for m in &self.modules {
                if m.unloaded { continue; }
                for seg in &m.loaded.segments {
                    let hi = seg.vaddr.saturating_add(seg.memsz);
                    if hi > seg.vaddr {
                        self.guest_ranges.push((seg.vaddr, hi));
                    }
                }
            }
            self.guest_ranges.sort_unstable();
            self.guest_ranges_dirty = false;
            self.last_guest_lo = 0;
            self.last_guest_hi = 0;
        }
        if let Ok(idx) = self.guest_ranges.binary_search_by(|&(lo, hi)| {
            if pc < lo { std::cmp::Ordering::Greater }
            else if pc >= hi { std::cmp::Ordering::Less }
            else { std::cmp::Ordering::Equal }
        }) {
            let (lo, hi) = self.guest_ranges[idx];
            self.last_guest_lo = lo;
            self.last_guest_hi = hi;
            true
        } else {
            false
        }
    }

    fn stub_for_pc(&self, pc: u64) -> Option<usize> {
        if pc < STUB_BASE || pc >= STUB_BASE + self.import_names.len() as u64 * 16 {
            return None;
        }
        let off = pc - STUB_BASE;
        if off % 16 != 0 {
            return None;
        }
        Some((off / 16) as usize)
    }

    fn run_function(&mut self, cpu: Cpu, max_steps: usize) -> Result<(u64, u128), String> {
        self.run_function_inner(cpu, max_steps, true)
    }

    fn run_function_inner(&mut self, mut cpu: Cpu, max_steps: usize, reset_sp: bool) -> Result<(u64, u128), String> {
        self.ensure_stack()?;
        if reset_sp {
            cpu.set_sp((STACK_TOP - 0x1000) & !0xF);
        }
        cpu.tpidr_el0 = self.tls_addr;
        cpu.set_x(30, SENTINEL);
        let mut hooks = NoHooks;
        let trace_exit = trace_exit();
        let trace_progress = trace_progress();
        let trace_imports = trace_imports();
        let profiling = std::env::var_os("PENGUDROID_PROFILE").is_some();
        let mut inst_cache = InstCache::new();
        let mut jit_cache = JitCache::new();
        let jit_enabled = use_jit();
        let trace_tick = trace_tick();
        let trace_mb = trace_mb();
        let no_jit_min: u64 = std::env::var("PENGUDROID_NO_JIT_MIN")
            .ok()
            .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .unwrap_or(u64::MAX);
        let jit_stats = std::env::var_os("PENGUDROID_ARM64_JIT_STATS").is_some();
        let mem_stats = std::env::var_os("PENGUDROID_MEM_STATS").is_some();
        let mut mem_stats_last = std::time::Instant::now();
        let miss_hist_on = std::env::var_os("PENGUDROID_ARM64_MISS_HIST").is_some();
        let mut miss_hist: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
        let mut miss_pc_hist: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
        let mut miss_hist_next: u64 = 10_000_000;
        let mut jit_misses: u64 = 0;
        let mut jit_insns: u64 = 0;
        let mut interp_insns: u64 = 0;
        let mut prof_step_ns: u64 = 0;
        let mut prof_start = std::time::Instant::now();
        let mut steps_until_progress: u32 = 200_000;
        for step_index in 0..max_steps {
            if self.scheduling_active && self.nested_depth == 0 && cpu.pc == SENTINEL && self.current_tid != 1 {
                let finished_tid = self.current_tid;
                let rv = cpu.x(0);
                if let Some(t) = self.guest_threads.get_mut(&finished_tid) {
                    t.done = true;
                    t.retval = rv;
                }
                self.slice_steps = 0;
                if self.switch_to_next(&mut cpu) {
                    continue;
                }
                if let Some(saved) = self.main_ctx.take() {
                    if trace_exit {
                        eprintln!("[exit-trace] fallback load main pc=0x{:x} x0={} finished_tid={finished_tid}", saved.pc, saved.x(0));
                    }
                    cpu = saved;
                    self.current_tid = 1;
                    self.main_blocked = BlockedState::Runnable;
                    continue;
                }
            }
            if self.scheduling_active && self.nested_depth == 0 {
                self.slice_steps += 1;
                if self.yield_requested {
                    self.yield_requested = false;
                    self.slice_steps = 0;
                    self.switch_to_next(&mut cpu);
                } else {
                    let limit = if self.current_tid == 1 {
                        main_slice_limit()
                    } else if multicore_enabled() {
                        50_000
                    } else {
                        250_000
                    };
                    if self.slice_steps >= limit {
                        self.slice_steps = 0;
                        self.switch_to_next(&mut cpu);
                    }
                }
            }
            if trace_exit && step_index > 0 && step_index % 50_000_000 == 0 {
                let mut parts: Vec<String> = Vec::new();
                parts.push(format!("main pc=0x{:x} blocked={:?}", self.main_ctx.as_ref().map(|c| c.pc).unwrap_or(cpu.pc), self.main_blocked));
                let mut tids: Vec<u64> = self.guest_threads.keys().cloned().collect();
                tids.sort_unstable();
                for tid in tids {
                    if let Some(t) = self.guest_threads.get(&tid) {
                        parts.push(format!("tid{tid} pc=0x{:x} done={} blocked={:?}", t.cpu.pc, t.done, t.blocked));
                    }
                }
                if let BlockedState::Cond(cond_addr, _) = self.main_blocked {
                    let obj = cond_addr.wrapping_sub(0x5e8);
                    eprintln!("[exit-trace] jobobj=0x{obj:x} state16=0x{:x} bytes1560={} 1561={} 1563={} cond_table={}", self.memory.read_u16(obj + 1560).unwrap_or(0), self.memory.read_u8(obj + 1560).unwrap_or(0), self.memory.read_u8(obj + 1561).unwrap_or(0), self.memory.read_u8(obj + 1563).unwrap_or(0), self.cond_table.get(&cond_addr).copied().unwrap_or(0));
                }
                eprintln!("[exit-trace] threads @steps={step_index} cur={} :: {}", self.current_tid, parts.join(" | "));
            }
            if trace_exit && self.nested_depth == 0 {
                if (0x180ba_3118..=0x180ba_3160).contains(&cpu.pc) {
                    let obj = cpu.x(19);
                    eprintln!("[exit-trace] submitter tid={} pc=0x{:x} obj=0x{obj:x} b1560={} b1561={} b1563={}", self.current_tid, cpu.pc, self.memory.read_u8(obj + 1560).unwrap_or(0), self.memory.read_u8(obj + 1561).unwrap_or(0), self.memory.read_u8(obj + 1563).unwrap_or(0));
                }
                if cpu.pc == 0x1804_878ec {
                    let obj = cpu.x(8);
                    eprintln!("[exit-trace] predicate object=0x{obj:x} byte8=0x{:x}", self.memory.read_u8(obj + 8).unwrap_or(0));
                }
                if cpu.pc == 0x1807c_701c {
                    eprintln!("[exit-trace] QUIT event (0x100) sets w28");
                }
                if cpu.pc == 0x1807c_7140 {
                    eprintln!("[exit-trace] update487884 result w0={}", cpu.x(0));
                }
                if cpu.pc == 0x1807c_6ed4 {
                    let sp_str = cpu.x(9);
                    eprintln!("[exit-trace] hashcheck string ptr=0x{sp_str:x} text={:?}", self.read_guest_cstr(sp_str, 256));
                }
                if cpu.pc == 0x1807c_6f08 {
                    eprintln!("[exit-trace] hashcheck computed=0x{:x} expected=0x{:x}", cpu.x(10), cpu.x(8));
                }
                if cpu.pc == 0x1807c_6f10 {
                    eprintln!("[exit-trace] after hashcheck match");
                }
                if cpu.pc == 0x1807c_7024 {
                    eprintln!("[exit-trace] no-event path (PollEvent=0)");
                }
                if cpu.pc == 0x1807c_71c4 {
                    eprintln!("[exit-trace] exit cleanup entry w28={}", cpu.x(28));
                }
                if cpu.pc == 0x1807c_7258 {
                    eprintln!("[exit-trace] epilogue entry x0={}", cpu.x(0));
                }
                if cpu.pc == 0x1807c_7064 {
                    eprintln!("[exit-trace] resize path");
                }
                if cpu.pc == 0x1807c_70b8 {
                    eprintln!("[exit-trace] after-resize flag={}", self.memory.read_u8(cpu.x(26) + 2040).unwrap_or(0));
                }
                if cpu.pc == 0x1807c_71c0 {
                    eprintln!("[exit-trace] loop-bottom w28={}", cpu.x(28));
                }
            }
            if trace_tick {
                static TICK_CNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                static DRAW_CNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if cpu.pc == 0x1807c_713c {
                    let n = TICK_CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n <= 5 || (50..=55).contains(&n) || matches!(n, 100 | 200 | 500) {
                        let s0 = f32::from_bits(cpu.get_v_s(0));
                        let s1 = f32::from_bits(cpu.get_v_s(1));
                        eprintln!("[tick-trace] frame={n} dt_s0={s0:.6} dt_s1={s1:.6}");
                    }
                } else if cpu.pc == 0x1809a_a1a4 {
                    let n = TICK_CNT.load(std::sync::atomic::Ordering::Relaxed);
                    if n == 50 || n == 100 {
                        let target = cpu.x(8);
                        eprintln!("[tick-trace] f={n} TICK obj=0x{:x} fn=0x{:x} (off=0x{:x})", cpu.x(0), target, target.saturating_sub(0x180000000));
                    }
                } else if cpu.pc == 0x1809b_1608 {
                    let n = DRAW_CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let f = TICK_CNT.load(std::sync::atomic::Ordering::Relaxed);
                    if f == 50 || f == 100 || n <= 12 {
                        let target = cpu.x(8);
                        eprintln!("[tick-trace] f={f} DRAW #{n} obj=0x{:x} fn=0x{:x} (off=0x{:x})", cpu.x(0), target, target.saturating_sub(0x180000000));
                    }
                }
            }
            if trace_mb && MB_TRACE_ARMED.load(std::sync::atomic::Ordering::Relaxed) {
                let pc = cpu.pc;
                let tag = match pc {
                    0x18056_8db8 => Some("QuickMatch/NetGameTest MB_HEADING"),
                    0x1806b_5144 => Some("Store_MB_Error MB_HEADING"),
                    0x1806c_e278 => Some("PosterCup_Resume MB_HEADING"),
                    0x1806e_50ac => Some("Store_RedeemCode MB_HEADING"),
                    0x1806f_ce64 => Some("Online_Error_Login MB_HEADING"),
                    0x18071_9824 => Some("Tip_Heading MB_HEADING"),
                    0x18073_e118 => Some("Disconnected MB_HEADING"),
                    0x18078_753c => Some("RetryCancel MB_HEADING"),
                    0x18085_7cd0 => Some("Generic MessageBoxes MB_HEADING"),
                    0x18085_7748 => Some("MessageBoxes ref"),
                    0x1808a_83d4 => Some("Language_%s ref"),
                    0x180d7_e800 | 0x180d7_e8d0 | 0x180d7_e920 | 0x180d7_e940 | 0x180d7_e974 | 0x180d7_ebe0 | 0x180d7_ec0c => Some("ssl3_record_tls13 ERR"),
                    _ => None,
                };
                    if let Some(t) = tag {
                        let lr = cpu.x(30);
                        let mut bt = String::new();
                        for i in 0..8u64 {
                            let v = self.memory.read_u64(cpu.sp + i * 8).unwrap_or(0);
                            if (0x180000000..0x180d8e5b0).contains(&v) {
                                bt.push_str(&format!(" sp+{}:0x{:x}", i*8, v - 0x180000000));
                            }
                        }
                        let fp = cpu.x(29);
                        let mut cur_fp = fp;
                        for _ in 0..8 {
                            if cur_fp < 0x100000 || cur_fp > 0x400000000 { break; }
                            let next_fp = self.memory.read_u64(cur_fp).unwrap_or(0);
                            let ret = self.memory.read_u64(cur_fp + 8).unwrap_or(0);
                            if (0x180000000..0x180d8e5b0).contains(&ret) {
                                bt.push_str(&format!(" >0x{:x}", ret - 0x180000000));
                            }
                            if next_fp <= cur_fp || next_fp - cur_fp > 0x100000 { break; }
                            cur_fp = next_fp;
                        }
                        eprintln!(
                            "[mb-trace] HIT {t} pc=0x{pc:x} lr=0x{lr:x} (off=0x{:x}) x0=0x{:x} x1=0x{:x} x2=0x{:x} x3=0x{:x} bt=[{bt}]",
                            lr.saturating_sub(0x180000000),
                            cpu.x(0), cpu.x(1), cpu.x(2), cpu.x(3),
                        );
                    }
            }
            steps_until_progress -= 1;
            if steps_until_progress == 0 {
                steps_until_progress = 200_000;
                if jit_stats {
                    eprintln!(
                        "[jit-stats] tid={} pc=0x{:x} x13=0x{:x} compiled={} exec={} misses={} jit_insns={} interp_insns={}",
                        self.current_tid, cpu.pc, cpu.x(13), jit_cache.compiled_blocks, jit_cache.executed_blocks, jit_misses, jit_insns, interp_insns
                    );
                }
                if mem_stats && mem_stats_last.elapsed() >= std::time::Duration::from_secs(1) {
                    mem_stats_last = std::time::Instant::now();
                    let pages = self.memory.page_count();
                    let pages_mb = (pages * 4096) as f64 / (1024.0 * 1024.0);
                    let heap_mb = self.heap_next.saturating_sub(HEAP_BASE) as f64 / (1024.0 * 1024.0);
                    let alloc_live_cnt = self.alloc_sizes.len();
                    let alloc_live_mb: f64 = self.alloc_sizes.values().copied().sum::<u64>() as f64 / (1024.0 * 1024.0);
                    let (shared_bump, shared_live, shared_cnt, shared_freed) = self.shared_alloc.stats();
                    let shared_mb = shared_bump as f64 / (1024.0 * 1024.0);
                    let shared_live_mb = shared_live as f64 / (1024.0 * 1024.0);
                    let shared_freed_mb = shared_freed as f64 / (1024.0 * 1024.0);
                    let assets_cnt = self.assets_map.len();
                    let assets_mb: f64 = self.assets_map.values().map(|a| a.data.resident_bytes()).sum::<u64>() as f64 / (1024.0 * 1024.0);
                    let zip_cnt: usize = self.zip_cache.values().map(|v| v.len()).sum();
                    eprintln!(
                        "[mem-stats] pages={pages} ({pages_mb:.1}MB) heap_bump={heap_mb:.1}MB alloc_live={alloc_live_cnt} ({alloc_live_mb:.1}MB) shared={shared_mb:.1}MB (live={shared_cnt}/{shared_live_mb:.1}MB freed={shared_freed_mb:.1}MB) assets={assets_cnt} ({assets_mb:.1}MB) zip_entries={zip_cnt} jit_blocks={}",
                        jit_cache.compiled_blocks
                    );
                }
                if trace_progress {
                    let wall_ns = prof_start.elapsed().as_nanos() as u64;
                    eprintln!("[pengudroid-arm64] progress thread={:?} steps={step_index} pc=0x{:x} sp=0x{:x} lr=0x{:x} prof_step={:.1}%", std::thread::current().name(), cpu.pc, cpu.sp, cpu.x(30), if wall_ns > 0 { prof_step_ns as f64 * 100.0 / wall_ns as f64 } else { 0.0 });
                    prof_start = std::time::Instant::now();
                    prof_step_ns = 0;
                }
            }
            if cpu.pc == SENTINEL {
                if trace_exit {
                    eprintln!("[exit-trace] SENTINEL return current_tid={} x0={} x30=0x{:x}", self.current_tid, cpu.x(0), cpu.x(30));
                }
                return Ok((cpu.x(0), cpu.get_v_q(0)));
            }
            let mb_armed = trace_mb && MB_TRACE_ARMED.load(std::sync::atomic::Ordering::Relaxed);
            let jit_here = jit_enabled && cpu.pc < no_jit_min;
            let mut step_result = if profiling && step_index % 1024 == 0 {
                let t0 = std::time::Instant::now();
                let r = step(&mut cpu, &mut self.memory, &mut hooks);
                prof_step_ns += (t0.elapsed().as_nanos() as u64) * 1024;
                r
            } else if jit_here && !trace_exit && !trace_progress && !trace_tick && !mb_armed && jit_cache.try_run(&mut cpu, &mut self.memory) > 0 {
                Ok(Step::Continue)
            } else {
                inst_cache.step_cached(&mut cpu, &mut self.memory, &mut hooks)
            };
            // Fast inner burst loop: while executing straight inside the cached
            // guest code segment with no tracing/profiling active, hoist all
            // scheduler, SENTINEL, stub, and range checks out of the hot loop.
            if !trace_exit && !trace_progress && !trace_tick && !mb_armed && !profiling && !self.guest_ranges_dirty && cpu.pc < no_jit_min {
                let lo = self.last_guest_lo;
                let hi = self.last_guest_hi.min(no_jit_min);
                if matches!(step_result, Ok(Step::Continue)) && cpu.pc >= lo && cpu.pc < hi && self.scheduling_active && self.nested_depth == 0 && !self.yield_requested {
                    let limit = if self.current_tid == 1 {
                        main_slice_limit()
                    } else if multicore_enabled() {
                        50_000
                    } else {
                        250_000
                    };
                    let budget = limit.saturating_sub(self.slice_steps).min(4096);
                    let mut ran = 0u64;
                    while ran < budget {
                        if jit_enabled {
                            let (n, missed) = jit_cache.try_run_burst(&mut cpu, &mut self.memory, lo, hi, budget - ran);
                            jit_insns += n;
                            ran += n;
                            if !missed {
                                break;
                            }
                            jit_misses += 1;
                            if miss_hist_on {
                                let mpc = cpu.pc;
                                *miss_pc_hist.entry(mpc).or_insert(0) += 1;
                                if let Ok(ins) = self.memory.fetch_u32(mpc) {
                                    *miss_hist.entry(ins).or_insert(0) += 1;
                                }
                                if jit_misses >= miss_hist_next {
                                    miss_hist_next += 20_000_000;
                                    let mut top_op: Vec<(u32, u64)> = miss_hist.iter().map(|(&k, &v)| (k, v)).collect();
                                    top_op.sort_by(|a, b| b.1.cmp(&a.1));
                                    let mut top_pc: Vec<(u64, u64)> = miss_pc_hist.iter().map(|(&k, &v)| (k, v)).collect();
                                    top_pc.sort_by(|a, b| b.1.cmp(&a.1));
                                    eprintln!("[miss-hist] total_misses={jit_misses}");
                                    for (op, cnt) in top_op.iter().take(12) {
                                        eprintln!("  op=0x{op:08x} cnt={cnt}");
                                    }
                                    for (p, cnt) in top_pc.iter().take(10) {
                                        let ins = self.memory.fetch_u32(*p).unwrap_or(0);
                                        eprintln!("  pc=0x{p:x} op=0x{ins:08x} cnt={cnt}");
                                    }
                                }
                            }
                        }
                        interp_insns += 1;
                        let r = inst_cache.step_cached(&mut cpu, &mut self.memory, &mut hooks);
                        if !matches!(r, Ok(Step::Continue)) || cpu.pc < lo || cpu.pc >= hi {
                            step_result = r;
                            ran += 1;
                            break;
                        }
                        ran += 1;
                    }
                    self.slice_steps += ran;
                }
            }
            match step_result {
                Ok(Step::Continue) => {
                    let next = cpu.pc;
                    if next == SENTINEL && (self.current_tid == 1 || !self.sched_can_switch()) {
                        return Ok((cpu.x(0), cpu.get_v_q(0)));
                    }
                    // Worker finishing via Continue-to-SENTINEL is handled by
                    // the worker-finish check at the top of the next iteration.
                    if let Some(idx) = self.stub_for_pc(next) {
                        if trace_imports {
                            eprintln!("[pengudroid-arm64] import {}", self.import_names[idx]);
                        }
                        match self.import_fast.get(idx).copied().unwrap_or(FastImport::Other) {
                            FastImport::MutexLock => {
                                let m = cpu.x(0);
                                let cur = self.current_tid;
                                if multicore_enabled() {
                                    if self.shared_sync.mutex_trylock(m, cur) != 0 {
                                        self.set_blocked_current(BlockedState::Mutex(m));
                                    }
                                } else {
                                    match self.mutex_table.get(&m).copied() {
                                        None => { self.mutex_table.insert(m, (cur, 1)); }
                                        Some((owner, count)) if owner == cur => { self.mutex_table.insert(m, (owner, count + 1)); }
                                        Some(_) => { self.set_blocked_current(BlockedState::Mutex(m)); }
                                    }
                                }
                                cpu.set_x(0, 0);
                            }
                            FastImport::MutexUnlock => {
                                if multicore_enabled() {
                                    self.shared_sync.mutex_unlock(cpu.x(0), self.current_tid);
                                } else {
                                    self.guest_mutex_unlock_current(cpu.x(0));
                                }
                                cpu.set_x(0, 0);
                            }
                            FastImport::ClockGettime => {
                                let clk_id = cpu.x(0) as i32;
                                let tp = cpu.x(1);
                                let dur = if clk_id == 0 {
                                    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default()
                                } else {
                                    static MONO_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
                                    MONO_START.get_or_init(std::time::Instant::now).elapsed()
                                };
                                let _ = self.memory.write_u64(tp, dur.as_secs());
                                let _ = self.memory.write_u64(tp + 8, dur.subsec_nanos() as u64);
                                cpu.set_x(0, 0);
                            }
                            FastImport::Memcmp => {
                                let (a, b, len) = (cpu.x(0), cpu.x(1), cpu.x(2));
                                let mut r = 0i32;
                                let mut off = 0u64;
                                let mut ba = [0u8; 256];
                                let mut bb = [0u8; 256];
                                while off < len {
                                    let n = (len - off).min(256) as usize;
                                    if self.memory.read_bytes(a.wrapping_add(off), &mut ba[..n]).is_ok()
                                        && self.memory.read_bytes(b.wrapping_add(off), &mut bb[..n]).is_ok()
                                    {
                                        if ba[..n] != bb[..n] {
                                            for i in 0..n {
                                                if ba[i] != bb[i] {
                                                    r = ba[i] as i32 - bb[i] as i32;
                                                    break;
                                                }
                                            }
                                            break;
                                        }
                                        off += n as u64;
                                    } else {
                                        for i in off..len {
                                            let xa = self.memory.read_u8(a.wrapping_add(i)).unwrap_or(0);
                                            let xb = self.memory.read_u8(b.wrapping_add(i)).unwrap_or(0);
                                            if xa != xb { r = xa as i32 - xb as i32; break; }
                                        }
                                        break;
                                    }
                                }
                                cpu.set_x(0, r as i64 as u64);
                            }
                            FastImport::Memcpy => {
                                let (dst, src, len) = (cpu.x(0), cpu.x(1), cpu.x(2) as usize);
                                if len <= 256 {
                                    let mut buf = [0u8; 256];
                                    if self.memory.read_bytes(src, &mut buf[..len]).is_ok() {
                                        let _ = self.memory.write_bytes(dst, &buf[..len]);
                                    }
                                } else if let Ok(bytes) = self.memory.read_slice(src, len) {
                                    let _ = self.memory.write_bytes(dst, &bytes);
                                }
                                cpu.set_x(0, dst);
                            }
                            FastImport::Memset => {
                                let (dst, val, mut len) = (cpu.x(0), cpu.x(1) as u8, cpu.x(2) as usize);
                                if len <= 128 {
                                    let chunk = [val; 128];
                                    let _ = self.memory.write_bytes(dst, &chunk[..len]);
                                } else {
                                    let chunk = [val; 4096];
                                    let mut off = 0u64;
                                    while len > 0 {
                                        let n = len.min(chunk.len());
                                        let _ = self.memory.write_bytes(dst.wrapping_add(off), &chunk[..n]);
                                        off += n as u64;
                                        len -= n;
                                    }
                                }
                                cpu.set_x(0, dst);
                            }
                            FastImport::Strcmp => {
                                let (a, b) = (cpu.x(0), cpu.x(1));
                                let mut r = 0i32;
                                for i in 0u64..(1 << 16) {
                                    let ca = self.memory.read_u8(a.wrapping_add(i)).unwrap_or(0);
                                    let cb = self.memory.read_u8(b.wrapping_add(i)).unwrap_or(0);
                                    if ca != cb { r = ca as i32 - cb as i32; break; }
                                    if ca == 0 { break; }
                                }
                                cpu.set_x(0, r as i64 as u64);
                            }
                            FastImport::Strlen => {
                                let ptr = cpu.x(0);
                                let mut len = 0u64;
                                while len < (1 << 20) {
                                    match self.memory.read_u8(ptr.wrapping_add(len)) {
                                        Ok(0) | Err(_) => break,
                                        Ok(_) => len += 1,
                                    }
                                }
                                cpu.set_x(0, len);
                            }
                            FastImport::Noop0 => {
                                cpu.set_x(0, 0);
                            }
                            FastImport::Other => {
                                let name = self.import_names[idx].clone();
                                self.call_import(&name, &mut cpu)?;
                            }
                        }
                        cpu.pc = cpu.x(30);
                    } else if !self.is_guest_pc(next) {
                        if next >= pengudroid_arm64::memory::HOST_ACCESS_MIN {
                            self.call_host(&mut cpu, next)?;
                            cpu.pc = cpu.x(30);
                        } else {
                            let mut stack_words = Vec::new();
                            for i in 0..12u64 {
                                if let Ok(v) = self.memory.read_u64(cpu.sp + i * 8) {
                                    stack_words.push(format!("0x{v:x}"));
                                }
                            }
                            let mut x19_words = Vec::new();
                            for i in 0..8u64 {
                                if let Ok(v) = self.memory.read_u64(cpu.x(19) + i * 8) {
                                    x19_words.push(format!("0x{v:x}"));
                                }
                            }
                            eprintln!("[pengudroid-arm64] x19 mem: {}", x19_words.join(", "));
                            return Err(format!(
                                "branch to unmapped address 0x{next:x} (from LR 0x{:x}, sp=0x{:x}, x19=0x{:x}, x20=0x{:x}, stack=[{}])",
                                cpu.x(30), cpu.sp, cpu.x(19), cpu.x(20), stack_words.join(", ")
                            ));
                        }
                    }
                }
                Ok(Step::Syscall { number, args }) => {
                    self.handle_syscall(&mut cpu, number, args);
                }
                Ok(Step::Return) => {
                    if cpu.pc == SENTINEL && (self.current_tid == 1 || !self.sched_can_switch()) {
                        return Ok((cpu.x(0), cpu.get_v_q(0)));
                    }
                    // Worker finishing via RET: handled by the worker-finish
                    // check at the top of the next iteration.
                }
                Err(fault) => {
                    let mut extra = String::new();
                    if let pengudroid_arm64::FaultKind::Memory { addr, .. } = fault.kind {
                        if let Some(idx) = self.stub_for_pc(addr) {
                            extra = format!(" (import data symbol '{}')", self.import_names[idx]);
                        }
                    }
                    let mut bt = Vec::new();
                    let mut fp = cpu.x(29);
                    for _ in 0..12 {
                        if fp < 0x10000 { break; }
                        let next_fp = self.memory.read_u64(fp).unwrap_or(0);
                        let ret_pc = self.memory.read_u64(fp + 8).unwrap_or(0);
                        if ret_pc == 0 { break; }
                        bt.push(format!("0x{ret_pc:x}"));
                        if next_fp <= fp || next_fp - fp > 0x10_0000 { break; }
                        fp = next_fp;
                    }
                    eprintln!("[arm64-fault] {fault}{extra}");
                    eprintln!(
                        "[arm64-fault] x0=0x{:x} x1=0x{:x} x2=0x{:x} x8=0x{:x} x9=0x{:x} x19=0x{:x} x20=0x{:x} sp=0x{:x} lr=0x{:x} bt={:?}",
                        cpu.x(0), cpu.x(1), cpu.x(2), cpu.x(8), cpu.x(9), cpu.x(19), cpu.x(20), cpu.sp, cpu.x(30), bt
                    );
                    return Err(format!("{fault}{extra}"));
                }
            }
        }
        Err(format!("step limit ({max_steps}) exceeded at pc=0x{:x}", cpu.pc))
    }

    fn host_invoke(&mut self, target: u64, ints: &[u64], fps: &[u128]) -> (u64, u128) {
        let mut frame = HostRegs::default();
        let mut r = [0u64; 6];
        for (i, v) in ints.iter().take(6).enumerate() { r[i] = *v; }
        frame.rdi = r[0]; frame.rsi = r[1]; frame.rdx = r[2];
        frame.rcx = r[3]; frame.r8 = r[4]; frame.r9 = r[5];
        for (i, v) in fps.iter().take(8).enumerate() { frame.xmm[i] = *v; }
        // SAFETY: target is a live host function pointer from the JNI runtime.
        unsafe { pd_call_host(target as usize, &mut frame) };
        (frame.ret_rax, frame.ret_xmm0)
    }

    fn read_host_cstr(&self, ptr: u64) -> String {
        if ptr == 0 { return String::new(); }
        // SAFETY: host JNI returned a NUL-terminated string pointer.
        unsafe { std::ffi::CStr::from_ptr(ptr as *const std::ffi::c_char) }
            .to_string_lossy()
            .into_owned()
    }

    fn keep_cstring(&mut self, text: &str) -> u64 {
        let c = std::ffi::CString::new(text.replace('\0', " ")).unwrap_or_default();
        let ptr = c.as_ptr() as u64;
        self.kept_cstrings.push(c);
        ptr
    }

    fn cache_jni(&mut self, env: u64) {
        if env < pengudroid_arm64::memory::HOST_ACCESS_MIN { return; }
        let table = self.memory.read_u64(env).unwrap_or(0);
        if table == 0 { return; }
        for i in 0..240u32 {
            if let Ok(ptr) = self.memory.read_u64(table + u64::from(i) * 8) {
                if ptr != 0 {
                    self.jni_funcs.insert(ptr, i);
                }
            }
        }
    }

    fn call_jni(&mut self, index: u32, cpu: &mut Cpu) -> Result<(), String> {
        let env = cpu.x(0);
        if trace_jni() {
            eprintln!("[pengudroid-arm64] jni enter slot {index} x1=0x{:x} x2=0x{:x} x3=0x{:x}", cpu.x(1), cpu.x(2), cpu.x(3));
        }
        let a = [cpu.x(1), cpu.x(2), cpu.x(3), cpu.x(4), cpu.x(5), cpu.x(6)];
        let mut ret = 0u64;
        match index {
            4 => ret = 0x10006, // GetVersion: JNI 1.6
            6 => { // FindClass
                let name = self.read_guest_cstr(a[0], 4096);
                let host = self.keep_cstring(&name);
                let (r, _) = self.host_invoke(self.host_jni(6)?, &[env, host], &[]);
                ret = r;
            }
            14 => { // ThrowNew
                let msg = self.read_guest_cstr(a[1], 4096);
                let host = self.keep_cstring(&msg);
                let (r, _) = self.host_invoke(self.host_jni(14)?, &[env, a[0], host], &[]);
                ret = r;
            }
            15 | 16 | 17 | 18 | 228 => { // exceptions
                let (r, _) = self.host_invoke(self.host_jni(index)?, &[env], &[]);
                ret = r;
            }
            21 | 22 | 23 | 24 | 25 | 26 | 31 | 226 | 227 => {
                let (r, _) = self.host_invoke(self.host_jni(index)?, &[env, a[0]], &[]);
                ret = r;
            }
            33 | 113 => { // GetMethodID / GetStaticMethodID
                let name = self.read_guest_cstr(a[1], 1024);
                let sig = self.read_guest_cstr(a[2], 1024);
                let hn = self.keep_cstring(&name);
                let hs = self.keep_cstring(&sig);
                let (r, _) = self.host_invoke(self.host_jni(index)?, &[env, a[0], hn, hs], &[]);
                if r != 0 { self.method_sigs.insert(r, sig); }
                ret = r;
            }
            94 | 144 => { // GetFieldID / GetStaticFieldID
                let name = self.read_guest_cstr(a[1], 1024);
                let sig = self.read_guest_cstr(a[2], 1024);
                let hn = self.keep_cstring(&name);
                let hs = self.keep_cstring(&sig);
                let (r, _) = self.host_invoke(self.host_jni(index)?, &[env, a[0], hn, hs], &[]);
                ret = r;
            }
            95..=103 => { // Get*Field
                let (r, f) = self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1]], &[]);
                if index == 102 || index == 103 { cpu.set_v_q(0, f); } else { ret = r; }
            }
            104..=112 => { // Set*Field
                let float_arg = index == 111 || index == 112;
                let (r, _) = if float_arg {
                    self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1]], &[cpu.get_v_q(0)])
                } else {
                    self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1], a[2]], &[])
                };
                ret = r;
            }
            145..=153 => { // GetStatic*Field
                let (r, f) = self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1]], &[]);
                if index == 152 || index == 153 { cpu.set_v_q(0, f); } else { ret = r; }
            }
            154..=162 => { // SetStatic*Field
                let float_arg = index == 161 || index == 162;
                let (r, _) = if float_arg {
                    self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1]], &[cpu.get_v_q(0)])
                } else {
                    self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1], a[2]], &[])
                };
                ret = r;
            }
            167 => { // NewStringUTF
                let text = self.read_guest_cstr(a[0], 1 << 20);
                let host = self.keep_cstring(&text);
                let (r, _) = self.host_invoke(self.host_jni(167)?, &[env, host], &[]);
                ret = r;
            }
            168 => { // GetStringUTFLength
                let (r, _) = self.host_invoke(self.host_jni(168)?, &[env, a[0]], &[]);
                ret = r;
            }
            169 => { // GetStringUTFChars
                let (r, _) = self.host_invoke(self.host_jni(169)?, &[env, a[0], 0], &[]);
                if r == 0 { ret = 0; } else {
                    let text = self.read_host_cstr(r);
                    let guest = self.alloc_guest(text.len() as u64 + 1, 1)?;
                    let _ = self.memory.write_bytes(guest, text.as_bytes());
                    let _ = self.memory.write_u8(guest + text.len() as u64, 0);
                    ret = guest;
                }
            }
            170 => { // ReleaseStringUTFChars
                let (r, _) = self.host_invoke(self.host_jni(170)?, &[env, a[0], a[1]], &[]);
                ret = r;
            }
            171 => { // GetArrayLength
                let (r, _) = self.host_invoke(self.host_jni(171)?, &[env, a[0]], &[]);
                ret = r;
            }
            172 => { // NewObjectArray
                let (r, _) = self.host_invoke(self.host_jni(172)?, &[env, a[0], a[1], a[2]], &[]);
                ret = r;
            }
            175..=182 => { // New<Primitive>Array (len)
                let (r, _) = self.host_invoke(self.host_jni(index)?, &[env, a[0]], &[]);
                ret = r;
            }
            183..=190 => { // Get<Primitive>ArrayRegion: copy host scratch to guest buf
                let elem = [1usize, 1, 2, 2, 4, 8, 4, 8][(index - 183) as usize];
                let len = a[2] as usize;
                let scratch = vec![0u8; len * elem];
                let (r, _) = self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1], a[2], scratch.as_ptr() as u64], &[]);
                if a[3] != 0 && !scratch.is_empty() {
                    let _ = self.memory.write_bytes(a[3], &scratch);
                }
                ret = r;
            }
            191..=198 => { // Release<Primitive>ArrayElements
                let (r, _) = self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1], a[2]], &[]);
                ret = r;
            }
            207..=214 => { // Set<Primitive>ArrayRegion: copy guest buf to host scratch
                let elem = [1usize, 1, 2, 2, 4, 8, 4, 8][(index - 207) as usize];
                let len = a[2] as usize;
                let scratch = if a[3] != 0 { self.guest_bytes(a[3], len * elem) } else { vec![0u8; len * elem] };
                let (r, _) = self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1], a[2], scratch.as_ptr() as u64], &[]);
                // Yield cooperative worker after uploading a PCM audio chunk so FMOD
                // doesn't starve the main/render thread while AudioTrack.write is non-blocking.
                if index == 210 && self.current_tid != 1 && self.sched_can_switch() {
                    self.yield_requested = true;
                }
                ret = r;
            }
            199 => { // GetPrimitiveArrayCritical (host scratch would need release pairing; forward scalar buffer via guest copy)
                let elem = 1usize;
                let _ = elem;
                let (r, _) = self.host_invoke(self.host_jni(index)?, &[env, a[0], a[1], a[2], a[3]], &[]);
                ret = r;
            }
            201 => { // GetStringCritical: returns host pointer readable via host_access
                let (r, _) = self.host_invoke(self.host_jni(201)?, &[env, a[0], a[1]], &[]);
                ret = r;
            }
            202 => { // ReleaseStringCritical
                let (r, _) = self.host_invoke(self.host_jni(202)?, &[env, a[0], a[1], a[2]], &[]);
                ret = r;
            }
            203 => { // NewString (UTF-16 guest buffer)
                let len = a[1] as usize;
                let units = if a[0] != 0 { self.guest_bytes(a[0], len * 2) } else { Vec::new() };
                let (r, _) = self.host_invoke(self.host_jni(203)?, &[env, units.as_ptr() as u64, a[1]], &[]);
                ret = r;
            }
            204 => { // GetStringLength
                let (r, _) = self.host_invoke(self.host_jni(204)?, &[env, a[0]], &[]);
                ret = r;
            }
            205 => { // GetStringChars: copy host UTF-16 to a guest allocation
                let (len_r, _) = self.host_invoke(self.host_jni(204)?, &[env, a[0]], &[]);
                let len = len_r as usize;
                let (r, _) = self.host_invoke(self.host_jni(205)?, &[env, a[0], a[1]], &[]);
                if r == 0 {
                    ret = 0;
                } else {
                    let host_ptr = r as *const u16;
                    let slice = unsafe { std::slice::from_raw_parts(host_ptr, len) };
                    let guest = self.alloc_guest((len * 2) as u64 + 2, 2)?;
                    let mut bytes = Vec::with_capacity(len * 2);
                    for &u in slice { bytes.extend_from_slice(&u.to_le_bytes()); }
                    let _ = self.memory.write_bytes(guest, &bytes);
                    self.string_chars_map.insert(guest, r);
                    ret = guest;
                }
            }
            206 => { // ReleaseStringChars
                let host_ptr = self.string_chars_map.remove(&a[1]).unwrap_or(a[1]);
                let (r, _) = self.host_invoke(self.host_jni(206)?, &[env, a[0], host_ptr], &[]);
                ret = r;
            }
            215 => { // RegisterNatives
                #[repr(C)]
                struct JniNativeMethod { name: u64, signature: u64, fn_ptr: u64 }
                let count = a[2] as u64;
                let mut host_methods: Vec<JniNativeMethod> = Vec::new();
                for i in 0..count {
                    let at = a[1] + i * 24;
                    let name_ptr = self.memory.read_u64(at).unwrap_or(0);
                    let sig_ptr = self.memory.read_u64(at + 8).unwrap_or(0);
                    let fn_ptr = self.memory.read_u64(at + 16).unwrap_or(0);
                    let name = self.read_guest_cstr(name_ptr, 1024);
                    let sig = self.read_guest_cstr(sig_ptr, 1024);
                    match name.as_str() {
                        "onNativeTouch" => {
                            self.sdl_touch_fn = fn_ptr;
                            self.sdl_class_obj = a[0];
                            eprintln!("[input] registered SDL onNativeTouch fn=0x{fn_ptr:x} sig={sig}");
                        }
                        "onNativeMouse" => {
                            self.sdl_mouse_fn = fn_ptr;
                            self.sdl_class_obj = a[0];
                            eprintln!("[input] registered SDL onNativeMouse fn=0x{fn_ptr:x} sig={sig}");
                        }
                        "onNativeKeyDown" => {
                            self.sdl_keydown_fn = fn_ptr;
                            self.sdl_class_obj = a[0];
                        }
                        "onNativeKeyUp" => {
                            self.sdl_keyup_fn = fn_ptr;
                            self.sdl_class_obj = a[0];
                        }
                        _ => {}
                    }
                    let hn = self.keep_cstring(&name) as usize as *const std::ffi::c_char;
                    let hs = self.keep_cstring(&sig) as usize as *const std::ffi::c_char;
                    let shorty = descriptor_to_shorty(&sig);
                    let effective = format!("{}LL{}", &shorty[..1], &shorty[1..]);
                    let tramp = unsafe {
                        crate::make_guest_trampoline(usize::MAX, fn_ptr, &effective)
                    };
                    host_methods.push(JniNativeMethod {
                        name: hn as u64,
                        signature: hs as u64,
                        fn_ptr: tramp as usize as u64,
                    });
                }
                let (r, _) = self.host_invoke(
                    self.host_jni(215)?,
                    &[env, a[0], host_methods.as_ptr() as u64, count],
                    &[],
                );
                ret = r;
            }
            219 => { // GetJavaVM
                let ptr = a[0];
                let vm = self.java_vm;
                let _ = self.memory.write_u64(ptr, vm);
                ret = 0;
            }
            28 | 29 | 30 => { // NewObject / NewObjectV / NewObjectA
                let clazz = a[0];
                let method = a[1];
                let n = self.method_arg_count(method);
                let vals: Vec<u8> = if index == 30 {
                    if a[2] != 0 { self.memory.read_slice(a[2], n * 8).unwrap_or_else(|_| vec![0; n * 8]) } else { vec![0; n * 8] }
                } else if index == 29 {
                    let mut va = VaCursor::read(&self.memory, a[2]);
                    self.collect_va_args(method, &mut va)
                } else {
                    self.collect_register_args(cpu, method, 3)
                };
                let (r, _) = self.host_invoke(self.host_jni(30)?, &[env, clazz, method, vals.as_ptr() as u64], &[]);
                ret = r;
            }
            34..=63 | 64..=93 | 114..=143 => {
                let (base, is_nonvirtual, is_static) = if index <= 63 {
                    (34u32, false, false)
                } else if index <= 93 {
                    (64u32, true, false)
                } else {
                    (114u32, false, true)
                };
                let kind = (index - base) / 3;
                let form = (index - base) % 3;
                let host_index = base + kind * 3 + 2; // always call the A variant
                let method = if is_nonvirtual { a[2] } else { a[1] };
                let n = self.method_arg_count(method);
                let vals: Vec<u8> = match form {
                    2 => {
                        let ptr = if is_nonvirtual { a[3] } else { a[2] };
                        if ptr != 0 { self.memory.read_slice(ptr, n * 8).unwrap_or_else(|_| vec![0; n * 8]) } else { vec![0; n * 8] }
                    }
                    0 => {
                        let start = if is_nonvirtual { 4 } else { 3 };
                        self.collect_register_args(cpu, method, start)
                    }
                    _ => {
                        let ptr = if is_nonvirtual { a[3] } else { a[2] };
                        let mut va = VaCursor::read(&self.memory, ptr);
                        self.collect_va_args(method, &mut va)
                    }
                };
                let host_fn = self.host_jni(host_index)?;
                let (r, fp) = if is_nonvirtual {
                    self.host_invoke(host_fn, &[env, a[0], a[1], a[2], vals.as_ptr() as u64], &[])
                } else if is_static {
                    self.host_invoke(host_fn, &[env, a[0], a[1], vals.as_ptr() as u64], &[])
                } else {
                    self.host_invoke(host_fn, &[env, a[0], a[1], vals.as_ptr() as u64], &[])
                };
                if kind == 7 || kind == 8 {
                    cpu.set_v_q(0, fp);
                } else if kind == 9 {
                    ret = 0;
                } else {
                    ret = r;
                }
            }
            _ => {
                self.warn_once(format!("unimplemented JNIEnv slot {index}"));
                ret = 0;
            }
        }
        cpu.set_x(0, ret);
        Ok(())
    }

    fn collect_register_args(&self, cpu: &Cpu, method: u64, start_gpr: usize) -> Vec<u8> {
        let sig = self.method_sigs.get(&method).cloned().unwrap_or_default();
        let (_, args) = parse_signature(&sig);
        let mut out = vec![0u8; args.len() * 8];
        let mut gpr = start_gpr;
        let mut fp = 0usize;
        let mut stack = cpu.sp;
        for (i, ty) in args.iter().enumerate() {
            let value = match ty {
                ArgType::Float | ArgType::Double => {
                    if fp < 32 {
                        let v = cpu.get_v_q(fp as u32) as u64;
                        fp += 1;
                        v
                    } else {
                        let v = self.memory.read_u64(stack).unwrap_or(0);
                        stack += 8;
                        v
                    }
                }
                _ => {
                    if gpr < 8 {
                        let v = cpu.x(gpr as u32);
                        gpr += 1;
                        v
                    } else {
                        let v = self.memory.read_u64(stack).unwrap_or(0);
                        stack += 8;
                        v
                    }
                }
            };
            out[i * 8..i * 8 + 8].copy_from_slice(&value.to_le_bytes());
        }
        out
    }

    fn collect_va_args(&self, method: u64, va: &mut VaCursor) -> Vec<u8> {
        let sig = self.method_sigs.get(&method).cloned().unwrap_or_default();
        let (_, args) = parse_signature(&sig);
        let mut out = vec![0u8; args.len() * 8];
        for (i, ty) in args.iter().enumerate() {
            let value = match ty {
                ArgType::Float | ArgType::Double => va.next_fp(&self.memory),
                _ => va.next_gpr(&self.memory),
            };
            out[i * 8..i * 8 + 8].copy_from_slice(&value.to_le_bytes());
        }
        out
    }

    fn host_jni(&self, index: u32) -> Result<u64, String> {
        self.jni_funcs
            .iter()
            .find_map(|(ptr, i)| (*i == index).then_some(*ptr))
            .ok_or_else(|| format!("JNIEnv slot {index} not cached"))
    }

    fn method_arg_count(&self, method: u64) -> usize {
        let Some(sig) = self.method_sigs.get(&method) else { return 0; };
        let (_, args) = parse_signature(sig);
        args.len()
    }

    fn call_host(&mut self, cpu: &mut Cpu, target: u64) -> Result<(), String> {
        if target == SENTINEL {
            return Ok(());
        }
        if self.java_vm != 0 {
            let table = self.memory.read_u64(self.java_vm).unwrap_or(0);
            if table != 0 {
                let mut slot = None;
                for j in 0..8u64 {
                    if self.memory.read_u64(table + j * 8).unwrap_or(0) == target {
                        slot = Some(j);
                        break;
                    }
                }
                match slot {
                    Some(4) | Some(6) | Some(7) => {
                        // GetEnv / AttachCurrentThread / AttachCurrentThreadAsDaemon:
                        // the host writes the JNIEnv* through penv; use a real host
                        // scratch slot and copy the pointer into guest memory.
                        let mut env_out: u64 = 0;
                        let (r, _) = self.host_invoke(
                            target,
                            &[cpu.x(0), (&mut env_out as *mut u64) as u64, cpu.x(2)],
                            &[],
                        );
                        if r == 0 && env_out != 0 {
                            let _ = self.memory.write_u64(cpu.x(1), env_out);
                            self.jni_env = env_out;
                            self.cache_jni(env_out);
                        }
                        cpu.set_x(0, r);
                        return Ok(());
                    }
                    Some(3) | Some(5) => {
                        cpu.set_x(0, 0);
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
        if self.jni_env != 0 && self.jni_funcs.is_empty() {
            self.cache_jni(self.jni_env);
        }
        if let Some(&index) = self.jni_funcs.get(&target) {
            return self.call_jni(index, cpu);
        }
        if self.jni_env != 0 && !self.jni_funcs.contains_key(&target) {
            let old_len = self.jni_funcs.len();
            self.cache_jni(self.jni_env);
            if self.jni_funcs.len() > old_len {
                if let Some(&index) = self.jni_funcs.get(&target) {
                    return self.call_jni(index, cpu);
                }
            }
        }
        // Generic fallback: forward the six integer and eight vector arguments.
        eprintln!("[pengudroid-arm64] generic host call target=0x{target:x}");
        let ints = [cpu.x(0), cpu.x(1), cpu.x(2), cpu.x(3), cpu.x(4), cpu.x(5)];
        let fps = [0u32, 1, 2, 3, 4, 5, 6, 7].map(|n| cpu.get_v_q(n));
        let (r, fp) = self.host_invoke(target, &ints, &fps);
        cpu.set_x(0, r);
        cpu.set_v_q(0, fp);
        Ok(())
    }

    pub fn dispatch_trampoline(&mut self, id: u64, regs: &mut HostRegs) {
        let Some(target) = trampolines()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
        else {
            return;
        };
        let (ret, args) = parse_signature(&target.shorty);
        let is_onload = target.shorty.starts_with("(Ljava/lang/Object;Ljava/lang/Object;)");
        let mut cpu = Cpu::new();
        let mut gi = 0usize;
        let mut fi = 0usize;
        for arg in args {
            match arg {
                ArgType::Float => {
                    let bits = unsafe { regs.fp_arg_bits(fi) } as u32;
                    cpu.set_v_s(fi as u32, bits);
                    fi += 1;
                }
                ArgType::Double => {
                    let bits = unsafe { regs.fp_arg_bits(fi) };
                    cpu.set_v_d(fi as u32, bits);
                    fi += 1;
                }
                ArgType::Void => {}
                _ => {
                    let value = unsafe { regs.int_arg(gi) };
                    if gi < 8 {
                        cpu.set_x(gi as u32, value);
                    }
                    if gi == 0 && !is_onload && value >= pengudroid_arm64::memory::HOST_ACCESS_MIN {
                        self.jni_env = value;
                    }
                    gi += 1;
                }
            }
        }
        if is_onload && regs.rdi >= pengudroid_arm64::memory::HOST_ACCESS_MIN {
            self.java_vm = regs.rdi;
        }
        let pc = target.pc;
        eprintln!("[pengudroid-arm64] start id={id} pc=0x{pc:x} thread={:?}", std::thread::current().name());
        // Trampoline targets include the SDL main thread, which legitimately
        // runs for the lifetime of the process; do not impose a step budget
        // that would kill it mid-work (e.g. while decompressing APF assets).
        let result = self.run_function_from(cpu, pc, usize::MAX);
        eprintln!("[pengudroid-arm64] end id={id} result={:?}", result.as_ref().map(|(x,_)| *x).map_err(|e| e.clone()));
        match result {
            Ok((x0, v0)) => match ret {
                ArgType::Float | ArgType::Double => {
                    regs.ret_xmm0 = v0;
                    regs.ret_rax = 0;
                }
                ArgType::Void => {
                    regs.ret_rax = 0;
                    regs.ret_xmm0 = 0;
                }
                _ => {
                    regs.ret_rax = x0;
                    regs.ret_xmm0 = 0;
                }
            },
            Err(e) => {
                eprintln!("[pengudroid-arm64] guest execution failed: {e}");
                regs.ret_rax = 0;
                regs.ret_xmm0 = 0;
                crate::set_error(e);
            }
        }
    }

    fn run_function_from(&mut self, mut cpu: Cpu, pc: u64, max_steps: usize) -> Result<(u64, u128), String> {
        cpu.pc = pc;
        self.run_function(cpu, max_steps)
    }

    fn read_guest_cstr(&self, addr: u64, max: usize) -> String {
        let mut out = Vec::new();
        for i in 0..max as u64 {
            match self.memory.read_u8(addr.wrapping_add(i)) {
                Ok(0) | Err(_) => break,
                Ok(b) => out.push(b),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn format_with(&self, fmt: &str, mut next: impl FnMut(bool) -> u64) -> String {
        let bytes = fmt.as_bytes();
        let mut out = String::new();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'%' {
                out.push(bytes[i] as char);
                i += 1;
                continue;
            }
            i += 1;
            if i >= bytes.len() { break; }
            if bytes[i] == b'%' { out.push('%'); i += 1; continue; }
            let mut long = 0;
            let mut width: usize = 0;
            let mut zero_pad = false;
            while i < bytes.len() && matches!(bytes[i], b'-' | b'+' | b' ' | b'#' | b'0') {
                if bytes[i] == b'0' { zero_pad = true; }
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'*' {
                width = next(false) as i32 as usize;
                i += 1;
            }
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                width = width * 10 + (bytes[i] - b'0') as usize;
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                if i < bytes.len() && bytes[i] == b'*' { let _ = next(false); i += 1; }
                while i < bytes.len() && bytes[i].is_ascii_digit() { i += 1; }
            }
            while i < bytes.len() && matches!(bytes[i], b'l' | b'h' | b'z' | b'j' | b't') {
                if bytes[i] == b'l' { long += 1; }
                i += 1;
            }
            if i >= bytes.len() { break; }
            let conv = bytes[i];
            i += 1;
            let piece = match conv {
                b's' => { let ptr = next(false); self.read_guest_cstr(ptr, 4096) }
                b'c' => char::from_u32((next(false) & 0xff) as u32).unwrap_or('?').to_string(),
                b'd' | b'i' => {
                    let raw = next(false);
                    if long >= 1 { (raw as i64).to_string() } else { (raw as i32).to_string() }
                }
                b'u' => {
                    let raw = next(false);
                    if long >= 1 { raw.to_string() } else { (raw as u32).to_string() }
                }
                b'x' | b'X' | b'p' => {
                    let raw = next(false);
                    let text = if conv == b'X' { format!("{raw:X}") } else { format!("{raw:x}") };
                    if conv == b'p' { format!("0x{text}") } else { text }
                }
                b'f' | b'F' | b'g' | b'G' | b'e' | b'E' => {
                    format!("{}", f64::from_bits(next(true)))
                }
                _ => String::new(),
            };
            if zero_pad && piece.len() < width {
                out.push_str(&"0".repeat(width - piece.len()));
            }
            out.push_str(&piece);
        }
        out
    }

    fn scan_with<F>(&mut self, input: &str, fmt: &str, mut next_ptr: F) -> i32
    where
        F: FnMut(&GuestMemory) -> u64,
    {
        let inp = input.as_bytes();
        let fb = fmt.as_bytes();
        let mut ip = 0usize;
        let mut fi = 0usize;
        let mut assigned = 0i32;
        let mut any_conv = false;
        while fi < fb.len() {
            if fb[fi].is_ascii_whitespace() {
                while fi < fb.len() && fb[fi].is_ascii_whitespace() { fi += 1; }
                while ip < inp.len() && inp[ip].is_ascii_whitespace() { ip += 1; }
                continue;
            }
            if fb[fi] != b'%' {
                if ip < inp.len() && inp[ip] == fb[fi] {
                    ip += 1; fi += 1; continue;
                }
                break;
            }
            fi += 1;
            if fi >= fb.len() { break; }
            if fb[fi] == b'%' {
                if ip < inp.len() && inp[ip] == b'%' { ip += 1; fi += 1; continue; }
                break;
            }
            any_conv = true;
            let mut suppress = false;
            if fi < fb.len() && fb[fi] == b'*' { suppress = true; fi += 1; }
            let mut width = usize::MAX;
            if fi < fb.len() && fb[fi].is_ascii_digit() {
                let mut w = 0usize;
                while fi < fb.len() && fb[fi].is_ascii_digit() {
                    w = w * 10 + (fb[fi] - b'0') as usize;
                    fi += 1;
                }
                width = w.max(1);
            }
            let mut long = 0u32;
            while fi < fb.len() {
                match fb[fi] {
                    b'h' => { long = if long == 1 { 2 } else { 1 }; fi += 1; }
                    b'l' => { long = if long >= 3 { 4 } else { 3 }; fi += 1; }
                    b'z' | b'j' | b't' | b'L' => { long = 3; fi += 1; }
                    _ => break,
                }
            }
            if fi >= fb.len() { break; }
            let conv = fb[fi];
            fi += 1;
            if conv != b'c' && conv != b'[' && conv != b'n' {
                while ip < inp.len() && inp[ip].is_ascii_whitespace() { ip += 1; }
            }
            match conv {
                b'd' | b'i' | b'u' | b'x' | b'X' | b'o' | b'p' => {
                    let base = match conv {
                        b'o' => 8,
                        b'x' | b'X' | b'p' => 16,
                        b'i' => 0,
                        _ => 10,
                    };
                    let start = ip;
                    let max_end = if width == usize::MAX { inp.len() } else { (start + width).min(inp.len()) };
                    let mut p = start;
                    let mut neg = false;
                    if p < max_end && (inp[p] == b'+' || inp[p] == b'-') {
                        neg = inp[p] == b'-';
                        p += 1;
                    }
                    let mut b = base;
                    if b == 0 {
                        if p + 1 < max_end && inp[p] == b'0' && (inp[p+1] == b'x' || inp[p+1] == b'X') {
                            b = 16; p += 2;
                        } else if p < max_end && inp[p] == b'0' {
                            b = 8;
                        } else { b = 10; }
                    } else if b == 16 && p + 1 < max_end && inp[p] == b'0' && (inp[p+1] == b'x' || inp[p+1] == b'X') {
                        p += 2;
                    }
                    let digits_start = p;
                    while p < max_end {
                        let c = inp[p];
                        let d = if c.is_ascii_digit() { Some((c - b'0') as u32) }
                            else if c.is_ascii_hexdigit() { Some((c.to_ascii_lowercase() - b'a' + 10) as u32) }
                            else { None };
                        match d { Some(v) if v < b => p += 1, _ => break }
                    }
                    if p == digits_start { ip = start; break; }
                    let mut val: u128 = 0;
                    for &c in &inp[digits_start..p] {
                        let d = if c.is_ascii_digit() { (c - b'0') as u32 }
                            else { (c.to_ascii_lowercase() - b'a' + 10) as u32 };
                        val = val.saturating_mul(b as u128).saturating_add(d as u128);
                    }
                    let signed_val: i128 = if neg { -(val as i128) } else { val as i128 };
                    ip = p;
                    if !suppress {
                        let ptr = next_ptr(&self.memory);
                        let (len_bytes, store_val) = match long {
                            0 => (4u32, if conv == b'u' || conv == b'x' || conv == b'X' || conv == b'o' || conv == b'p' {
                                    signed_val as u32 as u64
                                } else {
                                    (signed_val as i32 as u32) as u64
                                }),
                            1 => (2u32, signed_val as u16 as u64),
                            2 => (1u32, signed_val as u8 as u64),
                            _ => (8u32, if conv == b'u' || conv == b'x' || conv == b'X' || conv == b'o' || conv == b'p' {
                                    signed_val as u64
                                } else {
                                    signed_val as i64 as u64
                                }),
                        };
                        match len_bytes {
                            1 => { let _ = self.memory.write_u8(ptr, store_val as u8); }
                            2 => { let _ = self.memory.write_u16(ptr, store_val as u16); }
                            4 => { let _ = self.memory.write_u32(ptr, store_val as u32); }
                            _ => { let _ = self.memory.write_u64(ptr, store_val); }
                        }
                        assigned += 1;
                    }
                }
                b'f' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
                    let start = ip;
                    let max_end = if width == usize::MAX { inp.len() } else { (start + width).min(inp.len()) };
                    let mut p = start;
                    if p < max_end && (inp[p] == b'+' || inp[p] == b'-') { p += 1; }
                    while p < max_end {
                        let c = inp[p];
                        if c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-') { p += 1; } else { break; }
                    }
                    let text = String::from_utf8_lossy(&inp[start..p]).into_owned();
                    let Ok(v) = text.parse::<f64>() else { break; };
                    ip = p;
                    if !suppress {
                        let ptr = next_ptr(&self.memory);
                        if long >= 3 {
                            let _ = self.memory.write_u64(ptr, v.to_bits());
                        } else {
                            let _ = self.memory.write_u32(ptr, (v as f32).to_bits());
                        }
                        assigned += 1;
                    }
                }
                b's' => {
                    let start = ip;
                    let max_end = if width == usize::MAX { inp.len() } else { (start + width).min(inp.len()) };
                    let mut p = start;
                    while p < max_end && !inp[p].is_ascii_whitespace() { p += 1; }
                    if p == start { break; }
                    ip = p;
                    if !suppress {
                        let ptr = next_ptr(&self.memory);
                        let _ = self.memory.write_bytes(ptr, &inp[start..p]);
                        let _ = self.memory.write_u8(ptr + (p - start) as u64, 0);
                        assigned += 1;
                    }
                }
                b'c' => {
                    let count = if width == usize::MAX { 1 } else { width };
                    if ip + count > inp.len() { break; }
                    if !suppress {
                        let ptr = next_ptr(&self.memory);
                        let _ = self.memory.write_bytes(ptr, &inp[ip..ip + count]);
                        assigned += 1;
                    }
                    ip += count;
                }
                b'n' => {
                    if !suppress {
                        let ptr = next_ptr(&self.memory);
                        let _ = self.memory.write_u32(ptr, ip as u32);
                    }
                }
                _ => break,
            }
        }
        if assigned == 0 && any_conv && ip >= inp.len() { -1 } else { assigned }
    }

    fn warn_once(&mut self, message: String) {
        if self.warned.insert(message.clone()) {
            eprintln!("[pengudroid-arm64] {message}");
        }
    }

    fn handle_syscall(&mut self, cpu: &mut Cpu, number: u64, args: [u64; 6]) {
        let ret: i64 = match number {
            64 => {
                // write
                let count = args[2] as usize;
                let bytes = self.memory.read_slice(args[1], count).unwrap_or_default();
                let text = String::from_utf8_lossy(&bytes);
                if args[0] == 1 || args[0] == 2 {
                    eprintln!("[arm64-guest] {}", text.trim_end_matches('\n'));
                }
                count as i64
            }
            63 => {
                // read from guest fd table
                let fd = args[0] as i32;
                let count = args[2] as usize;
                if let Some(file) = self.files.get_mut(&fd) {
                    use std::io::Read;
                    let mut buf = vec![0u8; count];
                    match file.read(&mut buf) {
                        Ok(n) => {
                            let _ = self.memory.write_bytes(args[1], &buf[..n]);
                            n as i64
                        }
                        Err(_) => -5,
                    }
                } else {
                    -9
                }
            }
            56 => {
                // openat
                let path = self.read_guest_cstr(args[1], 4096);
                match std::fs::File::open(&path) {
                    Ok(file) => {
                        let fd = self.next_fd;
                        self.next_fd += 1;
                        self.files.insert(fd, file);
                        fd as i64
                    }
                    Err(e) => -(e.raw_os_error().unwrap_or(2) as i64),
                }
            }
            57 => {
                self.files.remove(&(args[0] as i32));
                0
            }
            62 => {
                use std::io::{Seek, SeekFrom};
                let fd = args[0] as i32;
                if let Some(file) = self.files.get_mut(&fd) {
                    let whence = args[2] as i32;
                    let offset = args[1] as i64;
                    let pos = match whence {
                        0 => file.seek(SeekFrom::Start(offset as u64)),
                        1 => file.seek(SeekFrom::Current(offset)),
                        2 => file.seek(SeekFrom::End(offset)),
                        _ => return cpu.set_syscall_return(-22),
                    };
                    match pos {
                        Ok(p) => p as i64,
                        Err(_) => -5,
                    }
                } else {
                    -9
                }
            }
            172 => std::process::id() as i64,
            178 => std::process::id() as i64,
            113 => {
                // clock_gettime
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                let sec = if args[0] == 1 { now.as_secs() } else { now.as_secs() } as u64;
                let nsec = now.subsec_nanos() as u64;
                let _ = self.memory.write_u64(args[1], sec);
                let _ = self.memory.write_u64(args[1] + 8, nsec);
                0
            }
            169 => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                let _ = self.memory.write_u64(args[0], now.as_secs());
                let _ = self.memory.write_u64(args[0] + 8, now.subsec_micros() as u64);
                0
            }
            222 => {
                // mmap: anonymous guest allocation
                let len = args[1];
                if let Ok(addr) = self.alloc_guest(len, 4096) {
                    addr as i64
                } else {
                    -12
                }
            }
            59 => {
                // pipe2(fds, flags)
                let mut host_fds = [-1i32; 2];
                let r = unsafe { libc::pipe(host_fds.as_mut_ptr()) };
                if r == 0 {
                    use std::os::unix::io::FromRawFd;
                    let mut guest_fds = [0i32; 2];
                    for k in 0..2 {
                        let f = unsafe { std::fs::File::from_raw_fd(host_fds[k]) };
                        let gfd = self.next_fd;
                        self.next_fd += 1;
                        self.files.insert(gfd, f);
                        guest_fds[k] = gfd;
                    }
                    let _ = self.memory.write_u32(args[0], guest_fds[0] as u32);
                    let _ = self.memory.write_u32(args[0] + 4, guest_fds[1] as u32);
                    0
                } else {
                    -9
                }
            }
            7 => self.guest_poll(args[0], args[1] as usize, args[2] as i32),
            73 => {
                let ts = args[2];
                let timeout_ms = if ts != 0 {
                    let sec = self.memory.read_u64(ts).unwrap_or(0) as i64;
                    let nsec = self.memory.read_u64(ts + 8).unwrap_or(0) as i64;
                    (sec * 1000 + nsec / 1_000_000) as i32
                } else { -1 };
                self.guest_poll(args[0], args[1] as usize, timeout_ms)
            }
            72 => {
                let ts = args[4];
                let timeout_ms = if ts != 0 {
                    let sec = self.memory.read_u64(ts).unwrap_or(0) as i64;
                    let nsec = self.memory.read_u64(ts + 8).unwrap_or(0) as i64;
                    (sec * 1000 + nsec / 1_000_000) as i32
                } else { -1 };
                self.guest_select(args[0] as i32, args[1], args[2], args[3], timeout_ms)
            }
            78 => {
                let tv = args[4];
                let timeout_ms = if tv != 0 {
                    let sec = self.memory.read_u64(tv).unwrap_or(0) as i64;
                    let usec = self.memory.read_u64(tv + 8).unwrap_or(0) as i64;
                    (sec * 1000 + usec / 1000) as i32
                } else { -1 };
                self.guest_select(args[0] as i32, args[1], args[2], args[3], timeout_ms)
            }
            220 => {
                // clone(fn=args0, stack=args1, flags=args2, arg=args3) from a
                // musl-style guest libc wrapper invoked via svc.
                match self.create_guest_thread(args[0], args[3], Some(args[1])) {
                    Ok((tid, _)) => tid as i64,
                    Err(_) => -11,
                }
            }
            101 => {
                // nanosleep(req, rem)
                let sec = self.memory.read_u64(args[0]).unwrap_or(0) as i64;
                let nsec = self.memory.read_u64(args[0] + 8).unwrap_or(0) as i64;
                let dur = std::time::Duration::new(sec.max(0) as u64, nsec.clamp(0, 999_999_999) as u32);
                std::thread::sleep(dur.min(std::time::Duration::from_secs(3600)));
                if args[1] != 0 {
                    let _ = self.memory.write_u64(args[1], 0);
                    let _ = self.memory.write_u64(args[1] + 8, 0);
                }
                0
            }
            215 | 226 | 96 | 99 | 135 | 134 | 123 | 124 | 261 => 0,
            98 => {
                // futex(uaddr, op, val, timeout, uaddr2, val3)
                let addr = args[0];
                let op = (args[1] as u32) & 0x7f;
                let val = args[2] as u32;
                match op {
                    0 | 9 => {
                        // FUTEX_WAIT / FUTEX_WAIT_BITSET
                        if self.futex_table.get(&addr).copied().unwrap_or(0) > 0 {
                            if let Some(c) = self.futex_table.get_mut(&addr) { *c -= 1; }
                            0
                        } else {
                            let cur = self.memory.read_u32(addr).unwrap_or(0);
                            if cur != val {
                                let _ = self.memory.write_u32(self.errno_addr, 11); // EAGAIN
                                -11
                            } else {
                                self.set_blocked_current(BlockedState::Futex(addr));
                                0
                            }
                        }
                    }
                    1 | 10 => {
                        // FUTEX_WAKE / FUTEX_WAKE_BITSET
                        let waiters = self.guest_threads.values()
                            .filter(|t| matches!(t.blocked, BlockedState::Futex(a) if a == addr))
                            .count() as u64
                            + if matches!(self.main_blocked, BlockedState::Futex(a) if a == addr) { 1 } else { 0 };
                        let wake_n = (val as u64).min(waiters);
                        if wake_n > 0 {
                            *self.futex_table.entry(addr).or_insert(0) += wake_n;
                        }
                        wake_n as i64
                    }
                    2 | 3 | 4 => {
                        // REQUEUE / CMP_REQUEUE / WAKE_REQUEUE_PI: approximate as wake on uaddr2.
                        let addr2 = args[3];
                        if addr2 != 0 {
                            let waiters = self.guest_threads.values()
                                .filter(|t| matches!(t.blocked, BlockedState::Futex(a) if a == addr))
                                .count() as u64
                                + if matches!(self.main_blocked, BlockedState::Futex(a) if a == addr) { 1 } else { 0 };
                            let wake_n = (val as u64).min(waiters);
                            if wake_n > 0 {
                                *self.futex_table.entry(addr2).or_insert(0) += wake_n;
                            }
                            wake_n as i64
                        } else { 0 }
                    }
                    6 | 7 => 0, // LOCK_PI / UNLOCK_PI: treat as acquired/released
                    _ => {
                        self.warn_once(format!("guest futex op={op} unimplemented"));
                        -38
                    }
                }
            }
            278 => {
                // getrandom
                let len = (args[1] as usize).min(1 << 20);
                let mut bytes = vec![0u8; len];
                let r = unsafe { libc::getrandom(bytes.as_mut_ptr() as *mut libc::c_void, len, args[2] as u32) };
                if r >= 0 {
                    let _ = self.memory.write_bytes(args[0], &bytes[..r as usize]);
                    r as i64
                } else {
                    -1
                }
            }
            160 => {
                // uname
                let mut buf = [0u8; 390];
                for (i, field) in ["Linux", "PenguDroid", "5.0", "#1", "aarch64", "(none)"].iter().enumerate() {
                    let start = i * 65;
                    let bytes = field.as_bytes();
                    let n = bytes.len().min(64);
                    buf[start..start + n].copy_from_slice(&bytes[..n]);
                }
                let _ = self.memory.write_bytes(args[0], &buf);
                0
            }
            93 | 94 => {
                self.warn_once(format!("guest requested exit({})", args[0]));
                cpu.pc = SENTINEL;
                0
            }
            other => {
                self.warn_once(format!("unimplemented ARM64 syscall {other}"));
                -38
            }
        };
        cpu.set_syscall_return(ret);
    }

    #[allow(dead_code)]
    fn mem_read_u64(&self, addr: u64) -> u64 {
        self.memory.read_u64(addr).unwrap_or(0)
    }



    fn apk_candidates(&self) -> Vec<std::path::PathBuf> {
        let mut out: Vec<std::path::PathBuf> = Vec::new();
        let push = |p: std::path::PathBuf, out: &mut Vec<std::path::PathBuf>| {
            if p.is_file() && !out.contains(&p) { out.push(p); }
        };
        if let Ok(apk) = std::env::var("PENGUDROID_APK") {
            let p = std::path::PathBuf::from(&apk);
            if p.extension().map(|e| e == "apk").unwrap_or(false) { push(p, &mut out); }
        }
        if let Ok(splits) = std::env::var("PENGUDROID_SPLIT_APKS") {
            for part in splits.split(':') {
                if !part.is_empty() { push(std::path::PathBuf::from(part), &mut out); }
            }
        }
        if let Ok(prefix) = std::env::var("PENGUDROID_PREFIX") {
            let bundle = std::path::PathBuf::from(&prefix).join("bundle");
            if let Ok(rd) = std::fs::read_dir(&bundle) {
                let mut paths: Vec<std::path::PathBuf> = rd.flatten().map(|e| e.path())
                    .filter(|p| p.extension().map(|x| x == "apk").unwrap_or(false)).collect();
                paths.sort();
                for p in paths { push(p, &mut out); }
            }
        }
        out
    }

    fn find_asset(&mut self, filename: &str) -> Option<AssetBacking> {
        let f = filename.trim_start_matches('/');
        let f = f.strip_prefix("./").unwrap_or(f);
        let candidates = [format!("assets/{f}"), f.to_string()];
        let candidates_apk = self.apk_candidates();
        if std::env::var_os("PENGUDROID_ARM64_TRACE_IMPORTS").is_some() {
            eprintln!("[pengudroid-arm64] find_asset {:?} in {} apks", filename, candidates_apk.len());
        }
        for apk in candidates_apk {
            let entries = match self.zip_cache.get(&apk) {
                Some(v) => v.clone(),
                None => {
                    match zip_read_central_dir(&apk) {
                        Some(v) => {
                            self.zip_cache.insert(apk.clone(), v.clone());
                            v
                        }
                        None => {
                            if std::env::var_os("PENGUDROID_ARM64_TRACE_IMPORTS").is_some() {
                                eprintln!("[pengudroid-arm64] zip central dir parse failed: {}", apk.display());
                            }
                            continue;
                        }
                    }
                }
            };
            for cand in &candidates {
                if let Some(entry) = entries.iter().find(|e| &e.name == cand) {
                    if std::env::var_os("PENGUDROID_ARM64_TRACE_IMPORTS").is_some() {
                        eprintln!("[pengudroid-arm64] AAsset open hit: {filename}");
                    }
                    return zip_open_entry(&apk, entry);
                }
            }
        }
        if std::env::var_os("PENGUDROID_ARM64_TRACE_IMPORTS").is_some() {
            eprintln!("[pengudroid-arm64] AAsset open miss: {filename}");
        }
        None
    }

    fn open_guest_path(&mut self, path: &str, flags: i64) -> i64 {
        let access = flags & 0x3;
        let want_write = access != 0 || (flags & 0x40) != 0;
        let cand = self.resolve_guest_path(path, want_write);
        if want_write {
            if let Some(parent) = cand.parent() { let _ = std::fs::create_dir_all(parent); }
        }
        let mut oo = std::fs::OpenOptions::new();
        match access {
            1 => { oo.write(true); }
            2 => { oo.read(true).write(true); }
            _ => { oo.read(true); }
        }
        if (flags & 0x40) != 0 { oo.create(true); }
        if (flags & 0x200) != 0 { oo.truncate(true); }
        if (flags & 0x400) != 0 { oo.append(true); }
        match oo.open(&cand) {
            Ok(file) => {
                let fd = self.next_fd;
                self.next_fd += 1;
                self.files.insert(fd, file);
                self.file_eof.remove(&fd);
                fd as i64
            }
            Err(_) => {
                let _ = self.memory.write_u32(self.errno_addr, 2);
                -1
            }
        }
    }

    fn resolve_guest_path(&self, path: &str, for_write: bool) -> std::path::PathBuf {
        let p = std::path::PathBuf::from(path);
        let prefix = std::env::var("PENGUDROID_PREFIX").ok().map(std::path::PathBuf::from);
        let files_root = prefix.as_ref().map(|x| x.join("files"));
        if p.is_absolute() {
            if path.ends_with("/ssl/cert.pem") || path == "/etc/ssl/certs/ca-certificates.crt" {
                let host_ca = std::path::PathBuf::from("/etc/ssl/certs/ca-certificates.crt");
                if host_ca.exists() {
                    return host_ca;
                }
            }
            if path.ends_with("/ssl/certs") || path.starts_with("/system/etc/security/cacerts") {
                let host_dir = std::path::PathBuf::from("/etc/ssl/certs");
                if host_dir.exists() {
                    return host_dir;
                }
            }
            if p.exists() {
                return p;
            }
            if let Some(idx) = path.find("/files/") {
                if let Some(root) = &files_root {
                    let cand = root.join(&path[idx + 7..]);
                    if for_write || cand.exists() {
                        return cand;
                    }
                }
            }
            return p;
        }
        if for_write {
            if let Some(root) = &files_root {
                return root.join(path);
            }
            return p;
        }
        if p.exists() {
            return p;
        }
        if let Some(root) = &files_root {
            let cand = root.join(path);
            if cand.exists() {
                return cand;
            }
            if let Some(pre) = prefix.as_ref() {
                let cand2 = pre.join(path);
                if cand2.exists() {
                    return cand2;
                }
            }
            return cand;
        }
        p
    }

    fn stdio_ptr(&mut self, which: usize) -> Result<u64, String> {
        if self.stdio_ptrs[which] == 0 {
            let a = self.alloc_guest(128, 16)?;
            self.stdio_ptrs[which] = a;
            self.file_ptrs.insert(a, which as i32);
        }
        Ok(self.stdio_ptrs[which])
    }

    fn fill_stat_buf(&mut self, buf: u64, md: &std::fs::Metadata) {
        use std::os::unix::fs::MetadataExt;
        let mut b = vec![0u8; 128];
        let put64 = |b: &mut Vec<u8>, off: usize, v: u64| b[off..off + 8].copy_from_slice(&v.to_le_bytes());
        let put32 = |b: &mut Vec<u8>, off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        put64(&mut b, 0, md.dev());
        put64(&mut b, 8, md.ino());
        put32(&mut b, 16, md.mode());
        put32(&mut b, 20, md.nlink() as u32);
        put32(&mut b, 24, md.uid());
        put32(&mut b, 28, md.gid());
        put64(&mut b, 32, md.rdev());
        put64(&mut b, 48, md.len());
        put32(&mut b, 56, 4096);
        put64(&mut b, 64, md.blocks());
        put64(&mut b, 72, md.atime() as u64);
        put64(&mut b, 80, md.atime_nsec() as u64);
        put64(&mut b, 88, md.mtime() as u64);
        put64(&mut b, 96, md.mtime_nsec() as u64);
        put64(&mut b, 104, md.ctime() as u64);
        put64(&mut b, 112, md.ctime_nsec() as u64);
        self.write_guest_bytes(buf, &b);
    }

    fn strtok_impl(&mut self, str_ptr: u64, delim_ptr: u64, save_ptr: u64) -> u64 {
        let delim = self.read_guest_cstr(delim_ptr, 4096);
        let delim_bytes = delim.as_bytes().to_vec();
        let mut cur: u64 = if str_ptr != 0 {
            str_ptr
        } else if save_ptr != 0 {
            self.memory.read_u64(save_ptr).unwrap_or(0)
        } else {
            self.strtok_ptr
        };
        if cur == 0 {
            return 0;
        }
        loop {
            let byte = self.memory.read_u8(cur).unwrap_or(0);
            if byte == 0 {
                if save_ptr != 0 { let _ = self.memory.write_u64(save_ptr, cur); } else { self.strtok_ptr = cur; }
                return 0;
            }
            if !delim_bytes.contains(&byte) { break; }
            cur += 1;
        }
        let token = cur;
        loop {
            let byte = self.memory.read_u8(cur).unwrap_or(0);
            if byte == 0 {
                if save_ptr != 0 { let _ = self.memory.write_u64(save_ptr, cur); } else { self.strtok_ptr = cur; }
                return token;
            }
            if delim_bytes.contains(&byte) {
                let _ = self.memory.write_u8(cur, 0);
                let next = cur + 1;
                if save_ptr != 0 { let _ = self.memory.write_u64(save_ptr, next); } else { self.strtok_ptr = next; }
                return token;
            }
            cur += 1;
        }
    }



    fn sched_can_switch(&self) -> bool {
        self.scheduling_active && self.nested_depth == 0
    }

    fn other_not_done_exists(&mut self) -> bool {
        let cur = self.current_tid;
        if cur != 1 {
            return true;
        }
        self.guest_threads.values().any(|t| !t.done && t.handle != 0 && {
            // compare by tid via handle encoding: handle = base | tid
            (t.handle & 0xFFFF_FFFF) != cur
        })
    }

    fn set_blocked_current(&mut self, state: BlockedState) {
        if self.current_tid == 1 && std::env::var_os("PENGUDROID_MC_TRACE").is_some() && !matches!(state, BlockedState::SleepUntil(_)) {
            eprintln!("[mc-trace] tid=1 blocked={state:?}");
        }
        if self.current_tid == 1 {
            self.main_blocked = state;
        } else if let Some(t) = self.guest_threads.get_mut(&self.current_tid) {
            t.blocked = state;
        }
        self.yield_requested = true;
    }

    fn guest_mutex_unlock_current(&mut self, m: u64) {
        let cur = self.current_tid;
        let action = match self.mutex_table.get(&m) {
            Some((owner, count)) if *owner == cur => {
                if *count <= 1 { Some(0) } else { Some(1) }
            }
            _ => None,
        };
        match action {
            Some(0) => { self.mutex_table.remove(&m); }
            Some(_) => {
                if let Some((_, count)) = self.mutex_table.get_mut(&m) { *count -= 1; }
            }
            None => {}
        }
    }

    fn blocked_wakeable(&self, _tid: u64, blocked: &BlockedState) -> bool {
        match blocked {
            BlockedState::Runnable => true,
            BlockedState::Join(target, _) => {
                self.guest_threads.get(target).map(|t| t.done).unwrap_or(true)
            }
            BlockedState::Sem(ptr) => self.memory.read_u32(*ptr).unwrap_or(0) > 0,
            BlockedState::Mutex(ptr) => {
                if multicore_enabled() {
                    self.shared_sync.mutex_is_free(*ptr)
                } else {
                    !self.mutex_table.contains_key(ptr)
                }
            }
            BlockedState::Cond(cond, mux) => {
                if multicore_enabled() {
                    self.shared_sync.cond_has_signal(*cond) && self.shared_sync.mutex_is_free(*mux)
                } else {
                    self.cond_table.get(cond).copied().unwrap_or(0) > 0 && !self.mutex_table.contains_key(mux)
                }
            }
            BlockedState::Futex(addr) => self.futex_table.get(addr).copied().unwrap_or(0) > 0,
            BlockedState::SleepUntil(deadline) => std::time::Instant::now() >= *deadline,
        }
    }

    fn switch_to_next(&mut self, cpu: &mut Cpu) -> bool {
        if !self.sched_can_switch() {
            return false;
        }
        let cur = self.current_tid;
        thread_local! {
            static RING: std::cell::RefCell<Vec<u64>> = std::cell::RefCell::new(Vec::with_capacity(16));
        }
        let (candidate, earliest_sleep) = RING.with(|cell| {
            let mut ring = cell.borrow_mut();
            ring.clear();
            ring.push(1);
            ring.extend(self.guest_threads.keys().copied());
            ring[1..].sort_unstable();
            let start = ring.iter().position(|&t| t == cur).map(|i| i + 1).unwrap_or(0);
            let mut candidate: Option<(u64, BlockedState)> = None;
            let mut earliest_sleep: Option<(u64, std::time::Instant)> = None;
            for offset in 0..ring.len() {
                let tid = ring[(start + offset) % ring.len()];
                if tid == cur { continue; }
                if tid == 1 {
                    let st = self.main_blocked.clone();
                    if self.blocked_wakeable(1, &st) {
                        candidate = Some((1, st));
                        break;
                    }
                    if let BlockedState::SleepUntil(d) = st {
                        if earliest_sleep.map(|(_, e)| d < e).unwrap_or(true) {
                            earliest_sleep = Some((1, d));
                        }
                    }
                } else if let Some(t) = self.guest_threads.get(&tid) {
                    if t.done { continue; }
                    if self.blocked_wakeable(tid, &t.blocked) {
                        candidate = Some((tid, t.blocked.clone()));
                        break;
                    }
                    if let BlockedState::SleepUntil(d) = t.blocked {
                        if earliest_sleep.map(|(_, e)| d < e).unwrap_or(true) {
                            earliest_sleep = Some((tid, d));
                        }
                    }
                }
            }
            (candidate, earliest_sleep)
        });
        let mut candidate = candidate;
        if candidate.is_none() {
            if let Some((tid, deadline)) = earliest_sleep {
                let cur_sleeping = if cur == 1 {
                    matches!(self.main_blocked, BlockedState::SleepUntil(_))
                } else {
                    self.guest_threads.get(&cur).map(|t| matches!(t.blocked, BlockedState::SleepUntil(_))).unwrap_or(false)
                };
                if cur_sleeping {
                    let now = std::time::Instant::now();
                    if deadline > now {
                        std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(20)));
                    }
                    candidate = Some((tid, BlockedState::SleepUntil(deadline)));
                }
            }
        }
        let Some((next_tid, wake)) = candidate else { return false; };
        if trace_exit() {
            eprintln!("[exit-trace] switch tid {cur} -> {next_tid} wake={wake:?}");
        }
        // Save current context.
        if cur == 1 {
            if trace_exit() {
                eprintln!("[exit-trace] save main pc=0x{:x} x30=0x{:x}", cpu.pc, cpu.x(30));
            }
            self.main_ctx = Some(cpu.clone());
        } else if let Some(t) = self.guest_threads.get_mut(&cur) {
            t.cpu = cpu.clone();
        }
        // Apply wake side effects.
        match &wake {
            BlockedState::Runnable => {}
            BlockedState::Join(target, retval_ptr) => {
                let rv = self.guest_threads.get(target).map(|t| t.retval).unwrap_or(0);
                if *retval_ptr != 0 {
                    let _ = self.memory.write_u64(*retval_ptr, rv);
                }
                self.guest_threads.remove(target);
            }
            BlockedState::Sem(ptr) => {
                let v = self.memory.read_u32(*ptr).unwrap_or(0);
                let _ = self.memory.write_u32(*ptr, v.saturating_sub(1));
            }
            BlockedState::Mutex(ptr) => {
                if multicore_enabled() {
                    let _ = self.shared_sync.mutex_trylock(*ptr, next_tid);
                } else {
                    self.mutex_table.insert(*ptr, (next_tid, 1));
                }
            }
            BlockedState::Cond(cond, mux) => {
                if multicore_enabled() {
                    self.shared_sync.cond_take_signal(*cond);
                    let _ = self.shared_sync.mutex_trylock(*mux, next_tid);
                } else {
                    if let Some(c) = self.cond_table.get_mut(cond) {
                        *c = c.saturating_sub(1);
                    }
                    self.mutex_table.insert(*mux, (next_tid, 1));
                }
            }
            BlockedState::Futex(addr) => {
                if let Some(c) = self.futex_table.get_mut(addr) {
                    *c = c.saturating_sub(1);
                }
            }
            BlockedState::SleepUntil(_) => {}
        }
        // Load next context.
        if next_tid == 1 {
            if let Some(saved) = self.main_ctx.take() {
                if trace_exit() {
                    eprintln!("[exit-trace] load main pc=0x{:x} x30=0x{:x} x0={}", saved.pc, saved.x(30), saved.x(0));
                }
                *cpu = saved;
            } else if trace_exit() {
                eprintln!("[exit-trace] load main but main_ctx was None! cpu.pc=0x{:x}", cpu.pc);
            }
            self.main_blocked = BlockedState::Runnable;
        } else {
            let t = self.guest_threads.get_mut(&next_tid).unwrap();
            t.blocked = BlockedState::Runnable;
            *cpu = t.cpu.clone();
        }
        self.current_tid = next_tid;
        if !matches!(wake, BlockedState::Runnable) {
            cpu.set_x(0, 0);
        }
        true
    }


    fn create_guest_thread(&mut self, entry: u64, arg: u64, stack_top: Option<u64>) -> Result<(u64, u64), String> {
        let tid = self.next_guest_tid;
        self.next_guest_tid += 1;
        let handle = 0x7000_0000_0000u64 | tid;
        let (sp, tls) = match stack_top {
            Some(top) => {
                let tls = self.alloc_guest(0x10000, 0x1000)? + 0x8000;
                (top & !0xF, tls)
            }
            None => {
                let stack_size: u64 = 1 << 20;
                let stack_base = self.alloc_guest(stack_size, 16)?;
                let tls = self.alloc_guest(0x10000, 0x1000)? + 0x8000;
                ((stack_base + stack_size) & !0xF, tls)
            }
        };
        // Spawn real host OS threads for ALL FMOD/FMODStudio background workers
        // (0x1_2000_0000..0x1_6000_0000) so tid=1 gets 100% of Core 0.
        if multicore_enabled() && (0x1_2000_0000..0x1_6000_0000).contains(&entry) {
            let mut ranges = Vec::new();
            for m in &self.modules {
                if m.unloaded { continue; }
                for seg in &m.loaded.segments {
                    let hi = seg.vaddr.saturating_add(seg.memsz);
                    if hi > seg.vaddr {
                        ranges.push((seg.vaddr, hi));
                    }
                }
            }
            ranges.sort_unstable();
            let cfg = crate::multicore::WorkerConfig {
                tid,
                handle,
                entry,
                arg,
                sp,
                tls,
                sentinel: SENTINEL,
                stub_base: STUB_BASE,
                java_vm: self.java_vm,
                jni_env: self.jni_env,
                memory: self.memory.share(),
                sync: std::sync::Arc::clone(&self.shared_sync),
                alloc: std::sync::Arc::clone(&self.shared_alloc),
                import_names: std::sync::Arc::new(self.import_names.clone()),
                guest_ranges: std::sync::Arc::new(ranges),
            };
            eprintln!("[mc-worker] spawning real OS thread tid={tid} entry=0x{entry:x}");
            let _ = crate::multicore::spawn_worker(cfg);
            return Ok((tid, handle));
        }
        let mut c = Cpu::new();
        c.pc = entry;
        c.set_x(0, arg);
        c.set_sp(sp);
        c.set_x(30, SENTINEL);
        c.tpidr_el0 = tls;
        self.guest_threads.insert(tid, GuestThread {
            handle,
            cpu: c,
            done: false,
            retval: 0,
            detached: false,
            blocked: BlockedState::Runnable,
        });
        Ok((tid, handle))
    }

    fn guest_poll(&mut self, fds_p: u64, nfds: usize, timeout_ms: i32) -> i64 {
        let mut host_fds: Vec<libc::pollfd> = Vec::new();
        for i in 0..nfds.min(1024) {
            let at = fds_p + (i as u64) * 8;
            let gfd = self.memory.read_u32(at).unwrap_or(0) as i32;
            let ev = self.memory.read_u16(at + 4).unwrap_or(0) as i16;
            host_fds.push(libc::pollfd { fd: self.host_fd_of(gfd), events: ev, revents: 0 });
        }
        let others = self.other_not_done_exists();
        let poll_timeout = if others { 0 } else { timeout_ms };
        let r = if host_fds.is_empty() {
            if !others {
                std::thread::sleep(std::time::Duration::from_millis(timeout_ms.max(0) as u64));
            }
            0
        } else {
            unsafe { libc::poll(host_fds.as_mut_ptr(), host_fds.len() as libc::nfds_t, poll_timeout) }
        };
        if r >= 0 {
            if r > 0 {
                for (i, pfd) in host_fds.iter().enumerate() {
                    if pfd.revents != 0 && trace_mb() {
                        static POLL_LOG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                        let n = POLL_LOG.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if n < 20 {
                            let gfd = self.memory.read_u32(fds_p + (i as u64) * 8).unwrap_or(0);
                            eprintln!("[net-trace] poll ready gfd={gfd} ev=0x{:x} rev=0x{:x}", pfd.events, pfd.revents);
                        }
                    }
                }
            }
            for (i, pfd) in host_fds.iter().enumerate() {
                let at = fds_p + (i as u64) * 8;
                let rev = if r > 0 { pfd.revents as u16 } else { 0 };
                let _ = self.memory.write_u16(at + 6, rev);
            }
        }
        if r == 0 && others {
            self.yield_requested = true;
        }
        if r < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(4);
            let _ = self.memory.write_u32(self.errno_addr, e as u32);
            -1
        } else {
            r as i64
        }
    }

    fn guest_select(&mut self, nfds: i32, read_g: u64, write_g: u64, except_g: u64, timeout_ms: i32) -> i64 {
        // Build host fd_sets from guest bitsets, translating guest fd numbers
        // (>=64 are virtual) to host fds, call libc::select, map results back.
        let read_set = |this: &mut Self, guest_set: u64| -> (libc::fd_set, Vec<i32>) {
            let mut set: libc::fd_set = unsafe { std::mem::zeroed() };
            let mut fds: Vec<i32> = Vec::new();
            if guest_set != 0 {
                for fd in 0..nfds.max(0) {
                    let word = this.memory.read_u64(guest_set + ((fd / 64) as u64) * 8).unwrap_or(0);
                    if (word >> (fd % 64)) & 1 == 1 {
                        let hfd = this.host_fd_of(fd);
                        if hfd >= 0 {
                            unsafe { libc::FD_SET(hfd, &mut set) };
                            fds.push(fd);
                        }
                    }
                }
            }
            (set, fds)
        };
        let others = self.other_not_done_exists();
        let (mut rfds, read_list) = read_set(self, read_g);
        let (mut wfds, write_list) = read_set(self, write_g);
        let (mut efds, except_list) = read_set(self, except_g);
        let max_host_fd = [rfds, wfds, efds].iter().flat_map(|s| {
            (0..1024).filter(move |&fd| unsafe { libc::FD_ISSET(fd, s) })
        }).max().unwrap_or(0);
        let mut tv = libc::timeval { tv_sec: (timeout_ms.max(0) / 1000) as _, tv_usec: ((timeout_ms.max(0) % 1000) * 1000) as _ };
        let tv_ptr = if timeout_ms < 0 { std::ptr::null_mut() } else { &mut tv };
        let r = unsafe {
            libc::select(
                max_host_fd + 1,
                if read_g != 0 { &mut rfds } else { std::ptr::null_mut() },
                if write_g != 0 { &mut wfds } else { std::ptr::null_mut() },
                if except_g != 0 { &mut efds } else { std::ptr::null_mut() },
                tv_ptr,
            )
        };
        if r > 0 {
            let write_back = |this: &mut Self, guest_set: u64, host_set: &libc::fd_set, list: &[i32]| {
                if guest_set == 0 { return; }
                for fd in list {
                    let hfd = this.host_fd_of(*fd);
                    let bit = if hfd >= 0 && unsafe { libc::FD_ISSET(hfd, host_set) } { 1 } else { 0 };
                    let word_at = guest_set + ((*fd as u64) / 64) * 8;
                    let cur = this.memory.read_u64(word_at).unwrap_or(0);
                    let new = if bit == 1 { cur | (1u64 << (fd % 64)) } else { cur & !(1u64 << (fd % 64)) };
                    let _ = this.memory.write_u64(word_at, new);
                }
            };
            write_back(self, read_g, &rfds, &read_list);
            write_back(self, write_g, &wfds, &write_list);
            write_back(self, except_g, &efds, &except_list);
        } else if r == 0 && others {
            self.yield_requested = true;
        }
        if r < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(4);
            let _ = self.memory.write_u32(self.errno_addr, e as u32);
            -1
        } else {
            r as i64
        }
    }

    fn call_guest_compar(&mut self, compar: u64, a: u64, b: u64, extra: u64, outer_sp: u64) -> i32 {
        let mut c = Cpu::new();
        c.pc = compar;
        c.set_sp(outer_sp.wrapping_sub(0x4000) & !0xF);
        c.set_x(0, a);
        c.set_x(1, b);
        c.set_x(2, extra);
        self.nested_depth += 1;
        let compar_result = self.run_function_inner(c, 2_000_000, false);
        self.nested_depth -= 1;
        match compar_result {
            Ok((r, _)) => r as i32,
            Err(_) => 0,
        }
    }

    fn host_fd_of(&self, guest_fd: i32) -> i32 {
        use std::os::unix::io::AsRawFd;
        if guest_fd >= 64 {
            self.files.get(&guest_fd).map(|f| f.as_raw_fd()).unwrap_or(-1)
        } else {
            guest_fd
        }
    }

    fn call_import(&mut self, name: &str, cpu: &mut Cpu) -> Result<(), String> {
        let gpr = [0u32, 1, 2, 3, 4, 5, 6, 7].map(|n| cpu.x(n));
        let vec = [0u32, 1, 2, 3].map(|n| cpu.get_v_q(n));
        let arg = |n: u32, _cpu: &Cpu| gpr[n as usize];
        match name {
            "__snprintf_chk" => {
                let dst = gpr[0];
                let size = gpr[1] as usize;
                let fmt = self.read_guest_cstr(gpr[4], 4096);
                let mut ai = 5usize;
                let mut fi = 0usize;
                let text = self.format_with(&fmt, |fp| {
                    if fp {
                        let v = if fi < 4 { vec[fi] as u64 } else { 0 };
                        fi += 1; v
                    } else {
                        let v = if ai < 8 { gpr[ai] } else { self.memory.read_u64(cpu.sp + ((ai - 8) as u64) * 8).unwrap_or(0) };
                        ai += 1; v
                    }
                });
                if size > 0 {
                    let mut bytes = text.as_bytes().to_vec();
                    if bytes.len() >= size { bytes.truncate(size - 1); }
                    bytes.push(0);
                    let _ = self.memory.write_bytes(dst, &bytes);
                }
                cpu.set_x(0, text.len() as u64);
            }
            "__vsnprintf_chk" => {
                let dst = gpr[0];
                let size = gpr[1] as usize;
                let fmt = self.read_guest_cstr(gpr[4], 4096);
                let mut va = VaCursor::read(&self.memory, gpr[5]);
                let text = self.format_with(&fmt, |fp| if fp { va.next_fp(&self.memory) } else { va.next_gpr(&self.memory) });
                if size > 0 {
                    let mut bytes = text.as_bytes().to_vec();
                    if bytes.len() >= size { bytes.truncate(size - 1); }
                    bytes.push(0);
                    let _ = self.memory.write_bytes(dst, &bytes);
                }
                cpu.set_x(0, text.len() as u64);
            }
            "vsnprintf" | "snprintf" => {
                let dst = gpr[0];
                let size = gpr[1] as usize;
                let fmt_ptr = gpr[2];
                let fmt = self.read_guest_cstr(fmt_ptr, 4096);
                let text = if name.starts_with("vsnprintf") {
                    let mut va = VaCursor::read(&self.memory, gpr[3]);
                    self.format_with(&fmt, |fp| if fp { va.next_fp(&self.memory) } else { va.next_gpr(&self.memory) })
                } else {
                    let mut ai = 3usize;
                    let mut fi = 0usize;
                    self.format_with(&fmt, |fp| {
                        if fp {
                            let v = if fi < 4 { vec[fi] as u64 } else { 0 };
                            fi += 1;
                            v
                        } else {
                            let v = if ai < 8 { gpr[ai] } else { 0 };
                            ai += 1;
                            v
                        }
                    })
                };
                if size > 0 {
                    let mut bytes = text.as_bytes().to_vec();
                    if bytes.len() >= size { bytes.truncate(size - 1); }
                    bytes.push(0);
                    let _ = self.memory.write_bytes(dst, &bytes);
                }
                cpu.set_x(0, text.len() as u64);
            }
            "__android_log_print" => {
                let tag = self.read_guest_cstr(gpr[1], 256);
                let fmt = self.read_guest_cstr(gpr[2], 2048);
                let mut ai = 3usize;
                let mut fi = 0usize;
                let text = self.format_with(&fmt, |fp| {
                    if fp {
                        let v = if fi < 4 { vec[fi] as u64 } else { 0 };
                        fi += 1;
                        v
                    } else {
                        let v = if ai < 8 { gpr[ai] } else { 0 };
                        ai += 1;
                        v
                    }
                });
                eprintln!("[arm64-log] {tag}: {text}");
                cpu.set_x(0, 0);
            }
            "__android_log_vprint" => {
                let tag = self.read_guest_cstr(gpr[1], 256);
                let fmt = self.read_guest_cstr(gpr[2], 2048);
                let mut va = VaCursor::read(&self.memory, gpr[3]);
                let text = self.format_with(&fmt, |fp| if fp { va.next_fp(&self.memory) } else { va.next_gpr(&self.memory) });
                eprintln!("[arm64-log] {tag}: {text}");
                cpu.set_x(0, 0);
            }
            "__android_log_write" => {
                let tag = self.read_guest_cstr(arg(1, cpu), 256);
                let text = self.read_guest_cstr(arg(2, cpu), 2048);
                eprintln!("[arm64-log] {tag}: {text}");
                cpu.set_x(0, 0);
            }
            "__android_log_assert" => {
                let msg = self.read_guest_cstr(arg(2, cpu), 2048);
                return Err(format!("__android_log_assert: {msg}"));
            }
            "malloc" => {
                let addr = self.alloc_guest(arg(0, cpu), 16)?;
                cpu.set_x(0, addr);
            }
            "calloc" => {
                let size = arg(0, cpu).saturating_mul(arg(1, cpu));
                let addr = self.alloc_guest(size, 16)?;
                if size > 0 {
                    let _ = self.memory.zero_range(addr, size);
                }
                cpu.set_x(0, addr);
            }
            "realloc" => {
                let old = gpr[0];
                let size = gpr[1];
                let addr = self.alloc_guest(size, 16)?;
                if old != 0 {
                    let old_size = self.alloc_sizes.get(&old).copied()
                        .or_else(|| self.shared_alloc.size_of(old))
                        .unwrap_or(0);
                    let copy = old_size.min(size) as usize;
                    if copy > 0 {
                        if let Ok(bytes) = self.memory.read_slice(old, copy) {
                            let _ = self.memory.write_bytes(addr, &bytes);
                        }
                    }
                    self.free_guest(old);
                }
                cpu.set_x(0, addr);
            }
            "pthread_once" => {
                let once_ptr = gpr[0];
                let init_fn = gpr[1];
                let cur = if once_ptr != 0 { self.memory.read_u32(once_ptr).unwrap_or(1) } else { 1 };
                if cur == 0 {
                    if once_ptr != 0 {
                        let _ = self.memory.write_u32(once_ptr, 1);
                    }
                    if init_fn != 0 {
                        let mut nested = Cpu::new();
                        nested.pc = init_fn;
                        nested.set_sp(cpu.sp.wrapping_sub(0x4000) & !0xF);
                        self.nested_depth += 1;
                        let once_result = self.run_function_inner(nested, 5_000_000, false);
                        self.nested_depth -= 1;
                        match once_result {
                            Ok(_) => {}
                            Err(e) => {
                                self.warn_once(format!("pthread_once init 0x{init_fn:x} failed: {e}"));
                            }
                        }
                    }
                }
                cpu.set_x(0, 0);
            }
            "pthread_setspecific" => {
                let key = gpr[0] as u32;
                let tid = self.current_tid;
                self.pthread_keys.entry(key).or_default().insert(tid, gpr[1]);
                cpu.set_x(0, 0);
            }
            "pthread_key_create" => {
                let ptr = gpr[0];
                if ptr == 0 {
                    cpu.set_x(0, 22);
                } else {
                    let key = self.next_pthread_key;
                    self.next_pthread_key = self.next_pthread_key.wrapping_add(1).max(1);
                    let _ = self.memory.write_u32(ptr, key);
                    cpu.set_x(0, 0);
                }
            }
            "pthread_key_delete" => {
                self.pthread_keys.remove(&(gpr[0] as u32));
                cpu.set_x(0, 0);
            }
            "pthread_rwlock_init" | "pthread_rwlock_destroy" | "pthread_rwlock_rdlock"
            | "pthread_rwlock_wrlock" | "pthread_rwlock_unlock" => {
                cpu.set_x(0, 0);
            }
            "pthread_mutex_lock" => {
                let m = gpr[0];
                let cur = self.current_tid;
                if multicore_enabled() {
                    if self.shared_sync.mutex_trylock(m, cur) != 0 {
                        self.set_blocked_current(BlockedState::Mutex(m));
                    }
                    cpu.set_x(0, 0);
                } else {
                    match self.mutex_table.get(&m).copied() {
                        None => {
                            self.mutex_table.insert(m, (cur, 1));
                            cpu.set_x(0, 0);
                        }
                        Some((owner, count)) if owner == cur => {
                            self.mutex_table.insert(m, (owner, count + 1));
                            cpu.set_x(0, 0);
                        }
                        Some(_) => {
                            self.set_blocked_current(BlockedState::Mutex(m));
                            cpu.set_x(0, 0);
                        }
                    }
                }
            }
            "pthread_mutex_trylock" => {
                let m = gpr[0];
                let cur = self.current_tid;
                if multicore_enabled() {
                    cpu.set_x(0, self.shared_sync.mutex_trylock(m, cur));
                } else {
                    match self.mutex_table.get(&m).copied() {
                        None => {
                            self.mutex_table.insert(m, (cur, 1));
                            cpu.set_x(0, 0);
                        }
                        Some((owner, count)) if owner == cur => {
                            self.mutex_table.insert(m, (owner, count + 1));
                            cpu.set_x(0, 0);
                        }
                        Some(_) => cpu.set_x(0, 16),
                    }
                }
            }
            "pthread_mutex_unlock" => {
                if multicore_enabled() {
                    self.shared_sync.mutex_unlock(gpr[0], self.current_tid);
                } else {
                    self.guest_mutex_unlock_current(gpr[0]);
                }
                cpu.set_x(0, 0);
            }
            "sched_yield" | "pthread_yield" => {
                self.yield_requested = true;
                cpu.set_x(0, 0);
            }
            "free" => {
                self.free_guest(gpr[0]);
                cpu.set_x(0, 0);
            }
            "__cxa_atexit" | "__cxa_finalize" | "__cxa_thread_atexit"
            | "__cxa_guard_release" | "__cxa_guard_abort" | "__cxa_end_catch"
            | "pthread_mutex_init"
            | "pthread_mutex_destroy"
            | "fdatasync" | "clearerr" | "setbuf" | "setvbuf" => {
                cpu.set_x(0, 0);
            }
            "pthread_mutexattr_init" | "pthread_mutexattr_settype" | "pthread_mutexattr_destroy" => {
                cpu.set_x(0, 0);
            }
            "sem_init" => {
                let ptr = arg(0, cpu);
                let value = arg(2, cpu) as u32;
                let _ = self.memory.write_u32(ptr, value);
                cpu.set_x(0, 0);
            }
            "sem_destroy" => cpu.set_x(0, 0),
            "sem_post" => {
                let ptr = arg(0, cpu);
                let v = self.memory.read_u32(ptr).unwrap_or(0).wrapping_add(1);
                let _ = self.memory.write_u32(ptr, v);
                if multicore_enabled() {
                    self.shared_sync.futex_wake(ptr, 1);
                }
                cpu.set_x(0, 0);
            }
            "sem_wait" => {
                let ptr = arg(0, cpu);
                let v = self.memory.read_u32(ptr).unwrap_or(0);
                if v > 0 {
                    let _ = self.memory.write_u32(ptr, v - 1);
                    cpu.set_x(0, 0);
                } else {
                    self.set_blocked_current(BlockedState::Sem(ptr));
                    cpu.set_x(0, 0);
                }
            }
            "sem_trywait" => {
                let ptr = arg(0, cpu);
                let v = self.memory.read_u32(ptr).unwrap_or(0);
                if v > 0 {
                    let _ = self.memory.write_u32(ptr, v - 1);
                    cpu.set_x(0, 0);
                } else {
                    let _ = self.memory.write_u32(self.errno_addr, 11); // EAGAIN
                    cpu.set_x(0, (-1i64) as u64);
                }
            }
            "__cxa_guard_acquire" => {
                let addr = arg(0, cpu);
                let seen = self.memory.read_u8(addr).unwrap_or(0);
                if seen & 1 == 0 {
                    let _ = self.memory.write_u8(addr, 1);
                    cpu.set_x(0, 1);
                } else {
                    cpu.set_x(0, 0);
                }
            }
            "__errno" => cpu.set_x(0, self.errno_addr),
            "memcpy" | "memmove" | "__memcpy_chk" | "__memmove_chk" => {
                let (dst, src, len) = (arg(0, cpu), arg(1, cpu), arg(2, cpu) as usize);
                if len <= 256 {
                    let mut buf = [0u8; 256];
                    if self.memory.read_bytes(src, &mut buf[..len]).is_ok() {
                        let _ = self.memory.write_bytes(dst, &buf[..len]);
                    }
                } else if let Ok(bytes) = self.memory.read_slice(src, len) {
                    let _ = self.memory.write_bytes(dst, &bytes);
                }
                cpu.set_x(0, dst);
            }
            "memset" | "__memset_chk" => {
                let (dst, val, mut len) = (arg(0, cpu), arg(1, cpu) as u8, arg(2, cpu) as usize);
                let chunk = [val; 4096];
                let mut off = 0u64;
                while len > 0 {
                    let n = len.min(chunk.len());
                    let _ = self.memory.write_bytes(dst.wrapping_add(off), &chunk[..n]);
                    off += n as u64;
                    len -= n;
                }
                cpu.set_x(0, dst);
            }
            "memcmp" => {
                let (a, b, len) = (arg(0, cpu), arg(1, cpu), arg(2, cpu) as usize);
                let mut r = 0i32;
                for i in 0..len as u64 {
                    let ba = self.memory.read_u8(a.wrapping_add(i)).unwrap_or(0);
                    let bb = self.memory.read_u8(b.wrapping_add(i)).unwrap_or(0);
                    if ba != bb {
                        r = ba as i32 - bb as i32;
                        break;
                    }
                }
                cpu.set_x(0, r as i64 as u64);
            }
            "memchr" => {
                let (ptr, byte, len) = (arg(0, cpu), arg(1, cpu) as u8, arg(2, cpu) as usize);
                let mut r = 0u64;
                for i in 0..len as u64 {
                    let Ok(b) = self.memory.read_u8(ptr.wrapping_add(i)) else { break; };
                    if b == byte { r = ptr.wrapping_add(i); break; }
                }
                cpu.set_x(0, r);
            }
            "strlen" => {
                let ptr = arg(0, cpu);
                let mut len = 0u64;
                while len < (1 << 20) {
                    match self.memory.read_u8(ptr.wrapping_add(len)) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => len += 1,
                    }
                }
                cpu.set_x(0, len);
            }
            "strnlen" => {
                let ptr = arg(0, cpu);
                let max = arg(1, cpu);
                let mut len = 0u64;
                while len < max {
                    match self.memory.read_u8(ptr.wrapping_add(len)) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => len += 1,
                    }
                }
                cpu.set_x(0, len);
            }
            "strcmp" => {
                let (a, b) = (arg(0, cpu), arg(1, cpu));
                let mut r = 0i32;
                for i in 0u64..(1 << 16) {
                    let ca = self.memory.read_u8(a.wrapping_add(i)).unwrap_or(0);
                    let cb = self.memory.read_u8(b.wrapping_add(i)).unwrap_or(0);
                    if ca != cb {
                        r = ca as i32 - cb as i32;
                        break;
                    }
                    if ca == 0 { break; }
                }
                cpu.set_x(0, r as i64 as u64);
            }
            "strncmp" => {
                let (a, b, n) = (arg(0, cpu), arg(1, cpu), arg(2, cpu));
                let mut r = 0i32;
                for i in 0..n {
                    let ca = self.memory.read_u8(a.wrapping_add(i)).unwrap_or(0);
                    let cb = self.memory.read_u8(b.wrapping_add(i)).unwrap_or(0);
                    if ca != cb {
                        r = ca as i32 - cb as i32;
                        break;
                    }
                    if ca == 0 { break; }
                }
                cpu.set_x(0, r as i64 as u64);
            }

            "__stpcpy_chk" | "stpcpy" => {
                let dst = arg(0, cpu);
                let src = self.read_guest_cstr(arg(1, cpu), 1 << 20);
                let bytes = src.as_bytes();
                let _ = self.memory.write_bytes(dst, bytes);
                let _ = self.memory.write_u8(dst + bytes.len() as u64, 0);
                cpu.set_x(0, dst + bytes.len() as u64);
            }
            "strcat" | "__strcat_chk" => {
                let dst = arg(0, cpu);
                let existing = self.read_guest_cstr(dst, 1 << 20);
                let src = self.read_guest_cstr(arg(1, cpu), 1 << 20);
                let at = dst + existing.len() as u64;
                let _ = self.memory.write_bytes(at, src.as_bytes());
                let _ = self.memory.write_u8(at + src.len() as u64, 0);
                cpu.set_x(0, dst);
            }
            "strncat" | "__strncat_chk" => {
                let dst = arg(0, cpu);
                let existing = self.read_guest_cstr(dst, 1 << 20);
                let mut src = self.read_guest_cstr(arg(1, cpu), 1 << 20);
                src.truncate(arg(2, cpu) as usize);
                let at = dst + existing.len() as u64;
                let _ = self.memory.write_bytes(at, src.as_bytes());
                let _ = self.memory.write_u8(at + src.len() as u64, 0);
                cpu.set_x(0, dst);
            }
            "sincosf" => {
                let x = f32::from_bits(vec[0] as u32);
                let (s, c) = x.sin_cos();
                if gpr[0] != 0 { let _ = self.memory.write_u32(gpr[0], s.to_bits()); }
                if gpr[1] != 0 { let _ = self.memory.write_u32(gpr[1], c.to_bits()); }
                cpu.set_x(0, 0);
            }
            "sincos" => {
                let x = f64::from_bits(vec[0] as u64);
                let (s, c) = x.sin_cos();
                if gpr[0] != 0 { let _ = self.memory.write_u64(gpr[0], s.to_bits()); }
                if gpr[1] != 0 { let _ = self.memory.write_u64(gpr[1], c.to_bits()); }
                cpu.set_x(0, 0);
            }
            "qsort" | "qsort_r" => {
                let base = gpr[0];
                let nmemb = gpr[1] as usize;
                let size = gpr[2] as usize;
                let compar = gpr[3];
                let extra = if name == "qsort_r" { gpr[4] } else { 0 };
                if base != 0 && size > 0 && nmemb > 1 && compar != 0 && nmemb <= 1_000_000 {
                    let total = nmemb.saturating_mul(size);
                    let flat = self.guest_bytes(base, total);
                    let mut idx: Vec<usize> = (0..nmemb).collect();
                    let mut tmp: Vec<usize> = vec![0; nmemb];
                    let outer_sp = cpu.sp;
                    let mut width = 1usize;
                    while width < nmemb {
                        let mut lo = 0usize;
                        while lo < nmemb {
                            let mid = (lo + width).min(nmemb);
                            let hi = (lo + 2 * width).min(nmemb);
                            let mut i = lo;
                            let mut j = mid;
                            let mut k = lo;
                            while i < mid && j < hi {
                                let pa = base + (idx[i] * size) as u64;
                                let pb = base + (idx[j] * size) as u64;
                                let ord = self.call_guest_compar(compar, pa, pb, extra, outer_sp);
                                if ord <= 0 { tmp[k] = idx[i]; i += 1; } else { tmp[k] = idx[j]; j += 1; }
                                k += 1;
                            }
                            while i < mid { tmp[k] = idx[i]; i += 1; k += 1; }
                            while j < hi { tmp[k] = idx[j]; j += 1; k += 1; }
                            lo += 2 * width;
                        }
                        std::mem::swap(&mut idx, &mut tmp);
                        width *= 2;
                    }
                    let mut sorted: Vec<u8> = vec![0u8; total];
                    for (pos, &elem) in idx.iter().enumerate() {
                        let src_off = elem * size;
                        sorted[pos * size..(pos + 1) * size].copy_from_slice(&flat[src_off..src_off + size]);
                    }
                    let _ = flat;
                    let _ = self.memory.write_bytes(base, &sorted);
                }
                cpu.set_x(0, 0);
            }
            "bsearch" => {
                let key = gpr[0];
                let base = gpr[1];
                let nmemb = gpr[2] as usize;
                let size = gpr[3] as usize;
                let compar = gpr[4];
                let mut found = 0u64;
                if compar != 0 && size > 0 {
                    for i in 0..nmemb {
                        let elem = base + (i * size) as u64;
                        let ord = self.call_guest_compar(compar, key, elem, 0, cpu.sp);
                        if ord == 0 { found = elem; break; }
                    }
                }
                cpu.set_x(0, found);
            }
            "nanosleep" => {
                let req = gpr[0];
                let rem = gpr[1];
                let sec = self.memory.read_u64(req).unwrap_or(0) as i64;
                let nsec = self.memory.read_u64(req + 8).unwrap_or(0) as i64;
                let dur = std::time::Duration::new(sec.max(0) as u64, nsec.clamp(0, 999_999_999) as u32);
                if rem != 0 {
                    let _ = self.memory.write_u64(rem, 0);
                    let _ = self.memory.write_u64(rem + 8, 0);
                }
                if self.other_not_done_exists() && self.sched_can_switch() && !dur.is_zero() {
                    self.set_blocked_current(BlockedState::SleepUntil(std::time::Instant::now() + dur.min(std::time::Duration::from_secs(60))));
                    cpu.set_x(0, 0);
                    return Ok(());
                }
                if self.other_not_done_exists() {
                    self.yield_requested = true;
                    cpu.set_x(0, 0);
                    return Ok(());
                }
                std::thread::sleep(dur.min(std::time::Duration::from_secs(3600)));
                cpu.set_x(0, 0);
            }
            "usleep" => {
                let usec = gpr[0] as u64;
                let dur = std::time::Duration::from_micros(usec.min(3_600_000_000));
                if self.other_not_done_exists() && self.sched_can_switch() && usec > 0 {
                    self.set_blocked_current(BlockedState::SleepUntil(std::time::Instant::now() + dur.min(std::time::Duration::from_secs(60))));
                    cpu.set_x(0, 0);
                    return Ok(());
                }
                if self.other_not_done_exists() {
                    self.yield_requested = true;
                    cpu.set_x(0, 0);
                    return Ok(());
                }
                std::thread::sleep(dur);
                cpu.set_x(0, 0);
            }
            "sleep" => {
                let secs = gpr[0] as u64;
                let dur = std::time::Duration::from_secs(secs.min(3600));
                if self.other_not_done_exists() && self.sched_can_switch() && secs > 0 {
                    self.set_blocked_current(BlockedState::SleepUntil(std::time::Instant::now() + dur.min(std::time::Duration::from_secs(60))));
                    cpu.set_x(0, 0);
                    return Ok(());
                }
                if self.other_not_done_exists() {
                    self.yield_requested = true;
                    cpu.set_x(0, 0);
                    return Ok(());
                }
                std::thread::sleep(dur);
                cpu.set_x(0, 0);
            }
            "pipe" | "pipe2" => {
                let fds_p = gpr[0];
                let mut host_fds = [-1i32; 2];
                let r = unsafe { libc::pipe(host_fds.as_mut_ptr()) };
                if r == 0 {
                    use std::os::unix::io::FromRawFd;
                    let mut guest_fds = [0i32; 2];
                    for k in 0..2 {
                        let f = unsafe { std::fs::File::from_raw_fd(host_fds[k]) };
                        let gfd = self.next_fd;
                        self.next_fd += 1;
                        self.files.insert(gfd, f);
                        guest_fds[k] = gfd;
                    }
                    let _ = self.memory.write_u32(fds_p, guest_fds[0] as u32);
                    let _ = self.memory.write_u32(fds_p + 4, guest_fds[1] as u32);
                    cpu.set_x(0, 0);
                } else {
                    cpu.set_x(0, (-1i64) as u64);
                }
            }
            "socket" => {
                let domain = gpr[0] as i32;
                let ty = gpr[1] as i32;
                let protocol = gpr[2] as i32;
                let hfd = unsafe { libc::socket(domain, ty, protocol) };
                if hfd < 0 {
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    use std::os::unix::io::FromRawFd;
                    let f = unsafe { std::fs::File::from_raw_fd(hfd) };
                    let gfd = self.next_fd;
                    self.next_fd += 1;
                    self.files.insert(gfd, f);
                    if trace_mb() {
                        eprintln!("[net-trace] socket(dom={domain}, ty={ty}, proto={protocol}) -> gfd={gfd} (hfd={hfd})");
                    }
                    cpu.set_x(0, gfd as u64);
                }
            }
            "socketpair" => {
                let domain = gpr[0] as i32;
                let ty = gpr[1] as i32;
                let protocol = gpr[2] as i32;
                let fds_p = gpr[3];
                let mut host_fds = [-1i32; 2];
                let r = unsafe { libc::socketpair(domain, ty, protocol, host_fds.as_mut_ptr()) };
                if r == 0 {
                    use std::os::unix::io::FromRawFd;
                    let mut guest_fds = [0i32; 2];
                    for k in 0..2 {
                        let f = unsafe { std::fs::File::from_raw_fd(host_fds[k]) };
                        let gfd = self.next_fd;
                        self.next_fd += 1;
                        self.files.insert(gfd, f);
                        guest_fds[k] = gfd;
                    }
                    if fds_p != 0 {
                        let _ = self.memory.write_u32(fds_p, guest_fds[0] as u32);
                        let _ = self.memory.write_u32(fds_p + 4, guest_fds[1] as u32);
                    }
                    if trace_mb() {
                        eprintln!("[net-trace] socketpair(dom={domain}, ty={ty}) -> [{}, {}]", guest_fds[0], guest_fds[1]);
                    }
                    cpu.set_x(0, 0);
                } else {
                    cpu.set_x(0, (-1i64) as u64);
                }
            }
            "connect" | "bind" => {
                let fd = gpr[0] as i32;
                let addr = gpr[1];
                let len = gpr[2] as usize;
                let hfd = self.host_fd_of(fd);
                let mut res: i64 = -1;
                let mut family: u16 = 0;
                if hfd >= 0 && addr != 0 {
                    family = self.memory.read_u16(addr).unwrap_or(0);
                    if family == 1 {
                        // AF_UNIX
                        let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
                        sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
                        let path_len = len.saturating_sub(2).min(107);
                        if path_len > 0 && len > 2 {
                            let bytes = self.guest_bytes(addr + 2, path_len);
                            for (i, &b) in bytes.iter().enumerate() { sa.sun_path[i] = b as libc::c_char; }
                        }
                        let salen = (2 + path_len) as u32;
                        res = if name == "connect" {
                            (unsafe { libc::connect(hfd, &sa as *const libc::sockaddr_un as *const libc::sockaddr, salen) }) as i64
                        } else {
                            (unsafe { libc::bind(hfd, &sa as *const libc::sockaddr_un as *const libc::sockaddr, salen) }) as i64
                        };
                    } else if family == 2 && len >= 16 {
                        let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
                        sa.sin_family = libc::AF_INET as libc::sa_family_t;
                        sa.sin_port = self.memory.read_u16(addr + 2).unwrap_or(0);
                        sa.sin_addr.s_addr = self.memory.read_u32(addr + 4).unwrap_or(0);
                        if trace_mb() {
                            let ip = sa.sin_addr.s_addr.to_ne_bytes();
                            let port = u16::from_be(sa.sin_port);
                            eprintln!("[net-trace] {name}(fd={fd}, {}.{}.{}.{}:{port})", ip[0], ip[1], ip[2], ip[3]);
                        }
                        res = if name == "connect" {
                            (unsafe { libc::connect(hfd, &sa as *const libc::sockaddr_in as *const libc::sockaddr, 16) }) as i64
                        } else {
                            (unsafe { libc::bind(hfd, &sa as *const libc::sockaddr_in as *const libc::sockaddr, 16) }) as i64
                        };
                    } else if family == 10 && len >= 28 {
                        let bytes = self.guest_bytes(addr, 28);
                        res = if name == "connect" {
                            (unsafe { libc::connect(hfd, bytes.as_ptr() as *const libc::sockaddr, 28) }) as i64
                        } else {
                            (unsafe { libc::bind(hfd, bytes.as_ptr() as *const libc::sockaddr, 28) }) as i64
                        };
                    } else {
                        if trace_mb() {
                            eprintln!("[net-trace] {name}(fd={fd}, family={family}, len={len}) UNSUPPORTED");
                        }
                        res = -97; // EAFNOSUPPORT
                    }
                }
                if res < 0 {
                    let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(111);
                    if trace_mb() {
                        eprintln!("[net-trace] {name}(fd={fd}, family={family}) FAILED res={res} errno={e}");
                    }
                    let _ = self.memory.write_u32(self.errno_addr, e as u32);
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    if trace_mb() {
                        eprintln!("[net-trace] {name}(fd={fd}, family={family}) OK");
                    }
                    cpu.set_x(0, 0);
                }
            }
            "listen" => {
                let hfd = self.host_fd_of(gpr[0] as i32);
                let r = if hfd >= 0 { unsafe { libc::listen(hfd, gpr[1] as i32) } } else { -1 };
                cpu.set_x(0, if r == 0 { 0 } else { (-1i64) as u64 });
            }
            "accept" | "accept4" => {
                let hfd = self.host_fd_of(gpr[0] as i32);
                let nfd = if hfd >= 0 {
                    unsafe { libc::accept(hfd, std::ptr::null_mut(), std::ptr::null_mut()) }
                } else { -1 };
                if nfd < 0 {
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    use std::os::unix::io::FromRawFd;
                    let f = unsafe { std::fs::File::from_raw_fd(nfd) };
                    let gfd = self.next_fd;
                    self.next_fd += 1;
                    self.files.insert(gfd, f);
                    cpu.set_x(0, gfd as u64);
                }
            }
            "shutdown" => {
                let hfd = self.host_fd_of(gpr[0] as i32);
                let r = if hfd >= 0 { unsafe { libc::shutdown(hfd, gpr[1] as i32) } } else { -1 };
                cpu.set_x(0, if r == 0 { 0 } else { (-1i64) as u64 });
            }
            "send" | "sendto" => {
                let fd = gpr[0] as i32;
                let bufp = gpr[1];
                let count = (gpr[2] as usize).min(64 << 20);
                let bytes = self.memory.read_slice(bufp, count).unwrap_or_default();
                let mut written: isize = -1;
                let mut err_code: Option<i32> = None;
                if fd >= 64 {
                    if let Some(f) = self.files.get_mut(&fd) {
                        match f.write(&bytes) {
                            Ok(n) => written = n as isize,
                            Err(e) => err_code = e.raw_os_error(),
                        }
                    } else {
                        err_code = Some(9); // EBADF
                    }
                } else {
                    err_code = Some(9);
                }
                if let Some(e) = err_code {
                    let _ = self.memory.write_u32(self.errno_addr, e as u32);
                    if trace_mb() { eprintln!("[net-trace] {name}(fd={fd}, len={count}) ERR errno={e}"); }
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    if trace_mb() { eprintln!("[net-trace] {name}(fd={fd}, len={count}) -> {written}"); }
                    cpu.set_x(0, written as u64);
                }
            }
            "recv" | "recvfrom" => {
                let fd = gpr[0] as i32;
                let bufp = gpr[1];
                let count = (gpr[2] as usize).min(64 << 20);
                let mut data = vec![0u8; count];
                let mut done: isize = -1;
                let mut err_code: Option<i32> = None;
                if fd >= 64 {
                    if let Some(f) = self.files.get_mut(&fd) {
                        match f.read(&mut data) {
                            Ok(n) => done = n as isize,
                            Err(e) => err_code = e.raw_os_error(),
                        }
                    } else {
                        err_code = Some(9);
                    }
                } else {
                    err_code = Some(9);
                }
                if let Some(e) = err_code {
                    let _ = self.memory.write_u32(self.errno_addr, e as u32);
                    if trace_mb() { eprintln!("[net-trace] {name}(fd={fd}, len={count}) ERR errno={e}"); }
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    if done > 0 { let _ = self.memory.write_bytes(bufp, &data[..done as usize]); }
                    if trace_mb() { eprintln!("[net-trace] {name}(fd={fd}, len={count}) -> {done}"); }
                    cpu.set_x(0, done as u64);
                }
            }
            "setsockopt" => {
                let hfd = self.host_fd_of(gpr[0] as i32);
                let level = gpr[1] as i32;
                let optname = gpr[2] as i32;
                let optval = gpr[3];
                let optlen = gpr[4] as libc::socklen_t;
                if hfd < 0 {
                    let _ = self.memory.write_u32(self.errno_addr, 9);
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    let mut buf = if optval != 0 && optlen > 0 && optlen <= 256 {
                        self.guest_bytes(optval, optlen as usize)
                    } else {
                        Vec::new()
                    };
                    let r = unsafe {
                        libc::setsockopt(
                            hfd,
                            level,
                            optname,
                            if buf.is_empty() { std::ptr::null() } else { buf.as_mut_ptr() as *const libc::c_void },
                            optlen,
                        )
                    };
                    if r < 0 {
                        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(22);
                        let _ = self.memory.write_u32(self.errno_addr, e as u32);
                        cpu.set_x(0, (-1i64) as u64);
                    } else {
                        cpu.set_x(0, 0);
                    }
                }
            }
            "getsockopt" => {
                let hfd = self.host_fd_of(gpr[0] as i32);
                let level = gpr[1] as i32;
                let optname = gpr[2] as i32;
                let optval = gpr[3];
                let optlen_p = gpr[4];
                if hfd < 0 {
                    let _ = self.memory.write_u32(self.errno_addr, 9);
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    let mut olen: libc::socklen_t = if optlen_p != 0 {
                        self.memory.read_u32(optlen_p).unwrap_or(4).min(256)
                    } else {
                        0
                    };
                    let mut buf = vec![0u8; olen as usize];
                    let r = unsafe {
                        libc::getsockopt(
                            hfd,
                            level,
                            optname,
                            if buf.is_empty() { std::ptr::null_mut() } else { buf.as_mut_ptr() as *mut libc::c_void },
                            &mut olen,
                        )
                    };
                    if r < 0 {
                        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(22);
                        let _ = self.memory.write_u32(self.errno_addr, e as u32);
                        cpu.set_x(0, (-1i64) as u64);
                    } else {
                        if optval != 0 && olen > 0 {
                            let n = (olen as usize).min(buf.len());
                            let _ = self.memory.write_bytes(optval, &buf[..n]);
                        }
                        if optlen_p != 0 {
                            let _ = self.memory.write_u32(optlen_p, olen);
                        }
                        if trace_mb() && optname == 4 {
                            let val = if buf.len() >= 4 { i32::from_ne_bytes(buf[..4].try_into().unwrap()) } else { 0 };
                            eprintln!("[net-trace] getsockopt(fd={}, SO_ERROR) -> {val}", gpr[0] as i32);
                        }
                        cpu.set_x(0, 0);
                    }
                }
            }
            "getsockname" | "getpeername" => {
                let hfd = self.host_fd_of(gpr[0] as i32);
                let addr_p = gpr[1];
                let len_p = gpr[2];
                if hfd < 0 {
                    let _ = self.memory.write_u32(self.errno_addr, 9);
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    let mut slen: libc::socklen_t = if len_p != 0 {
                        self.memory.read_u32(len_p).unwrap_or(128).min(128)
                    } else {
                        128
                    };
                    let mut buf = [0u8; 128];
                    let r = unsafe {
                        if name == "getsockname" {
                            libc::getsockname(hfd, buf.as_mut_ptr() as *mut libc::sockaddr, &mut slen)
                        } else {
                            libc::getpeername(hfd, buf.as_mut_ptr() as *mut libc::sockaddr, &mut slen)
                        }
                    };
                    if r < 0 {
                        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(22);
                        let _ = self.memory.write_u32(self.errno_addr, e as u32);
                        cpu.set_x(0, (-1i64) as u64);
                    } else {
                        if addr_p != 0 && slen > 0 {
                            let n = (slen as usize).min(buf.len());
                            let _ = self.memory.write_bytes(addr_p, &buf[..n]);
                        }
                        if len_p != 0 {
                            let _ = self.memory.write_u32(len_p, slen);
                        }
                        cpu.set_x(0, 0);
                    }
                }
            }
            "poll" | "ppoll" => {
                let timeout_ms: i32 = if name == "poll" {
                    gpr[2] as i32
                } else {
                    let ts = gpr[2];
                    if ts != 0 {
                        let sec = self.memory.read_u64(ts).unwrap_or(0) as i64;
                        let nsec = self.memory.read_u64(ts + 8).unwrap_or(0) as i64;
                        (sec * 1000 + nsec / 1_000_000) as i32
                    } else { -1 }
                };
                let r = self.guest_poll(gpr[0], gpr[1] as usize, timeout_ms);
                cpu.set_x(0, r as u64);
            }
            "strcpy" | "strncpy" | "__strcpy_chk" | "__strncpy_chk" | "__strncpy_chk2" => {
                let dst = arg(0, cpu);
                let src = self.read_guest_cstr(arg(1, cpu), 1 << 20);
                let len = if name.contains("strncpy") { arg(2, cpu) as usize } else { src.len() + 1 };
                let mut bytes = src.into_bytes();
                if bytes.len() < len {
                    bytes.resize(len, 0);
                }
                bytes.truncate(len);
                let _ = self.memory.write_bytes(dst, &bytes);
                cpu.set_x(0, dst);
            }
            "strchr" | "__strchr_chk" => {
                let ptr = arg(0, cpu);
                let c = arg(1, cpu) as u8;
                let mut found = 0u64;
                for i in 0u64..(1 << 20) {
                    let Ok(b) = self.memory.read_u8(ptr.wrapping_add(i)) else { break; };
                    if b == c { found = ptr.wrapping_add(i); break; }
                    if b == 0 { break; }
                }
                cpu.set_x(0, found);
            }
            "atoi" | "atoll" => {
                let s = self.read_guest_cstr(arg(0, cpu), 64);
                let v: i64 = s.trim().parse().unwrap_or(0);
                cpu.set_x(0, v as u64);
            }
            "atof" => {
                let s = self.read_guest_cstr(arg(0, cpu), 64);
                let v: f64 = s.trim().parse().unwrap_or(0.0);
                cpu.set_v_d(0, v.to_bits());
            }
            "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "exp" | "log" | "sqrt" | "floor" | "ceil" => {
                let x = f64::from_bits(vec[0] as u64);
                let r = match name {
                    "sin" => x.sin(), "cos" => x.cos(), "tan" => x.tan(),
                    "asin" => x.asin(), "acos" => x.acos(), "atan" => x.atan(),
                    "exp" => x.exp(), "log" => x.ln(), "sqrt" => x.sqrt(),
                    "floor" => x.floor(), "ceil" => x.ceil(), _ => 0.0,
                };
                cpu.set_v_d(0, r.to_bits());
            }
            "fmod" | "atan2" | "pow" => {
                let x = f64::from_bits(vec[0] as u64);
                let y = f64::from_bits(vec[1] as u64);
                let r = match name {
                    "fmod" => x % y, "atan2" => x.atan2(y), "pow" => x.powf(y), _ => 0.0,
                };
                cpu.set_v_d(0, r.to_bits());
            }
            "sinf" | "cosf" | "tanf" | "asinf" | "acosf" | "atanf" | "expf" | "exp2f" | "logf" | "log2f" | "sqrtf" | "floorf" | "ceilf" => {
                let x = f32::from_bits(vec[0] as u32);
                let r = match name {
                    "sinf" => x.sin(), "cosf" => x.cos(), "tanf" => x.tan(),
                    "asinf" => x.asin(), "acosf" => x.acos(), "atanf" => x.atan(),
                    "expf" => x.exp(), "exp2f" => x.exp2(), "logf" => x.ln(), "log2f" => x.log2(), "sqrtf" => x.sqrt(),
                    "floorf" => x.floor(), "ceilf" => x.ceil(), _ => 0.0,
                };
                cpu.set_v_s(0, r.to_bits());
            }
            "fmodf" | "atan2f" | "powf" => {
                let x = f32::from_bits(vec[0] as u32);
                let y = f32::from_bits(vec[1] as u32);
                let r = match name {
                    "fmodf" => x % y, "atan2f" => x.atan2(y), "powf" => x.powf(y), _ => 0.0,
                };
                cpu.set_v_s(0, r.to_bits());
            }
            "clock_gettime" => {
                let clk_id = arg(0, cpu) as i32;
                let tp = arg(1, cpu);
                let dur = if clk_id == 0 {
                    // CLOCK_REALTIME
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                } else {
                    // CLOCK_MONOTONIC / CLOCK_BOOTTIME / thread/process clocks
                    static MONO_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
                    MONO_START.get_or_init(std::time::Instant::now).elapsed()
                };
                let _ = self.memory.write_u64(tp, dur.as_secs());
                let _ = self.memory.write_u64(tp + 8, dur.subsec_nanos() as u64);
                cpu.set_x(0, 0);
            }
            "gettimeofday" => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                let _ = self.memory.write_u64(arg(0, cpu), now.as_secs());
                let _ = self.memory.write_u64(arg(0, cpu) + 8, now.subsec_micros() as u64);
                cpu.set_x(0, 0);
            }
            "pthread_attr_init" | "pthread_attr_destroy"
            | "pthread_attr_setdetachstate" | "pthread_attr_setstacksize"
            | "pthread_attr_setschedpolicy" | "pthread_attr_setschedparam"
            | "pthread_cond_init" | "pthread_condattr_init"
            | "pthread_getattr_np" | "pthread_setname_np" | "pthread_setschedparam"
            | "pthread_rwlock_tryrdlock" | "pthread_rwlock_trywrlock"
            | "setpriority" | "freelocale"
            | "__register_atfork" | "__cxa_thread_atexit_impl"
            | "android_set_abort_message" => {
                cpu.set_x(0, 0);
            }
            "pthread_cond_destroy" => {
                self.cond_table.remove(&gpr[0]);
                cpu.set_x(0, 0);
            }
            "pthread_getschedparam" => {
                if gpr[1] != 0 { let _ = self.memory.write_u32(gpr[1], 0); } // SCHED_OTHER
                if gpr[2] != 0 { let _ = self.memory.write_u32(gpr[2], 0); } // sched_priority = 0
                cpu.set_x(0, 0);
            }
            "sched_get_priority_max" => {
                let pol = gpr[0] as i32;
                cpu.set_x(0, if pol == 1 || pol == 2 { 99 } else { 0 });
            }
            "sched_get_priority_min" => {
                let pol = gpr[0] as i32;
                cpu.set_x(0, if pol == 1 || pol == 2 { 1 } else { 0 });
            }
            "sched_getparam" => {
                if gpr[1] != 0 { let _ = self.memory.write_u32(gpr[1], 0); }
                cpu.set_x(0, 0);
            }
            "sched_getscheduler" => {
                cpu.set_x(0, 0); // SCHED_OTHER
            }
            "sem_getvalue" => {
                let v = self.memory.read_u32(gpr[0]).unwrap_or(0);
                if gpr[1] != 0 { let _ = self.memory.write_u32(gpr[1], v); }
                cpu.set_x(0, 0);
            }
            "__android_log_buf_write" => {
                let tag = self.read_guest_cstr(gpr[2], 256);
                let msg = self.read_guest_cstr(gpr[3], 4096);
                eprintln!("[arm64-log] {tag}: {msg}");
                cpu.set_x(0, 0);
            }
            "__assert2" => {
                let file = self.read_guest_cstr(gpr[0], 512);
                let line = gpr[1] as i32;
                let func = self.read_guest_cstr(gpr[2], 256);
                let expr = self.read_guest_cstr(gpr[3], 512);
                return Err(format!("guest __assert2 failed at {file}:{line} in {func}: {expr}"));
            }
            "__strlen_chk" => {
                let s = self.read_guest_cstr(gpr[0], 1 << 20);
                cpu.set_x(0, s.len() as u64);
            }
            "__memchr_chk" => {
                let ptr = gpr[0];
                let needle = gpr[1] as u8;
                let n = gpr[2] as usize;
                let mut found = 0u64;
                for i in 0..n {
                    if self.memory.read_u8(ptr + i as u64).unwrap_or(0) == needle {
                        found = ptr + i as u64;
                        break;
                    }
                }
                cpu.set_x(0, found);
            }
            "__FD_SET_chk" => {
                let fd = gpr[0] as usize;
                let set = gpr[1];
                if set != 0 && fd < 1024 {
                    let word_addr = set + ((fd / 64) * 8) as u64;
                    let cur = self.memory.read_u64(word_addr).unwrap_or(0);
                    let _ = self.memory.write_u64(word_addr, cur | (1u64 << (fd % 64)));
                }
                cpu.set_x(0, 0);
            }
            "__gnu_strerror_r" => {
                let err = gpr[0] as i32;
                let buf = gpr[1];
                let n = gpr[2] as usize;
                let msg = format!("error {err}");
                let bytes = msg.as_bytes();
                let copy = bytes.len().min(n.saturating_sub(1));
                if buf != 0 && n > 0 {
                    let _ = self.memory.write_bytes(buf, &bytes[..copy]);
                    let _ = self.memory.write_u8(buf + copy as u64, 0);
                }
                cpu.set_x(0, buf);
            }
            "btowc" => {
                let c = gpr[0] as i32;
                if (0..=127).contains(&c) {
                    cpu.set_x(0, c as u64);
                } else {
                    cpu.set_x(0, 0xFFFF_FFFF); // WEOF
                }
            }
            "basename" => {
                let p = gpr[0];
                if p == 0 {
                    cpu.set_x(0, 0);
                } else {
                    let s = self.read_guest_cstr(p, 4096);
                    let trimmed = s.trim_end_matches('/');
                    let off = if let Some(idx) = trimmed.rfind('/') { idx + 1 } else { 0 };
                    cpu.set_x(0, p + off as u64);
                }
            }
            "dladdr" => {
                let info = gpr[1];
                if info != 0 {
                    let _ = self.memory.write_bytes(info, &[0u8; 32]);
                }
                cpu.set_x(0, 0);
            }
            "__system_property_find" => {
                cpu.set_x(0, 0);
            }
            "__system_property_read" => {
                if gpr[1] != 0 { let _ = self.memory.write_u8(gpr[1], 0); }
                if gpr[2] != 0 { let _ = self.memory.write_u8(gpr[2], 0); }
                cpu.set_x(0, 0);
            }
            "pthread_attr_getdetachstate" => {
                if gpr[1] != 0 { let _ = self.memory.write_u32(gpr[1], 0); }
                cpu.set_x(0, 0);
            }
            "pthread_attr_getstacksize" => {
                if gpr[1] != 0 { let _ = self.memory.write_u64(gpr[1], STACK_SIZE); }
                cpu.set_x(0, 0);
            }
            "newlocale" | "uselocale" => {
                // Return a non-null synthetic locale handle ("C" locale).
                cpu.set_x(0, 1);
            }
            "mbtowc" => {
                let pwc = gpr[0];
                let s = gpr[1];
                let n = gpr[2] as usize;
                if s == 0 {
                    cpu.set_x(0, 0);
                } else if n == 0 {
                    cpu.set_x(0, u64::MAX); // -1
                } else {
                    let b = self.memory.read_u8(s).unwrap_or(0);
                    if pwc != 0 { let _ = self.memory.write_u32(pwc, b as u32); }
                    cpu.set_x(0, if b == 0 { 0 } else { 1 });
                }
            }
            "ldexp" | "scalbn" => {
                let x = f64::from_bits(vec[0] as u64);
                let exp = gpr[0] as i32;
                let r = x * 2.0_f64.powi(exp);
                cpu.set_v_d(0, r.to_bits());
            }
            "getuid" => {
                // Match Android app UID convention (Process.myUid() / AID_APP_START).
                cpu.set_x(0, 10000);
            }
            "mprotect" | "madvise" | "openlog" | "closelog" | "setenv" | "unsetenv"
            | "chdir" | "munmap" | "unlinkat" | "timezone" => {
                cpu.set_x(0, 0);
            }
            "mmap" => {
                let len = gpr[1];
                let aligned = len.max(4096).div_ceil(4096) * 4096;
                let addr = self.alloc_guest(aligned, 4096).unwrap_or((-1i64) as u64);
                cpu.set_x(0, addr);
            }
            "writev" => {
                let iov = gpr[1];
                let iovcnt = (gpr[2] as i32).max(0) as usize;
                let mut total = 0usize;
                for i in 0..iovcnt.min(1024) {
                    let base = self.memory.read_u64(iov + (i as u64) * 16).unwrap_or(0);
                    let len = self.memory.read_u64(iov + (i as u64) * 16 + 8).unwrap_or(0) as usize;
                    if base != 0 && len > 0 && len <= (1 << 20) {
                        let mut buf = vec![0u8; len];
                        if self.memory.read_bytes(base, &mut buf).is_ok() {
                            if gpr[0] == 1 || gpr[0] == 2 {
                                let _ = std::io::Write::write_all(&mut std::io::stderr(), &buf);
                            }
                            total += len;
                        }
                    }
                }
                cpu.set_x(0, total as u64);
            }
            "localtime_r" | "gmtime_r" => {
                let timep = gpr[0];
                let result = gpr[1];
                if timep == 0 || result == 0 {
                    cpu.set_x(0, 0);
                } else {
                    let t = self.memory.read_u64(timep).unwrap_or(0) as libc::time_t;
                    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
                    let ret = unsafe {
                        if name == "localtime_r" {
                            libc::localtime_r(&t, &mut tm)
                        } else {
                            libc::gmtime_r(&t, &mut tm)
                        }
                    };
                    if ret.is_null() {
                        cpu.set_x(0, 0);
                    } else {
                        let zone_str = if !tm.tm_zone.is_null() {
                            unsafe { std::ffi::CStr::from_ptr(tm.tm_zone) }.to_bytes().to_vec()
                        } else {
                            b"UTC".to_vec()
                        };
                        let zone_g = self.alloc_guest(zone_str.len() as u64 + 1, 1).unwrap_or(0);
                        if zone_g != 0 {
                            let _ = self.memory.write_bytes(zone_g, &zone_str);
                            let _ = self.memory.write_u8(zone_g + zone_str.len() as u64, 0);
                        }
                        let _ = self.memory.write_u32(result, tm.tm_sec as u32);
                        let _ = self.memory.write_u32(result + 4, tm.tm_min as u32);
                        let _ = self.memory.write_u32(result + 8, tm.tm_hour as u32);
                        let _ = self.memory.write_u32(result + 12, tm.tm_mday as u32);
                        let _ = self.memory.write_u32(result + 16, tm.tm_mon as u32);
                        let _ = self.memory.write_u32(result + 20, tm.tm_year as u32);
                        let _ = self.memory.write_u32(result + 24, tm.tm_wday as u32);
                        let _ = self.memory.write_u32(result + 28, tm.tm_yday as u32);
                        let _ = self.memory.write_u32(result + 32, tm.tm_isdst as u32);
                        let _ = self.memory.write_u32(result + 36, 0);
                        let _ = self.memory.write_u64(result + 40, tm.tm_gmtoff as u64);
                        let _ = self.memory.write_u64(result + 48, zone_g);
                        cpu.set_x(0, result);
                    }
                }
            }
            "mktime" => {
                let tmp = gpr[0];
                if tmp == 0 {
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
                    tm.tm_sec = self.memory.read_u32(tmp).unwrap_or(0) as i32;
                    tm.tm_min = self.memory.read_u32(tmp + 4).unwrap_or(0) as i32;
                    tm.tm_hour = self.memory.read_u32(tmp + 8).unwrap_or(0) as i32;
                    tm.tm_mday = self.memory.read_u32(tmp + 12).unwrap_or(0) as i32;
                    tm.tm_mon = self.memory.read_u32(tmp + 16).unwrap_or(0) as i32;
                    tm.tm_year = self.memory.read_u32(tmp + 20).unwrap_or(0) as i32;
                    tm.tm_wday = self.memory.read_u32(tmp + 24).unwrap_or(0) as i32;
                    tm.tm_yday = self.memory.read_u32(tmp + 28).unwrap_or(0) as i32;
                    tm.tm_isdst = self.memory.read_u32(tmp + 32).unwrap_or(0) as i32;
                    let t = unsafe { libc::mktime(&mut tm) };
                    let _ = self.memory.write_u32(tmp + 24, tm.tm_wday as u32);
                    let _ = self.memory.write_u32(tmp + 28, tm.tm_yday as u32);
                    let _ = self.memory.write_u32(tmp + 32, tm.tm_isdst as u32);
                    cpu.set_x(0, t as u64);
                }
            }
            "strftime" | "strftime_l" => {
                let buf = gpr[0];
                let max = (gpr[1] as usize).min(4096);
                let fmt_p = gpr[2];
                let tmp = gpr[3];
                if buf == 0 || max == 0 || fmt_p == 0 || tmp == 0 {
                    if buf != 0 && max > 0 { let _ = self.memory.write_u8(buf, 0); }
                    cpu.set_x(0, 0);
                } else {
                    let fmt = self.read_guest_cstr(fmt_p, 256);
                    let fmt_c = std::ffi::CString::new(fmt).unwrap_or_default();
                    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
                    tm.tm_sec = self.memory.read_u32(tmp).unwrap_or(0) as i32;
                    tm.tm_min = self.memory.read_u32(tmp + 4).unwrap_or(0) as i32;
                    tm.tm_hour = self.memory.read_u32(tmp + 8).unwrap_or(0) as i32;
                    tm.tm_mday = self.memory.read_u32(tmp + 12).unwrap_or(0) as i32;
                    tm.tm_mon = self.memory.read_u32(tmp + 16).unwrap_or(0) as i32;
                    tm.tm_year = self.memory.read_u32(tmp + 20).unwrap_or(0) as i32;
                    tm.tm_wday = self.memory.read_u32(tmp + 24).unwrap_or(0) as i32;
                    tm.tm_yday = self.memory.read_u32(tmp + 28).unwrap_or(0) as i32;
                    tm.tm_isdst = self.memory.read_u32(tmp + 32).unwrap_or(0) as i32;
                    tm.tm_gmtoff = self.memory.read_u64(tmp + 40).unwrap_or(0) as libc::c_long;
                    let mut out = vec![0u8; max];
                    let n = unsafe { libc::strftime(out.as_mut_ptr() as *mut libc::c_char, max, fmt_c.as_ptr(), &tm) };
                    if n > 0 {
                        let _ = self.memory.write_bytes(buf, &out[..n + 1]);
                    } else {
                        let _ = self.memory.write_u8(buf, 0);
                    }
                    cpu.set_x(0, n as u64);
                }
            }
            "statfs" | "statvfs" => {
                let buf = gpr[1];
                if buf != 0 {
                    let _ = self.memory.write_bytes(buf, &[0u8; 120]);
                }
                cpu.set_x(0, 0);
            }
            "readlink" | "ioctl" | "recvmsg" | "sendmsg" | "sendfile" | "select" => {
                let _ = self.memory.write_u32(self.errno_addr, 38); // ENOSYS
                cpu.set_x(0, (-1i64) as u64);
            }
            "fdopen" | "fdopendir" => {
                let _ = self.memory.write_u32(self.errno_addr, 38); // ENOSYS
                cpu.set_x(0, 0);
            }
            "longjmp" => {
                return Err("guest longjmp not supported".to_string());
            }
            "ldexpf" | "scalbnf" => {
                let x = f32::from_bits(vec[0] as u32);
                let exp = gpr[0] as i32;
                let r = x * 2.0_f32.powi(exp);
                cpu.set_v_s(0, r.to_bits());
            }
            "log10" => {
                let x = f64::from_bits(vec[0] as u64);
                cpu.set_v_d(0, x.log10().to_bits());
            }
            "log10f" => {
                let x = f32::from_bits(vec[0] as u32);
                cpu.set_v_s(0, x.log10().to_bits());
            }
            "log2" => {
                let x = f64::from_bits(vec[0] as u64);
                cpu.set_v_d(0, x.log2().to_bits());
            }
            "modf" => {
                let x = f64::from_bits(vec[0] as u64);
                let iptr = gpr[0];
                let ipart = x.trunc();
                let frac = x - ipart;
                if iptr != 0 {
                    let _ = self.memory.write_u64(iptr, ipart.to_bits());
                }
                cpu.set_v_d(0, frac.to_bits());
            }
            "modff" => {
                let x = f32::from_bits(vec[0] as u32);
                let iptr = gpr[0];
                let ipart = x.trunc();
                let frac = x - ipart;
                if iptr != 0 {
                    let _ = self.memory.write_u32(iptr, ipart.to_bits());
                }
                cpu.set_v_s(0, frac.to_bits());
            }
            "time" => {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                if gpr[0] != 0 {
                    let _ = self.memory.write_u64(gpr[0], secs);
                }
                cpu.set_x(0, secs);
            }
            "strerror_r" => {
                let buf = gpr[1];
                let buflen = gpr[2] as usize;
                let msg = format!("error {}\0", gpr[0] as i32);
                if buf != 0 && buflen > 0 {
                    let n = msg.len().min(buflen);
                    let _ = self.memory.write_bytes(buf, &msg.as_bytes()[..n]);
                    if n == buflen {
                        let _ = self.memory.write_u8(buf + (buflen - 1) as u64, 0);
                    }
                }
                cpu.set_x(0, 0);
            }
            "sigsetjmp" | "setjmp" | "_setjmp" => cpu.set_x(0, 0),
            "__ctype_get_mb_cur_max" => cpu.set_x(0, 1),
            "gettid" => cpu.set_x(0, self.current_tid + 1000),
            "getpid" => cpu.set_x(0, std::process::id() as u64),
            "getenv" => {
                let key = self.read_guest_cstr(arg(0, cpu), 256);
                let val = self.env_vars.get(&key).cloned().or_else(|| std::env::var(&key).ok());
                if let Some(val) = val {
                    let addr = self.alloc_guest(val.len() as u64 + 1, 1)?;
                    let _ = self.memory.write_bytes(addr, val.as_bytes());
                    cpu.set_x(0, addr);
                } else {
                    cpu.set_x(0, 0);
                }
            }
            "getcwd" => {
                let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
                let bytes = cwd.as_bytes();
                let len = arg(1, cpu) as usize;
                if len > bytes.len() {
                    let _ = self.memory.write_bytes(arg(0, cpu), bytes);
                    let _ = self.memory.write_u8(arg(0, cpu) + bytes.len() as u64, 0);
                    cpu.set_x(0, arg(0, cpu));
                } else {
                    cpu.set_x(0, 0);
                }
            }
            "getauxval" => {
                let t = arg(0, cpu);
                let v = match t { 16 => 0x3, 26 => 0, 6 => 4096, _ => 0 };
                cpu.set_x(0, v);
            }
            "abort" | "__stack_chk_fail" => {
                return Err(format!("guest called {name}"));
            }
            "__cxa_throw" | "__cxa_rethrow" => {
                return Err(format!("guest C++ exception via {name}"));
            }
            "__cxa_allocate_exception" => {
                let addr = self.alloc_guest(arg(0, cpu), 16)?;
                cpu.set_x(0, addr);
            }
            "__cxa_free_exception" | "__cxa_begin_catch" => cpu.set_x(0, arg(0, cpu)),
            "__cxa_pure_virtual" => return Err("__cxa_pure_virtual".into()),
            "getentropy" => {
                let len = arg(1, cpu) as usize;
                let bytes = vec![0x5au8; len];
                let _ = self.memory.write_bytes(arg(0, cpu), &bytes);
                cpu.set_x(0, 0);
            }
            "dlopen" => {
                let path = self.read_guest_cstr(gpr[0], 4096);
                let existing = self.modules.iter().position(|m| {
                    !m.unloaded && (m.path == path || m.path.ends_with(&path) || path.ends_with(&m.path)
                        || m.loaded.soname.as_deref().is_some_and(|s| path.ends_with(s)))
                });
                if let Some(handle) = self.ensure_host_lib(&path) {
                    cpu.set_x(0, handle);
                    return Ok(());
                }
                let index = match existing {
                    Some(i) => i,
                    None => {
                        match self.load_module(&path, gpr[1] as i32) {
                            Ok(()) => self.modules.len() - 1,
                            Err(e) => {
                                self.warn_once(format!("dlopen({path}) failed: {e}"));
                                cpu.set_x(0, 0);
                                return Ok(());
                            }
                        }
                    }
                };
                cpu.set_x(0, (index + 1) as u64);
            }
            "dlsym" => {
                let handle = gpr[0];
                let name = self.read_guest_cstr(gpr[1], 1024);
                if self.host_libs.contains_key(&handle) {
                    let known = crate::gl_signatures::gl_signature(&name).is_some()
                        || host_dlsym(&name).is_some()
                        || host_egl_get_proc_address(&name).is_some()
                        || name.starts_with("AAsset")
                        || name.starts_with("ANativeWindow_")
                        || name.starts_with("AConfiguration_")
                        || name.starts_with("ALooper_")
                        || name.starts_with("AChoreographer_");
                    cpu.set_x(0, if known { self.import_stub(&name) } else { 0 });
                    return Ok(());
                }
                let index = if handle == 0 { None } else { Some(handle as usize - 1) };
                let mut found = None;
                if let Some(i) = index {
                    found = self.module_symbol(i, &name);
                } else {
                    for m in 0..self.modules.len() {
                        if let Some(addr) = self.module_symbol(m, &name) {
                            found = Some(addr);
                            break;
                        }
                    }
                }
                if found.is_none() {
                    self.warn_once(format!("dlsym({name}) not found"));
                }
                cpu.set_x(0, found.unwrap_or(0));
            }
            "strlcpy" => {
                let dst = gpr[0];
                let src = self.read_guest_cstr(gpr[1], 4096);
                let size = gpr[2] as usize;
                if size > 0 {
                    let mut bytes = src.as_bytes().to_vec();
                    if bytes.len() >= size { bytes.truncate(size - 1); }
                    bytes.push(0);
                    let _ = self.memory.write_bytes(dst, &bytes);
                }
                cpu.set_x(0, src.len() as u64);
            }
            "dlclose" | "dl_iterate_phdr" => cpu.set_x(0, 0),
            "strrchr" => {
                let ptr = gpr[0];
                let c = gpr[1] as u8;
                let mut found = 0u64;
                for i in 0u64..(1 << 20) {
                    let Ok(b) = self.memory.read_u8(ptr.wrapping_add(i)) else { break; };
                    if b == c { found = ptr.wrapping_add(i); }
                    if b == 0 { break; }
                }
                cpu.set_x(0, found);
            }
            "strstr" => {
                let hay = self.read_guest_cstr(gpr[0], 1 << 20);
                let needle = self.read_guest_cstr(gpr[1], 4096);
                let found = hay.find(&needle).map(|i| gpr[0] + i as u64).unwrap_or(0);
                cpu.set_x(0, found);
            }
            "dlerror" => {
                let addr = self.alloc_guest(1, 1)?;
                let _ = self.memory.write_u8(addr, 0);
                cpu.set_x(0, addr);
            }
            "pthread_create" => {
                let out_ptr = gpr[0];
                let entry = gpr[2];
                let thread_arg = gpr[3];
                let (_tid, handle) = self.create_guest_thread(entry, thread_arg, None)?;
                if out_ptr != 0 {
                    let _ = self.memory.write_u64(out_ptr, handle);
                }
                cpu.set_x(0, 0);
            }
            "pthread_exit" => {
                cpu.set_x(0, gpr[0]);
                cpu.set_x(30, SENTINEL);
                cpu.pc = SENTINEL;
            }
            "pthread_self" => {
                let handle = if self.current_tid == 1 {
                    0x7000_0000_0000u64 | 1
                } else {
                    self.guest_threads.get(&self.current_tid).map(|t| t.handle).unwrap_or(0x7000_0000_0000u64 | self.current_tid)
                };
                cpu.set_x(0, handle);
            }
            "pthread_equal" => {
                cpu.set_x(0, if gpr[0] == gpr[1] { 1 } else { 0 });
            }
            "pthread_getspecific" => {
                let key = gpr[0] as u32;
                let tid = self.current_tid;
                let v = self.pthread_keys.get(&key).and_then(|m| m.get(&tid)).copied().unwrap_or(0);
                cpu.set_x(0, v);
            }
            "pthread_join" => {
                let handle = gpr[0];
                let retval_ptr = gpr[1];
                if multicore_enabled() {
                    if let Some(rv) = self.shared_sync.join_thread(handle) {
                        if retval_ptr != 0 {
                            let _ = self.memory.write_u64(retval_ptr, rv);
                        }
                        cpu.set_x(0, 0);
                        return Ok(());
                    }
                }
                let found = self.guest_threads.iter().find(|(_, t)| t.handle == handle).map(|(tid, t)| (*tid, t.done, t.retval));
                match found {
                    None => {
                        cpu.set_x(0, 3); // ESRCH
                    }
                    Some((target_tid, true, rv)) => {
                        if retval_ptr != 0 {
                            let _ = self.memory.write_u64(retval_ptr, rv);
                        }
                        self.guest_threads.remove(&target_tid);
                        cpu.set_x(0, 0);
                    }
                    Some((target_tid, false, _)) => {
                        self.set_blocked_current(BlockedState::Join(target_tid, retval_ptr));
                        cpu.set_x(0, 0);
                    }
                }
            }
            "pthread_detach" => {
                let handle = gpr[0];
                if let Some(t) = self.guest_threads.values_mut().find(|t| t.handle == handle) {
                    t.detached = true;
                }
                cpu.set_x(0, 0);
            }
            "ANativeWindow_fromSurface" => {
                let win = self.alloc_guest(0x100, 16)?;
                cpu.set_x(0, win);
            }
            "ANativeWindow_acquire" | "ANativeWindow_release" => cpu.set_x(0, 0),
            "ANativeWindow_setBuffersGeometry" | "ANativeWindow_setBuffersTransform"
            | "ANativeWindow_setBuffersDataSpace" | "ANativeWindow_unlockAndPost" => {
                cpu.set_x(0, 0);
            }
            "ANativeWindow_getWidth" => {
                let w: u64 = std::env::var("PENGUDROID_SURFACE_W").ok().and_then(|v| v.parse().ok()).unwrap_or(1280);
                cpu.set_x(0, w);
            }
            "ANativeWindow_getHeight" => {
                let h: u64 = std::env::var("PENGUDROID_SURFACE_H").ok().and_then(|v| v.parse().ok()).unwrap_or(720);
                cpu.set_x(0, h);
            }
            "ANativeWindow_getFormat" => cpu.set_x(0, 1),
            "ANativeWindow_lock" => cpu.set_x(0, (-1i64) as u64),


            "inflateInit_" | "inflateInit2_" | "inflateInit" => {
                let strm = gpr[0];
                self.inflate_states.insert(strm, InflateState::new());
                let _ = self.memory.write_u64(strm + 56, strm);
                cpu.set_x(0, 0);
            }
            "inflate" => {
                let strm = gpr[0];
                let next_in = self.memory.read_u64(strm).unwrap_or(0);
                let avail_in = self.memory.read_u32(strm + 8).unwrap_or(0) as usize;
                let total_in = self.memory.read_u64(strm + 16).unwrap_or(0);
                let next_out = self.memory.read_u64(strm + 24).unwrap_or(0);
                let avail_out = self.memory.read_u32(strm + 32).unwrap_or(0) as usize;
                let total_out = self.memory.read_u64(strm + 40).unwrap_or(0);
                let input_chunk: Vec<u8> = if avail_in > 0 && next_in != 0 {
                    self.guest_bytes(next_in, avail_in)
                } else { Vec::new() };
                let consumed = input_chunk.len() as u64;
                let (out_chunk, finished, failed) = {
                    let st = self.inflate_states.entry(strm).or_insert_with(InflateState::new);
                    if !input_chunk.is_empty() { st.inbuf.extend_from_slice(&input_chunk); }
                    if st.out.is_none() && !st.failed {
                        match try_inflate_all(&st.inbuf) {
                            Some(out) => { st.out = Some(out); st.out_pos = 0; }
                            None => {
                                if consumed == 0 && st.inbuf.len() == st.last_try_len && !st.inbuf.is_empty() {
                                    st.failed = true;
                                }
                                st.last_try_len = st.inbuf.len();
                            }
                        }
                    }
                    let mut chunk: Vec<u8> = Vec::new();
                    let mut fin = false;
                    if let Some(out) = &st.out {
                        let n = avail_out.min(out.len().saturating_sub(st.out_pos));
                        chunk = out[st.out_pos..st.out_pos + n].to_vec();
                        st.out_pos += n;
                        fin = st.out_pos >= out.len();
                    }
                    (chunk, fin, st.failed)
                };
                let produced = out_chunk.len() as u64;
                if produced > 0 && next_out != 0 {
                    let _ = self.memory.write_bytes(next_out, &out_chunk);
                }
                let _ = self.memory.write_u64(strm, next_in.wrapping_add(consumed));
                let _ = self.memory.write_u32(strm + 8, 0);
                let _ = self.memory.write_u64(strm + 16, total_in.wrapping_add(consumed));
                let _ = self.memory.write_u64(strm + 24, next_out.wrapping_add(produced));
                let _ = self.memory.write_u32(strm + 32, (avail_out as u64).saturating_sub(produced) as u32);
                let _ = self.memory.write_u64(strm + 40, total_out.wrapping_add(produced));
                let res: i64 = if failed { -3 } else if finished { 1 } else { 0 };
                cpu.set_x(0, res as u64);
            }
            "inflateEnd" => {
                self.inflate_states.remove(&gpr[0]);
                cpu.set_x(0, 0);
            }
            "inflateReset" | "inflateReset2" => {
                self.inflate_states.insert(gpr[0], InflateState::new());
                cpu.set_x(0, 0);
            }
            "inflateSync" | "inflateSyncPoint" => cpu.set_x(0, 0),
            "deflateInit_" | "deflateInit2_" | "deflateInit" => {
                let strm = gpr[0];
                self.deflate_states.insert(strm, InflateState::new());
                let _ = self.memory.write_u64(strm + 56, strm);
                cpu.set_x(0, 0);
            }
            "deflate" => {
                let strm = gpr[0];
                let flush = gpr[1] as i32;
                let next_in = self.memory.read_u64(strm).unwrap_or(0);
                let avail_in = self.memory.read_u32(strm + 8).unwrap_or(0) as usize;
                let total_in = self.memory.read_u64(strm + 16).unwrap_or(0);
                let next_out = self.memory.read_u64(strm + 24).unwrap_or(0);
                let avail_out = self.memory.read_u32(strm + 32).unwrap_or(0) as usize;
                let total_out = self.memory.read_u64(strm + 40).unwrap_or(0);
                let input_chunk: Vec<u8> = if avail_in > 0 && next_in != 0 {
                    self.guest_bytes(next_in, avail_in)
                } else { Vec::new() };
                let consumed = input_chunk.len() as u64;
                let (out_chunk, finished) = {
                    let st = self.deflate_states.entry(strm).or_insert_with(InflateState::new);
                    if !input_chunk.is_empty() { st.inbuf.extend_from_slice(&input_chunk); }
                    if st.out.is_none() && flush == 4 {
                        let data = std::mem::take(&mut st.inbuf);
                        st.out = Some(miniz_oxide::deflate::compress_to_vec_zlib(&data, 6));
                        st.out_pos = 0;
                    }
                    let mut chunk: Vec<u8> = Vec::new();
                    let mut fin = false;
                    if let Some(out) = &st.out {
                        let n = avail_out.min(out.len().saturating_sub(st.out_pos));
                        chunk = out[st.out_pos..st.out_pos + n].to_vec();
                        st.out_pos += n;
                        fin = st.out_pos >= out.len();
                    }
                    (chunk, fin)
                };
                let produced = out_chunk.len() as u64;
                if produced > 0 && next_out != 0 {
                    let _ = self.memory.write_bytes(next_out, &out_chunk);
                }
                let _ = self.memory.write_u64(strm, next_in.wrapping_add(consumed));
                let _ = self.memory.write_u32(strm + 8, 0);
                let _ = self.memory.write_u64(strm + 16, total_in.wrapping_add(consumed));
                let _ = self.memory.write_u64(strm + 24, next_out.wrapping_add(produced));
                let _ = self.memory.write_u32(strm + 32, (avail_out as u64).saturating_sub(produced) as u32);
                let _ = self.memory.write_u64(strm + 40, total_out.wrapping_add(produced));
                cpu.set_x(0, if finished { 1 } else { 0 });
            }
            "deflateEnd" => {
                self.deflate_states.remove(&gpr[0]);
                cpu.set_x(0, 0);
            }
            "deflateReset" => {
                self.deflate_states.insert(gpr[0], InflateState::new());
                cpu.set_x(0, 0);
            }
            "uncompress" | "uncompress2" => {
                let dest = gpr[0];
                let dest_len_p = gpr[1];
                let src = gpr[2];
                let src_len = gpr[3] as usize;
                let data = self.guest_bytes(src, src_len);
                match try_inflate_all(&data) {
                    Some(out) => {
                        let cap = if dest_len_p != 0 { self.memory.read_u64(dest_len_p).unwrap_or(0) as usize } else { out.len() };
                        let n = cap.min(out.len());
                        let _ = self.memory.write_bytes(dest, &out[..n]);
                        if dest_len_p != 0 { let _ = self.memory.write_u64(dest_len_p, n as u64); }
                        cpu.set_x(0, 0);
                    }
                    None => cpu.set_x(0, (-3i64) as u64),
                }
            }
            "compress" | "compress2" => {
                let dest = gpr[0];
                let dest_len_p = gpr[1];
                let src = gpr[2];
                let src_len = gpr[3] as usize;
                let level = if name == "compress2" { (gpr[4] as u8).min(10) } else { 6 };
                let data = self.guest_bytes(src, src_len);
                let out = miniz_oxide::deflate::compress_to_vec_zlib(&data, level);
                let cap = if dest_len_p != 0 { self.memory.read_u64(dest_len_p).unwrap_or(0) as usize } else { usize::MAX };
                if out.len() > cap {
                    cpu.set_x(0, (-5i64) as u64);
                } else {
                    let _ = self.memory.write_bytes(dest, &out);
                    if dest_len_p != 0 { let _ = self.memory.write_u64(dest_len_p, out.len() as u64); }
                    cpu.set_x(0, 0);
                }
            }
            "compressBound" => {
                let n = gpr[0] as u64;
                cpu.set_x(0, n + (n >> 3) + 1024);
            }
            "crc32" => {
                let crc = gpr[0] as u32;
                let buf = gpr[1];
                let len = gpr[2] as usize;
                let data = if buf != 0 && len > 0 { self.guest_bytes(buf, len) } else { Vec::new() };
                cpu.set_x(0, crc32_ieee(crc, &data) as u64);
            }
            "adler32" => {
                let mut a: u32 = (gpr[0] as u32) & 0xffff;
                let mut b: u32 = ((gpr[0] as u32) >> 16) & 0xffff;
                if gpr[0] == 0 { a = 1; b = 0; }
                let buf = gpr[1];
                let len = gpr[2] as usize;
                let data = if buf != 0 && len > 0 { self.guest_bytes(buf, len) } else { Vec::new() };
                for &byte in &data {
                    a = (a + byte as u32) % 65521;
                    b = (b + a) % 65521;
                }
                cpu.set_x(0, ((b << 16) | a) as u64);
            }
            "zlibVersion" | "inflateVersion" => {
                let text = "1.2.13";
                match self.alloc_guest(text.len() as u64 + 1, 1) {
                    Ok(a) => {
                        let _ = self.memory.write_bytes(a, text.as_bytes());
                        let _ = self.memory.write_u8(a + text.len() as u64, 0);
                        cpu.set_x(0, a);
                    }
                    Err(_) => cpu.set_x(0, 0),
                }
            }

            "AAssetManager_fromJava" => {
                match self.alloc_guest(16, 8) {
                    Ok(a) => cpu.set_x(0, a),
                    Err(_) => cpu.set_x(0, 0),
                }
            }
            "AAssetManager_open" => {
                let fname = self.read_guest_cstr(gpr[1], 4096);
                match self.find_asset(&fname) {
                    Some(data) => {
                        match self.alloc_guest(64, 8) {
                            Ok(a) => {
                                self.assets_map.insert(a, AssetState { data, pos: 0, buffer_guest: 0, name: fname.clone() });
                                cpu.set_x(0, a);
                            }
                            Err(_) => cpu.set_x(0, 0),
                        }
                    }
                    None => cpu.set_x(0, 0),
                }
            }
            "AAsset_read" => {
                let asset = gpr[0];
                let buf = gpr[1];
                let count = gpr[2] as usize;
                let (n, bytes) = match self.assets_map.get_mut(&asset) {
                    Some(st) => {
                        let b = st.data.read_slice(st.pos, count);
                        let n = b.len();
                        st.pos += n;
                        (n, b)
                    }
                    None => (0, Vec::new()),
                };
                if std::env::var_os("PENGUDROID_ARM64_TRACE_ASSETS").is_some() {
                    let (nm, pos_after) = self.assets_map.get(&asset).map(|st| (st.name.clone(), st.pos)).unwrap_or_default();
                    eprintln!("[asset-trace] read {nm} -> {n} pos={pos_after}");
                }
                if n > 0 { let _ = self.memory.write_bytes(buf, &bytes); }
                cpu.set_x(0, n as u64);
            }
            "AAsset_seek" | "AAsset_seek64" => {
                let asset = gpr[0];
                let offset = gpr[1] as i64;
                let whence = gpr[2] as i32;
                let res: i64 = match self.assets_map.get_mut(&asset) {
                    Some(st) => {
                        let base: i64 = match whence { 0 => 0, 1 => st.pos as i64, _ => st.data.len() as i64 };
                        let np = base + offset;
                        if np < 0 { -1 } else { st.pos = (np as usize).min(st.data.len()); np }
                    }
                    None => -1,
                };
                if trace_mb() && (offset == 35365103 || offset == 35359423) {
                    if !MB_TRACE_ARMED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        eprintln!("[mb-trace] ARMED on Assets.apf seek offset={offset}");
                    }
                }
                if std::env::var_os("PENGUDROID_ARM64_TRACE_ASSETS").is_some() {
                    let (nm, pos_after) = self.assets_map.get(&asset).map(|st| (st.name.clone(), st.pos)).unwrap_or_default();
                    eprintln!("[asset-trace] seek {nm} off={offset} whence={whence} -> pos={pos_after} res={res}");
                }
                cpu.set_x(0, res as u64);
            }
            "AAsset_close" => {
                self.assets_map.remove(&gpr[0]);
                cpu.set_x(0, 0);
            }
            "AAsset_getLength" | "AAsset_getLength64" => {
                let asset = gpr[0];
                let total = self.assets_map.get(&asset).map(|st| st.data.len() as u64).unwrap_or(0);
                cpu.set_x(0, total);
            }
            "AAsset_getRemainingLength" | "AAsset_getRemainingLength64" => {
                let asset = gpr[0];
                let remaining = self.assets_map.get(&asset).map(|st| st.data.len().saturating_sub(st.pos) as u64).unwrap_or(0);
                cpu.set_x(0, remaining);
            }
            "AAsset_getBuffer" => {
                let asset = gpr[0];
                let mut result = 0u64;
                let need_copy: Option<Vec<u8>> = match self.assets_map.get(&asset) {
                    Some(st) => {
                        if st.buffer_guest != 0 { Some(Vec::new()) } else { Some(st.data.read_all()) }
                    }
                    None => None,
                };
                if let Some(data) = need_copy {
                    if let Some(st) = self.assets_map.get(&asset) {
                        if st.buffer_guest != 0 {
                            result = st.buffer_guest;
                        } else if data.is_empty() {
                            result = 0;
                        } else if let Ok(a) = self.alloc_guest(data.len() as u64, 16) {
                            let _ = self.memory.write_bytes(a, &data);
                            if let Some(st2) = self.assets_map.get_mut(&asset) { st2.buffer_guest = a; }
                            result = a;
                        }
                    }
                }
                cpu.set_x(0, result);
            }
            "AAsset_isEnd" => {
                let asset = gpr[0];
                let end = self.assets_map.get(&asset).map(|st| st.pos >= st.data.len()).unwrap_or(true);
                cpu.set_x(0, if end { 1 } else { 0 });
            }
            "AAssetManager_openDir" => {
                let dir = self.read_guest_cstr(gpr[1], 4096);
                let prefix = if dir.is_empty() || dir == "." {
                    "assets/".to_string()
                } else {
                    format!("assets/{}/", dir.trim_start_matches('/').trim_end_matches('/'))
                };
                let mut names: Vec<(String, u8)> = Vec::new();
                let mut seen: Vec<String> = Vec::new();
                for apk in self.apk_candidates() {
                    // zip_cache borrow ends each iteration via clone
                    let entries: Vec<ZipEntryInfo> = match self.zip_cache.get(&apk) {
                        Some(v) => v.clone(),
                        None => match zip_read_central_dir(&apk) {
                            Some(v) => { self.zip_cache.insert(apk.clone(), v.clone()); v }
                            None => continue,
                        },
                    };
                    for e in &entries {
                        if let Some(rest) = e.name.strip_prefix(&prefix) {
                            if rest.is_empty() { continue; }
                            let (first, is_dir) = match rest.find('/') {
                                Some(idx) => (&rest[..idx], true),
                                None => (rest, false),
                            };
                            if !seen.iter().any(|x| x == first) {
                                seen.push(first.to_string());
                                names.push((first.to_string(), if is_dir { 4 } else { 8 }));
                            }
                        }
                    }
                }
                names.sort();
                match self.alloc_guest(64, 8) {
                    Ok(a) => {
                        let buf = self.alloc_guest(512, 8).unwrap_or(0);
                        self.asset_dirs.insert(a, AssetDirState { names, pos: 0, buffer_guest: buf });
                        cpu.set_x(0, a);
                    }
                    Err(_) => cpu.set_x(0, 0),
                }
            }
            "AAssetDir_readNextFile" => {
                let dirp = gpr[0];
                let buf = gpr[1];
                let buf_size = gpr[2] as usize;
                let mut result = 0u64;
                let mut entry_name: Option<String> = None;
                if let Some(st) = self.asset_dirs.get_mut(&dirp) {
                    if st.pos < st.names.len() {
                        entry_name = Some(st.names[st.pos].0.clone());
                        st.pos += 1;
                    }
                }
                if let Some(name) = entry_name {
                    let bytes = name.as_bytes();
                    let n = bytes.len().min(buf_size.saturating_sub(1));
                    if buf != 0 && buf_size > 0 {
                        let _ = self.memory.write_bytes(buf, &bytes[..n]);
                        let _ = self.memory.write_u8(buf + n as u64, 0);
                    }
                    result = 1;
                }
                cpu.set_x(0, result);
            }
            "AAssetDir_close" => {
                self.asset_dirs.remove(&gpr[0]);
                cpu.set_x(0, 0);
            }
            "open" | "__open_2" | "__open_chk" => {
                let path = self.read_guest_cstr(gpr[0], 4096);
                let fd = self.open_guest_path(&path, gpr[1] as i64);
                cpu.set_x(0, fd as u64);
            }
            "openat" => {
                let path = self.read_guest_cstr(gpr[1], 4096);
                let fd = self.open_guest_path(&path, gpr[2] as i64);
                cpu.set_x(0, fd as u64);
            }
            "close" => {
                let fd = gpr[0] as i32;
                if trace_mb() && fd >= 72 {
                    eprintln!("[net-trace] close(fd={fd})");
                }
                if self.files.remove(&fd).is_some() {
                    self.file_eof.remove(&fd);
                    cpu.set_x(0, 0);
                } else if fd >= 0 && fd < 3 {
                    cpu.set_x(0, 0);
                } else {
                    let _ = self.memory.write_u32(self.errno_addr, 9);
                    cpu.set_x(0, (-1i64) as u64);
                }
            }
            "read" | "__read_chk" => {
                let fd = gpr[0] as i32;
                let bufp = gpr[1];
                let count = (gpr[2] as usize).min(64 << 20);
                let mut data = vec![0u8; count];
                let mut done = 0usize;
                let mut err_code: Option<i32> = None;
                let mut saw_eof = false;
                if fd >= 64 {
                    if let Some(f) = self.files.get_mut(&fd) {
                        match f.read(&mut data[..count]) {
                            Ok(0) => saw_eof = true,
                            Ok(n) => done = n,
                            Err(e) => err_code = e.raw_os_error(),
                        }
                    } else {
                        err_code = Some(9); // EBADF
                    }
                } else if fd == 0 {
                    let mut stdin = std::io::stdin().lock();
                    match stdin.read(&mut data[..count]) {
                        Ok(0) => saw_eof = true,
                        Ok(n) => done = n,
                        Err(e) => err_code = e.raw_os_error(),
                    }
                } else {
                    err_code = Some(9);
                }
                if trace_mb() && fd >= 72 {
                    eprintln!("[net-trace] read(fd={fd}, len={count}) -> done={done} eof={saw_eof} err={err_code:?}");
                }
                if fd >= 64 && saw_eof { self.file_eof.insert(fd); }
                if let Some(e) = err_code {
                    let _ = self.memory.write_u32(self.errno_addr, e as u32);
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    if done > 0 { let _ = self.memory.write_bytes(bufp, &data[..done]); }
                    cpu.set_x(0, done as u64);
                }
            }
            "write" | "__write_chk" => {
                let fd = gpr[0] as i32;
                let bufp = gpr[1];
                let count = (gpr[2] as usize).min(64 << 20);
                let bytes = self.memory.read_slice(bufp, count).unwrap_or_default();
                let mut written = 0usize;
                let mut err_code: Option<i32> = None;
                if fd >= 64 {
                    if let Some(f) = self.files.get_mut(&fd) {
                        match f.write(&bytes) {
                            Ok(n) => written = n,
                            Err(e) => err_code = e.raw_os_error(),
                        }
                    } else {
                        err_code = Some(9);
                    }
                } else if fd == 2 {
                    match std::io::stderr().write(&bytes) {
                        Ok(n) => written = n,
                        Err(e) => err_code = e.raw_os_error(),
                    }
                } else if fd == 1 {
                    match std::io::stdout().write(&bytes) {
                        Ok(n) => written = n,
                        Err(e) => err_code = e.raw_os_error(),
                    }
                } else {
                    err_code = Some(9);
                }
                if trace_mb() && fd >= 72 {
                    if count == 7 && bytes.len() == 7 {
                        eprintln!("[net-trace] write(fd={fd}, len={count}) -> {written} err={err_code:?} bytes={:02x?}", &bytes[..]);
                    } else {
                        eprintln!("[net-trace] write(fd={fd}, len={count}) -> {written} err={err_code:?}");
                    }
                }
                if let Some(e) = err_code {
                    let _ = self.memory.write_u32(self.errno_addr, e as u32);
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    cpu.set_x(0, written as u64);
                }
            }
            "pread" | "__pread_chk" | "pread64" => {
                let fd = gpr[0] as i32;
                let bufp = gpr[1];
                let count = (gpr[2] as usize).min(64 << 20);
                let offset = gpr[3] as i64;
                let mut data = vec![0u8; count];
                let mut done = 0usize;
                if fd >= 64 {
                    if let Some(f) = self.files.get_mut(&fd) {
                        let saved = f.stream_position().unwrap_or(0);
                        if f.seek(SeekFrom::Start(offset.max(0) as u64)).is_ok() {
                            while done < count {
                                match f.read(&mut data[done..count]) {
                                    Ok(0) => break,
                                    Ok(n) => done += n,
                                    Err(_) => break,
                                }
                            }
                        }
                        let _ = f.seek(SeekFrom::Start(saved));
                    }
                }
                if done > 0 { let _ = self.memory.write_bytes(bufp, &data[..done]); }
                cpu.set_x(0, done as u64);
            }
            "pwrite" | "pwrite64" => {
                let fd = gpr[0] as i32;
                let bufp = gpr[1];
                let count = (gpr[2] as usize).min(64 << 20);
                let offset = gpr[3] as i64;
                let bytes = self.memory.read_slice(bufp, count).unwrap_or_default();
                if fd >= 64 {
                    if let Some(f) = self.files.get_mut(&fd) {
                        let saved = f.stream_position().unwrap_or(0);
                        let _ = f.seek(SeekFrom::Start(offset.max(0) as u64));
                        let _ = f.write_all(&bytes);
                        let _ = f.seek(SeekFrom::Start(saved));
                    }
                }
                cpu.set_x(0, bytes.len() as u64);
            }
            "lseek" => {
                let fd = gpr[0] as i32;
                let off = gpr[1] as i64;
                let whence = gpr[2] as i32;
                let mut res: i64 = -29;
                if fd >= 64 {
                    if let Some(f) = self.files.get_mut(&fd) {
                        let pos = match whence { 0 => SeekFrom::Start(off.max(0) as u64), 1 => SeekFrom::Current(off), _ => SeekFrom::End(off) };
                        res = match f.seek(pos) { Ok(p) => p as i64, Err(_) => -22 };
                    } else { res = -9; }
                }
                if res < 0 { let _ = self.memory.write_u32(self.errno_addr, (-res) as u32); }
                cpu.set_x(0, res as u64);
            }
            "dup" => {
                let fd = gpr[0] as i32;
                let mut res: i64 = -9;
                if fd >= 0 && fd < 3 { res = fd as i64; }
                else if let Some(f) = self.files.get(&fd) {
                    if let Ok(clone) = f.try_clone() {
                        let nfd = self.next_fd;
                        self.next_fd += 1;
                        self.files.insert(nfd, clone);
                        res = nfd as i64;
                    }
                }
                cpu.set_x(0, res as u64);
            }
            "dup2" | "dup3" => {
                let old = gpr[0] as i32;
                let newfd = gpr[1] as i32;
                let mut res: i64 = -9;
                if old >= 0 && old < 3 {
                    self.files.remove(&newfd);
                    res = newfd as i64;
                } else if let Some(f) = self.files.get(&old) {
                    if let Ok(clone) = f.try_clone() {
                        self.files.insert(newfd, clone);
                        res = newfd as i64;
                    }
                }
                cpu.set_x(0, res as u64);
            }
            "fcntl" => {
                let fd = gpr[0] as i32;
                let cmd = gpr[1] as i32;
                let valid = (fd >= 0 && fd < 3) || self.files.contains_key(&fd);
                let mut res: i64 = if valid { 0 } else { -9 };
                if valid && (cmd == 0 || cmd == 1030) {
                    let minfd = (gpr[2] as i32).max(64);
                    if fd >= 64 {
                        if let Some(f) = self.files.get(&fd) {
                            if let Ok(clone) = f.try_clone() {
                                let nfd = if minfd >= self.next_fd { minfd } else { self.next_fd };
                                self.next_fd = nfd + 1;
                                self.files.insert(nfd, clone);
                                res = nfd as i64;
                            }
                        }
                    } else {
                        res = minfd as i64;
                    }
                } else if valid && fd >= 64 && matches!(cmd, libc::F_GETFD | libc::F_SETFD | libc::F_GETFL | libc::F_SETFL) {
                    let hfd = self.host_fd_of(fd);
                    if hfd >= 0 {
                        let r = unsafe { libc::fcntl(hfd, cmd, gpr[2] as libc::c_int) };
                        if r < 0 {
                            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(22);
                            let _ = self.memory.write_u32(self.errno_addr, e as u32);
                            res = -1;
                        } else {
                            res = r as i64;
                        }
                    }
                }
                cpu.set_x(0, res as u64);
            }
            "access" | "faccessat" => {
                let (path, _mode) = if name == "access" {
                    (self.read_guest_cstr(gpr[0], 4096), gpr[1])
                } else {
                    (self.read_guest_cstr(gpr[1], 4096), gpr[2])
                };
                let cand = self.resolve_guest_path(&path, false);
                if cand.exists() { cpu.set_x(0, 0); }
                else {
                    let _ = self.memory.write_u32(self.errno_addr, 2);
                    cpu.set_x(0, (-1i64) as u64);
                }
            }
            "stat" | "__xstat" | "lstat" | "__lxstat" => {
                let path = self.read_guest_cstr(gpr[0], 4096);
                let buf = gpr[1];
                let cand = self.resolve_guest_path(&path, false);
                let md = if name.contains("lstat") || name.contains("lxstat") {
                    std::fs::symlink_metadata(&cand)
                } else {
                    std::fs::metadata(&cand)
                };
                match md {
                    Ok(md) => { self.fill_stat_buf(buf, &md); cpu.set_x(0, 0); }
                    Err(_) => {
                        let _ = self.memory.write_u32(self.errno_addr, 2);
                        cpu.set_x(0, (-1i64) as u64);
                    }
                }
            }
            "fstat" | "__fxstat" => {
                let fd = gpr[0] as i32;
                let buf = gpr[1];
                let md = if fd >= 64 {
                    self.files.get(&fd).and_then(|f| f.metadata().ok())
                } else { None };
                match md {
                    Some(md) => { self.fill_stat_buf(buf, &md); cpu.set_x(0, 0); }
                    None if fd >= 0 && fd < 3 => {
                        let mut b = vec![0u8; 128];
                        let mode: u32 = 0o020666;
                        b[16..20].copy_from_slice(&mode.to_le_bytes());
                        let _ = self.memory.write_bytes(buf, &b);
                        cpu.set_x(0, 0);
                    }
                    None => {
                        let _ = self.memory.write_u32(self.errno_addr, 9);
                        cpu.set_x(0, (-1i64) as u64);
                    }
                }
            }
            "mkdir" | "mkdirat" => {
                let path = if name == "mkdir" { self.read_guest_cstr(gpr[0], 4096) } else { self.read_guest_cstr(gpr[1], 4096) };
                let cand = self.resolve_guest_path(&path, true);
                match std::fs::create_dir(&cand) {
                    Ok(()) => cpu.set_x(0, 0),
                    Err(_) => {
                        let _ = self.memory.write_u32(self.errno_addr, 17);
                        cpu.set_x(0, (-1i64) as u64);
                    }
                }
            }
            "unlink" | "remove" => {
                let path = self.read_guest_cstr(gpr[0], 4096);
                let cand = self.resolve_guest_path(&path, false);
                let r = std::fs::remove_file(&cand).or_else(|_| std::fs::remove_dir(&cand));
                match r {
                    Ok(()) => cpu.set_x(0, 0),
                    Err(_) => {
                        let _ = self.memory.write_u32(self.errno_addr, 2);
                        cpu.set_x(0, (-1i64) as u64);
                    }
                }
            }
            "rmdir" => {
                let path = self.read_guest_cstr(gpr[0], 4096);
                let cand = self.resolve_guest_path(&path, false);
                match std::fs::remove_dir(&cand) {
                    Ok(()) => cpu.set_x(0, 0),
                    Err(_) => { cpu.set_x(0, (-1i64) as u64); }
                }
            }
            "rename" => {
                let oldp = self.read_guest_cstr(gpr[0], 4096);
                let newp = self.read_guest_cstr(gpr[1], 4096);
                let oldc = self.resolve_guest_path(&oldp, false);
                let newc = self.resolve_guest_path(&newp, true);
                if let Some(parent) = newc.parent() { let _ = std::fs::create_dir_all(parent); }
                match std::fs::rename(&oldc, &newc) {
                    Ok(()) => cpu.set_x(0, 0),
                    Err(_) => { cpu.set_x(0, (-1i64) as u64); }
                }
            }
            "truncate" => {
                let path = self.read_guest_cstr(gpr[0], 4096);
                let len = gpr[1];
                let cand = self.resolve_guest_path(&path, true);
                match std::fs::OpenOptions::new().write(true).open(&cand) {
                    Ok(f) => { let _ = f.set_len(len); cpu.set_x(0, 0); }
                    Err(_) => { cpu.set_x(0, (-1i64) as u64); }
                }
            }
            "ftruncate" => {
                let fd = gpr[0] as i32;
                let len = gpr[1];
                let mut res: i64 = -9;
                if let Some(f) = self.files.get(&fd) {
                    let _ = f.set_len(len);
                    res = 0;
                }
                cpu.set_x(0, res as u64);
            }
            "opendir" => {
                let path = self.read_guest_cstr(gpr[0], 4096);
                let cand = self.resolve_guest_path(&path, false);
                match std::fs::read_dir(&cand) {
                    Ok(rd) => {
                        let mut names: Vec<(String, u8)> = rd.flatten().map(|e| {
                            let ty = e.file_type().map(|t| if t.is_dir() { 4u8 } else if t.is_symlink() { 10u8 } else { 8u8 }).unwrap_or(0);
                            (e.file_name().to_string_lossy().into_owned(), ty)
                        }).collect();
                        names.sort();
                        match self.alloc_guest(64, 8) {
                            Ok(a) => {
                                let buf = self.alloc_guest(512, 8).unwrap_or(0);
                                self.asset_dirs.insert(a, AssetDirState { names, pos: 0, buffer_guest: buf });
                                cpu.set_x(0, a);
                            }
                            Err(_) => cpu.set_x(0, 0),
                        }
                    }
                    Err(_) => {
                        let _ = self.memory.write_u32(self.errno_addr, 2);
                        cpu.set_x(0, 0);
                    }
                }
            }
            "readdir" => {
                let dirp = gpr[0];
                let mut result = 0u64;
                let mut entry: Option<(String, u8, usize)> = None;
                let buffer_guest = self.asset_dirs.get(&dirp).map(|st| st.buffer_guest).unwrap_or(0);
                if let Some(st) = self.asset_dirs.get_mut(&dirp) {
                    if st.pos < st.names.len() {
                        let (n, t) = st.names[st.pos].clone();
                        entry = Some((n, t, st.pos));
                        st.pos += 1;
                    }
                }
                if let (Some((name, ty, idx)), buf) = (entry, buffer_guest) {
                    if buf != 0 {
                        let mut rec = vec![0u8; 512];
                        rec[0..8].copy_from_slice(&1u64.to_le_bytes());
                        rec[8..16].copy_from_slice(&(idx as u64).to_le_bytes());
                        let reclen = (19 + name.len() + 1) as u16;
                        rec[16..18].copy_from_slice(&reclen.to_le_bytes());
                        rec[18] = ty;
                        rec[19..19 + name.len()].copy_from_slice(name.as_bytes());
                        let _ = self.memory.write_bytes(buf, &rec);
                        result = buf;
                    }
                }
                cpu.set_x(0, result);
            }
            "closedir" => {
                self.asset_dirs.remove(&gpr[0]);
                cpu.set_x(0, 0);
            }
            "rewinddir" => {
                if let Some(st) = self.asset_dirs.get_mut(&gpr[0]) { st.pos = 0; }
                cpu.set_x(0, 0);
            }
            "seekdir" => {
                if let Some(st) = self.asset_dirs.get_mut(&gpr[0]) { st.pos = gpr[1] as usize; }
                cpu.set_x(0, 0);
            }
            "telldir" => {
                let pos = self.asset_dirs.get(&gpr[0]).map(|st| st.pos as u64).unwrap_or(0);
                cpu.set_x(0, pos);
            }

            "ALooper_prepare" | "ALooper_forThread" => {
                // Match Android's Looper::prepare / getForThread: return a non-null per-thread handle.
                let looper = 0x0A10_0000u64 | (self.current_tid & 0xFFFF);
                cpu.set_x(0, looper);
            }
            "ALooper_pollOnce" | "ALooper_pollAll" => {
                // ALOOPER_POLL_TIMEOUT (-3): no pending fd/event callbacks.
                cpu.set_x(0, (-3i64) as u64);
            }
            "ALooper_acquire" | "ALooper_release" | "ALooper_removeFd" | "ALooper_wake" => {
                cpu.set_x(0, 0);
            }
            "ALooper_addFd" => {
                cpu.set_x(0, 1); // success (1)
            }
            "AAsset_isAllocated" => {
                cpu.set_x(0, 0);
            }
            "AAsset_openFileDescriptor" | "AAsset_openFileDescriptor64" => {
                cpu.set_x(0, (-1i64) as u64); // compressed / non-direct fd
            }
            "ASensorManager_getInstance" | "ASensorManager_getInstanceForPackage"
            | "ASensorManager_createEventQueue" | "ASensorManager_destroyEventQueue"
            | "ASensorManager_getSensorList" | "ASensorManager_getDynamicSensorList"
            | "ASensorManager_getDefaultSensor" | "ASensorManager_getDefaultSensorEx"
            | "ASensorManager_configureDirectReport"
            | "ASensorManager_createHardwareBufferDirectChannel"
            | "ASensorManager_createSharedMemoryDirectChannel"
            | "ASensorManager_destroyDirectChannel"
            | "ASensor_getMinDelay" | "ASensor_getName" | "ASensor_getType"
            | "ASensor_getFifoMaxEventCount" | "ASensor_getFifoReservedEventCount"
            | "ASensor_getHandle" | "ASensor_getHighestDirectReportRateLevel"
            | "ASensor_getReportingMode" | "ASensor_getStringType" | "ASensor_getVendor"
            | "ASensor_isDirectChannelTypeSupported" | "ASensor_isWakeUpSensor"
            | "ASensorEventQueue_enableSensor" | "ASensorEventQueue_disableSensor"
            | "ASensorEventQueue_getEvents" | "ASensorEventQueue_setEventRate" => {
                cpu.set_x(0, 0);
            }
            "ASensor_getResolution" => {
                cpu.set_v_s(0, 0);
            }
            "AConfiguration_new" => {
                let addr = self.alloc_guest(128, 8).unwrap_or(0);
                cpu.set_x(0, addr);
            }
            "AConfiguration_delete" | "AConfiguration_copy" | "AConfiguration_fromAssetManager"
            | "AConfiguration_getKeyboard" | "AConfiguration_getKeysHidden"
            | "AConfiguration_getLayoutDirection" | "AConfiguration_getMcc"
            | "AConfiguration_getMnc" | "AConfiguration_getNavHidden"
            | "AConfiguration_getNavigation" | "AConfiguration_getScreenLong"
            | "AConfiguration_getScreenRound" | "AConfiguration_getTouchscreen"
            | "AConfiguration_getUiModeNight" | "AConfiguration_getUiModeType"
            | "AConfiguration_getGrammaticalGender" | "AConfiguration_diff" => {
                cpu.set_x(0, 0);
            }
            "AConfiguration_getLanguage" => {
                if gpr[1] != 0 { let _ = self.memory.write_bytes(gpr[1], b"en"); }
                cpu.set_x(0, 0);
            }
            "AConfiguration_getCountry" => {
                if gpr[1] != 0 { let _ = self.memory.write_bytes(gpr[1], b"US"); }
                cpu.set_x(0, 0);
            }
            "AConfiguration_getDensity" => cpu.set_x(0, 160), // ACONFIGURATION_DENSITY_MEDIUM
            "AConfiguration_getSdkVersion" => cpu.set_x(0, 35), // Android 15/16/17 API baseline
            "AConfiguration_getOrientation" => cpu.set_x(0, 2), // ACONFIGURATION_ORIENTATION_LAND
            "AConfiguration_getScreenWidthDp" => cpu.set_x(0, 1280),
            "AConfiguration_getScreenHeightDp" => cpu.set_x(0, 720),
            "AConfiguration_getSmallestScreenWidthDp" => cpu.set_x(0, 720),
            "AConfiguration_getScreenSize" => cpu.set_x(0, 3), // ACONFIGURATION_SCREENSIZE_LARGE
            "AConfiguration_isBetterThan" | "AConfiguration_match"
            | "AConfiguration_setCountry" | "AConfiguration_setDensity"
            | "AConfiguration_setGrammaticalGender" | "AConfiguration_setKeyboard"
            | "AConfiguration_setKeysHidden" | "AConfiguration_setLanguage"
            | "AConfiguration_setLayoutDirection" | "AConfiguration_setMcc"
            | "AConfiguration_setMnc" | "AConfiguration_setNavHidden"
            | "AConfiguration_setNavigation" | "AConfiguration_setOrientation"
            | "AConfiguration_setScreenHeightDp" | "AConfiguration_setScreenLong"
            | "AConfiguration_setScreenSize" | "AConfiguration_setScreenWidthDp"
            | "AConfiguration_setSdkVersion" | "AConfiguration_setSmallestScreenWidthDp"
            | "AConfiguration_setTouchscreen" | "AConfiguration_setUiModeNight"
            | "AConfiguration_setUiModeType" => {
                cpu.set_x(0, 0);
            }
            "AChoreographer_getInstance" => {
                cpu.set_x(0, 0x0C10_0000);
            }
            "AChoreographer_postFrameCallback" | "AChoreographer_postFrameCallback64"
            | "AChoreographer_postFrameCallbackDelayed" | "AChoreographer_postFrameCallbackDelayed64"
            | "AChoreographer_postVsyncCallback" | "AChoreographer_registerRefreshRateCallback"
            | "AChoreographer_unregisterRefreshRateCallback" => {
                cpu.set_x(0, 0);
            }
            "AKeyEvent_fromJava" | "AKeyEvent_getAction" | "AKeyEvent_getDownTime"
            | "AKeyEvent_getEventTime" | "AKeyEvent_getFlags" | "AKeyEvent_getKeyCode"
            | "AKeyEvent_getMetaState" | "AKeyEvent_getRepeatCount" | "AKeyEvent_getScanCode"
            | "AInputEvent_getDeviceId" | "AInputEvent_getSource" | "AInputEvent_getType"
            | "AInputEvent_release" | "AInputEvent_toJava"
            | "AInputQueue_attachLooper" | "AInputQueue_detachLooper"
            | "AInputQueue_finishEvent" | "AInputQueue_fromJava"
            | "AInputQueue_preDispatchEvent" => {
                cpu.set_x(0, 0);
            }
            "AInputQueue_getEvent" | "AInputQueue_hasEvents" => {
                cpu.set_x(0, (-1i64) as u64);
            }
            "AMotionEvent_fromJava" | "AMotionEvent_getAction" | "AMotionEvent_getActionButton"
            | "AMotionEvent_getButtonState" | "AMotionEvent_getClassification"
            | "AMotionEvent_getDownTime" | "AMotionEvent_getEdgeFlags"
            | "AMotionEvent_getEventTime" | "AMotionEvent_getFlags"
            | "AMotionEvent_getHistoricalEventTime" | "AMotionEvent_getHistorySize"
            | "AMotionEvent_getMetaState" | "AMotionEvent_getPointerCount"
            | "AMotionEvent_getPointerId" | "AMotionEvent_getToolType" => {
                cpu.set_x(0, 0);
            }
            "AMotionEvent_getAxisValue" | "AMotionEvent_getHistoricalAxisValue"
            | "AMotionEvent_getHistoricalOrientation" | "AMotionEvent_getHistoricalPressure"
            | "AMotionEvent_getHistoricalRawX" | "AMotionEvent_getHistoricalRawY"
            | "AMotionEvent_getHistoricalSize" | "AMotionEvent_getHistoricalToolMajor"
            | "AMotionEvent_getHistoricalToolMinor" | "AMotionEvent_getHistoricalTouchMajor"
            | "AMotionEvent_getHistoricalTouchMinor" | "AMotionEvent_getHistoricalX"
            | "AMotionEvent_getHistoricalY" | "AMotionEvent_getOrientation"
            | "AMotionEvent_getPressure" | "AMotionEvent_getRawX" | "AMotionEvent_getRawY"
            | "AMotionEvent_getSize" | "AMotionEvent_getToolMajor" | "AMotionEvent_getToolMinor"
            | "AMotionEvent_getTouchMajor" | "AMotionEvent_getTouchMinor"
            | "AMotionEvent_getX" | "AMotionEvent_getXOffset" | "AMotionEvent_getXPrecision"
            | "AMotionEvent_getY" | "AMotionEvent_getYOffset" | "AMotionEvent_getYPrecision" => {
                cpu.set_v_s(0, 0);
            }
            "AHardwareBuffer_acquire" | "AHardwareBuffer_release"
            | "AHardwareBuffer_describe" | "AHardwareBuffer_fromHardwareBuffer"
            | "AHardwareBuffer_getId" | "AHardwareBuffer_getNativeHandle"
            | "AHardwareBuffer_isSupported" | "AHardwareBuffer_toHardwareBuffer"
            | "AHardwareBuffer_unlock" => {
                cpu.set_x(0, 0);
            }
            "AHardwareBuffer_allocate" | "AHardwareBuffer_lock"
            | "AHardwareBuffer_lockAndGetInfo" | "AHardwareBuffer_lockPlanes"
            | "AHardwareBuffer_recvHandleFromUnixSocket"
            | "AHardwareBuffer_sendHandleToUnixSocket" => {
                cpu.set_x(0, (-1i64) as u64);
            }
            "__android_log_buf_print" => {
                let tag = self.read_guest_cstr(gpr[2], 256);
                let fmt = self.read_guest_cstr(gpr[3], 4096);
                eprintln!("[arm64-log] {tag}: {fmt}");
                cpu.set_x(0, 0);
            }
            "__android_log_is_loggable" | "__android_log_is_loggable_len" => {
                cpu.set_x(0, 1);
            }
            "__android_log_is_debuggable" | "__android_log_get_minimum_priority"
            | "__android_log_set_minimum_priority" | "__android_log_set_default_tag"
            | "__android_log_close" | "android_name_to_log_id" => {
                cpu.set_x(0, 0);
            }
            "android_log_id_to_name" => {
                cpu.set_x(0, 0);
            }
            "vsscanf" | "__isoc99_vsscanf" => {
                let input = self.read_guest_cstr(gpr[0], 1 << 20);
                let fmt = self.read_guest_cstr(gpr[1], 4096);
                let mut va = VaCursor::read(&self.memory, gpr[2]);
                let n = self.scan_with(&input, &fmt, |mem| va.next_gpr(mem));
                cpu.set_x(0, n as i64 as u64);
            }
            "sscanf" | "__isoc99_sscanf" => {
                let input = self.read_guest_cstr(gpr[0], 1 << 20);
                let fmt = self.read_guest_cstr(gpr[1], 4096);
                let mut ai = 2usize;
                let sp = cpu.sp;
                let n = self.scan_with(&input, &fmt, |mem| {
                    let v = if ai < 8 {
                        gpr[ai]
                    } else {
                        mem.read_u64(sp.wrapping_add(((ai - 8) * 8) as u64)).unwrap_or(0)
                    };
                    ai += 1;
                    v
                });
                cpu.set_x(0, n as i64 as u64);
            }

            "exit" | "_exit" | "_Exit" | "__exit" => {
                return Err(format!("guest exit({})", arg(0, cpu) as i32));
            }
            "strtok_r" => {
                let tok = self.strtok_impl(gpr[0], gpr[1], gpr[2]);
                cpu.set_x(0, tok);
            }
            "strtok" => {
                let tok = self.strtok_impl(gpr[0], gpr[1], 0);
                cpu.set_x(0, tok);
            }
            "strsep" => {
                let pp = gpr[0];
                let delim = self.read_guest_cstr(gpr[1], 4096);
                let cur = if pp != 0 { self.memory.read_u64(pp).unwrap_or(0) } else { 0 };
                if cur == 0 {
                    cpu.set_x(0, 0);
                } else {
                    let db = delim.as_bytes().to_vec();
                    let mut p = cur;
                    loop {
                        let byte = self.memory.read_u8(p).unwrap_or(0);
                        if byte == 0 {
                            let _ = self.memory.write_u64(pp, 0);
                            break;
                        }
                        if db.contains(&byte) {
                            let _ = self.memory.write_u8(p, 0);
                            let _ = self.memory.write_u64(pp, p + 1);
                            break;
                        }
                        p += 1;
                    }
                    cpu.set_x(0, cur);
                }
            }
            "strdup" => {
                let text = self.read_guest_cstr(gpr[0], 1 << 20);
                let a = self.alloc_guest(text.len() as u64 + 1, 1)?;
                let _ = self.memory.write_bytes(a, text.as_bytes());
                let _ = self.memory.write_u8(a + text.len() as u64, 0);
                cpu.set_x(0, a);
            }
            "strndup" => {
                let n = gpr[1] as usize;
                let bytes = self.memory.read_slice(gpr[0], n).unwrap_or_default();
                let mut bytes = bytes;
                if let Some(pos) = bytes.iter().position(|b| *b == 0) { bytes.truncate(pos); }
                let a = self.alloc_guest(bytes.len() as u64 + 1, 1)?;
                let _ = self.memory.write_bytes(a, &bytes);
                let _ = self.memory.write_u8(a + bytes.len() as u64, 0);
                cpu.set_x(0, a);
            }
            "strcasecmp" => {
                let a = self.read_guest_cstr(arg(0, cpu), 1 << 16);
                let b = self.read_guest_cstr(arg(1, cpu), 1 << 16);
                cpu.set_x(0, a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()) as i64 as u64);
            }
            "strncasecmp" => {
                let n = arg(2, cpu) as usize;
                let a = self.read_guest_cstr(arg(0, cpu), n);
                let b = self.read_guest_cstr(arg(1, cpu), n);
                cpu.set_x(0, a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()) as i64 as u64);
            }
            "strspn" => {
                let s = self.read_guest_cstr(arg(0, cpu), 1 << 20);
                let accept = self.read_guest_cstr(arg(1, cpu), 4096);
                let n = s.find(|c| !accept.contains(c)).unwrap_or(s.len());
                cpu.set_x(0, n as u64);
            }
            "strpbrk" => {
                let ptr = arg(0, cpu);
                let s = self.read_guest_cstr(ptr, 1 << 20);
                let accept = self.read_guest_cstr(arg(1, cpu), 4096);
                let found = s.find(|c| accept.contains(c)).map(|i| ptr + i as u64).unwrap_or(0);
                cpu.set_x(0, found);
            }
            "index" => {
                let ptr = arg(0, cpu);
                let c = arg(1, cpu) as u8;
                let mut found = 0u64;
                for i in 0u64..(1 << 20) {
                    let Ok(b) = self.memory.read_u8(ptr.wrapping_add(i)) else { break; };
                    if b == c { found = ptr.wrapping_add(i); break; }
                    if b == 0 { break; }
                }
                cpu.set_x(0, found);
            }
            "rindex" => {
                let ptr = arg(0, cpu);
                let c = arg(1, cpu) as u8;
                let mut found = 0u64;
                for i in 0u64..(1 << 20) {
                    let Ok(b) = self.memory.read_u8(ptr.wrapping_add(i)) else { break; };
                    if b == c { found = ptr.wrapping_add(i); }
                    if b == 0 { break; }
                }
                cpu.set_x(0, found);
            }
            "mempcpy" => {
                let (dst, src, len) = (arg(0, cpu), arg(1, cpu), arg(2, cpu) as usize);
                if let Ok(bytes) = self.memory.read_slice(src, len) {
                    let _ = self.memory.write_bytes(dst, &bytes);
                }
                cpu.set_x(0, dst + len as u64);
            }
            "strerror" => {
                let e = arg(0, cpu) as i32;
                let text = match e {
                    1 => "Operation not permitted",
                    2 => "No such file or directory",
                    4 => "Interrupted system call",
                    5 => "Input/output error",
                    9 => "Bad file descriptor",
                    11 => "Resource temporarily unavailable",
                    12 => "Cannot allocate memory",
                    13 => "Permission denied",
                    17 => "File exists",
                    20 => "Not a directory",
                    21 => "Is a directory",
                    22 => "Invalid argument",
                    24 => "Too many open files",
                    28 => "No space left on device",
                    29 => "Illegal seek",
                    32 => "Broken pipe",
                    34 => "Numerical result out of range",
                    _ => "Unknown error",
                };
                let a = self.alloc_guest(text.len() as u64 + 1, 1)?;
                let _ = self.memory.write_bytes(a, text.as_bytes());
                let _ = self.memory.write_u8(a + text.len() as u64, 0);
                cpu.set_x(0, a);
            }
            "strtol" | "strtoll" | "strtoul" | "strtoull" | "__strtol_internal" | "__strtoul_internal" => {
                let ptr = arg(0, cpu);
                let endptr = arg(1, cpu);
                let mut base = arg(2, cpu) as u32;
                let s = self.read_guest_cstr(ptr, 4096);
                let signed = name.contains("strtol") || name.contains("strtoll");
                let bytes = s.as_bytes();
                let mut i = 0usize;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
                let mut neg = false;
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') { neg = bytes[i] == b'-'; i += 1; }
                if base == 0 {
                    if i + 1 < bytes.len() && bytes[i] == b'0' && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') { base = 16; }
                    else if i < bytes.len() && bytes[i] == b'0' { base = 8; }
                    else { base = 10; }
                }
                if base == 16 && i + 1 < bytes.len() && bytes[i] == b'0' && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') { i += 2; }
                let start_digits = i;
                let mut val: u128 = 0;
                let mut overflow = false;
                while i < bytes.len() {
                    let c = bytes[i];
                    let d = if c.is_ascii_digit() { Some((c - b'0') as u32) }
                        else if c.is_ascii_hexdigit() { Some((c.to_ascii_lowercase() - b'a' + 10) as u32) }
                        else { None };
                    match d {
                        Some(dv) if dv < base => {
                            val = val.saturating_mul(base as u128).saturating_add(dv as u128);
                            if val > u64::MAX as u128 { overflow = true; }
                            i += 1;
                        }
                        _ => break,
                    }
                }
                if i == start_digits && !(base == 16 && start_digits >= 2) {
                    // No digits: endptr = original pointer, result 0 (unless 0x prefix consumed).
                    if endptr != 0 { let _ = self.memory.write_u64(endptr, ptr); }
                    cpu.set_x(0, 0);
                } else {
                    let consumed = if i == start_digits { 0 } else { i };
                    if endptr != 0 { let _ = self.memory.write_u64(endptr, ptr + consumed as u64); }
                    if overflow { let _ = self.memory.write_u32(self.errno_addr, 34); }
                    let r: u64 = if signed {
                        if neg { (0u64).wrapping_sub(val as u64) } else { val as u64 }
                    } else if neg { (0u64).wrapping_sub(val as u64) } else { val as u64 };
                    cpu.set_x(0, r);
                }
            }
            "strtod" | "strtof" | "__strtod_internal" => {
                let ptr = arg(0, cpu);
                let endptr = arg(1, cpu);
                let s = self.read_guest_cstr(ptr, 4096);
                let mut used = 0usize;
                let mut val = 0f64;
                let lower = s.to_ascii_lowercase();
                if lower.trim_start().starts_with("inf") || lower.trim_start().starts_with("+inf") || lower.trim_start().starts_with("-inf") {
                    val = if lower.trim_start().starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY };
                    used = s.find(|c: char| c.is_ascii_alphabetic()).map(|p| p + 3).unwrap_or(0);
                } else {
                    let bytes = s.as_bytes();
                    let mut i = 0usize;
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
                    let tok_start = i;
                    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') { i += 1; }
                    let mut seen_digit = false;
                    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                        if bytes[i].is_ascii_digit() { seen_digit = true; }
                        i += 1;
                    }
                    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                        let mut j = i + 1;
                        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') { j += 1; }
                        let mut exp_digit = false;
                        while j < bytes.len() && bytes[j].is_ascii_digit() { exp_digit = true; j += 1; }
                        if exp_digit { i = j; }
                    }
                    if seen_digit {
                        if let Ok(v) = s[tok_start..i].parse::<f64>() { val = v; used = i; }
                    }
                }
                if endptr != 0 { let _ = self.memory.write_u64(endptr, ptr + used as u64); }
                if name == "strtof" { cpu.set_v_s(0, (val as f32).to_bits()); } else { cpu.set_v_d(0, val.to_bits()); }
            }
            "atol" => {
                let s = self.read_guest_cstr(arg(0, cpu), 64);
                let v: i64 = s.trim().parse().unwrap_or(0);
                cpu.set_x(0, v as u64);
            }
            "sysconf" => {
                let n = arg(0, cpu);
                let v: i64 = match n {
                    30 => 4096,
                    84 | 85 => std::thread::available_parallelism().map(|x| x.get() as i64).unwrap_or(1),
                    2 => 100,
                    _ => -1,
                };
                cpu.set_x(0, v as u64);
            }
            "getpagesize" => cpu.set_x(0, 4096),
            "pathconf" | "fpathconf" => {
                let name_arg = if name == "pathconf" { arg(1, cpu) } else { arg(2, cpu) };
                cpu.set_x(0, if name_arg == 7 { 4096 } else { (-1i64) as u64 });
            }
            "uname" => {
                let buf = arg(0, cpu);
                let fields: [(usize, &str); 6] = [(0, "Linux"), (65, "PenguDroid"), (130, "6.0.0"), (195, "#1 SMP"), (260, "aarch64"), (325, "")];
                for (off, text) in fields {
                    let _ = self.memory.write_bytes(buf + off as u64, text.as_bytes());
                    let _ = self.memory.write_u8(buf + off as u64 + text.len() as u64, 0);
                }
                cpu.set_x(0, 0);
            }
            "fopen" | "__fopen_chk" | "freopen" => {
                let path = self.read_guest_cstr(gpr[0], 4096);
                let mode = self.read_guest_cstr(gpr[1], 16);
                let write = mode.contains('w') || mode.contains('a') || mode.contains('+');
                let cand = self.resolve_guest_path(&path, write);
                if write {
                    if let Some(parent) = cand.parent() { let _ = std::fs::create_dir_all(parent); }
                }
                let mut oo = std::fs::OpenOptions::new();
                if mode.contains('r') && !mode.contains('+') { oo.read(true); }
                else if mode.contains('w') && !mode.contains('+') { oo.write(true).create(true).truncate(true); }
                else if mode.contains('a') && !mode.contains('+') { oo.write(true).create(true).append(true); }
                else if mode.contains('r') { oo.read(true).write(true); }
                else if mode.contains('w') { oo.read(true).write(true).create(true).truncate(true); }
                else if mode.contains('a') { oo.read(true).write(true).create(true).append(true); }
                else { oo.read(true); }
                match oo.open(&cand) {
                    Ok(f) => {
                        let fd = self.next_fd;
                        self.next_fd += 1;
                        self.files.insert(fd, f);
                        match self.alloc_guest(128, 16) {
                            Ok(fp) => {
                                let _ = self.memory.write_u32(fp, fd as u32);
                                self.file_ptrs.insert(fp, fd);
                                if std::env::var_os("PENGUDROID_ARM64_TRACE_IMPORTS").is_some() {
                                    eprintln!("[pengudroid-arm64] fopen({path:?},{mode:?}) -> {} fd={fd}", cand.display());
                                }
                                cpu.set_x(0, fp);
                            }
                            Err(_) => cpu.set_x(0, 0),
                        }
                    }
                    Err(_) => {
                        let _ = self.memory.write_u32(self.errno_addr, 2);
                        if std::env::var_os("PENGUDROID_ARM64_TRACE_IMPORTS").is_some() {
                            eprintln!("[pengudroid-arm64] fopen({path:?},{mode:?}) failed cand={}", cand.display());
                        }
                        cpu.set_x(0, 0);
                    }
                }
            }
            "fread" => {
                let dst = gpr[0];
                let size = (gpr[1] as usize).max(1);
                let nmemb = gpr[2] as usize;
                let stream = gpr[3];
                let total = size.saturating_mul(nmemb).min(64 << 20);
                let fd = self.file_ptrs.get(&stream).copied();
                let mut buf = vec![0u8; total];
                let mut done = 0usize;
                if let Some(fd) = fd {
                    if fd >= 64 {
                        if let Some(f) = self.files.get_mut(&fd) {
                            while done < total {
                                match f.read(&mut buf[done..total]) {
                                    Ok(0) => break,
                                    Ok(n) => done += n,
                                    Err(_) => break,
                                }
                            }
                        }
                    } else if fd == 0 {
                        let mut stdin = std::io::stdin().lock();
                        while done < total {
                            match stdin.read(&mut buf[done..total]) {
                                Ok(0) => break,
                                Ok(n) => done += n,
                                Err(_) => break,
                            }
                        }
                    }
                    if done < total { self.file_eof.insert(fd); }
                }
                if done > 0 { let _ = self.memory.write_bytes(dst, &buf[..done]); }
                cpu.set_x(0, (done / size) as u64);
            }
            "fwrite" => {
                let src = gpr[0];
                let size = (gpr[1] as usize).max(1);
                let nmemb = gpr[2] as usize;
                let stream = gpr[3];
                let total = size.saturating_mul(nmemb).min(64 << 20);
                let bytes = self.memory.read_slice(src, total).unwrap_or_default();
                let fd = self.file_ptrs.get(&stream).copied();
                let mut written = 0usize;
                if let Some(fd) = fd {
                    if fd >= 64 {
                        if let Some(f) = self.files.get_mut(&fd) {
                            let _ = f.write_all(&bytes);
                            written = bytes.len();
                        }
                    } else if fd == 2 {
                        let _ = std::io::stderr().write_all(&bytes);
                        written = bytes.len();
                    } else if fd == 1 {
                        let _ = std::io::stdout().write_all(&bytes);
                        written = bytes.len();
                    }
                }
                cpu.set_x(0, (written / size) as u64);
            }
            "fgets" => {
                let bufp = gpr[0];
                let mut size = gpr[1] as usize;
                let stream = gpr[2];
                if size == 0 { cpu.set_x(0, 0); }
                else {
                    if size > (1 << 20) { size = 1 << 20; }
                    let fd = self.file_ptrs.get(&stream).copied();
                    let mut out: Vec<u8> = Vec::new();
                    let mut one = [0u8; 1];
                    loop {
                        if out.len() >= size - 1 { break; }
                        let n = match fd {
                            Some(f) if f >= 64 => self.files.get_mut(&f).and_then(|file| file.read(&mut one).ok()).unwrap_or(0),
                            Some(0) => std::io::stdin().lock().read(&mut one).unwrap_or(0),
                            _ => 0,
                        };
                        if n == 0 {
                            if let Some(f) = fd { self.file_eof.insert(f); }
                            break;
                        }
                        out.push(one[0]);
                        if one[0] == b'\n' { break; }
                    }
                    if out.is_empty() {
                        cpu.set_x(0, 0);
                    } else {
                        let _ = self.memory.write_bytes(bufp, &out);
                        let _ = self.memory.write_u8(bufp + out.len() as u64, 0);
                        cpu.set_x(0, bufp);
                    }
                }
            }
            "fgetc" | "getc" | "getchar" => {
                let stream = if name == "getchar" { self.stdio_ptr(0)? } else { gpr[0] };
                let fd = self.file_ptrs.get(&stream).copied();
                let mut one = [0u8; 1];
                let n = match fd {
                    Some(f) if f >= 64 => self.files.get_mut(&f).and_then(|file| file.read(&mut one).ok()).unwrap_or(0),
                    Some(0) => std::io::stdin().lock().read(&mut one).unwrap_or(0),
                    _ => 0,
                };
                if n == 0 {
                    if let Some(f) = fd { self.file_eof.insert(f); }
                    cpu.set_x(0, (-1i64) as u64);
                } else { cpu.set_x(0, one[0] as u64); }
            }
            "fseek" | "fseeko" => {
                let stream = gpr[0];
                let off = gpr[1] as i64;
                let whence = gpr[2];
                let fd = self.file_ptrs.get(&stream).copied();
                let mut res: i64 = -1;
                if let Some(f) = fd {
                    if f >= 64 {
                        if let Some(file) = self.files.get_mut(&f) {
                            let pos = match whence { 0 => SeekFrom::Start(off.max(0) as u64), 1 => SeekFrom::Current(off), _ => SeekFrom::End(off) };
                            if file.seek(pos).is_ok() { res = 0; self.file_eof.remove(&f); }
                        }
                    }
                }
                cpu.set_x(0, res as u64);
            }
            "ftell" | "ftello" => {
                let stream = gpr[0];
                let fd = self.file_ptrs.get(&stream).copied();
                let mut res: i64 = -1;
                if let Some(f) = fd {
                    if f >= 64 {
                        if let Some(file) = self.files.get_mut(&f) {
                            if let Ok(p) = file.stream_position() { res = p as i64; }
                        }
                    } else { res = 0; }
                }
                cpu.set_x(0, res as u64);
            }
            "rewind" => {
                let stream = gpr[0];
                let fd = self.file_ptrs.get(&stream).copied();
                if let Some(f) = fd {
                    if f >= 64 {
                        if let Some(file) = self.files.get_mut(&f) { let _ = file.seek(SeekFrom::Start(0)); }
                        self.file_eof.remove(&f);
                    }
                }
                cpu.set_x(0, 0);
            }
            "fgetpos" => {
                let stream = gpr[0];
                let posp = gpr[1];
                let fd = self.file_ptrs.get(&stream).copied();
                let mut res: i64 = -1;
                if let Some(f) = fd {
                    if f >= 64 {
                        if let Some(file) = self.files.get_mut(&f) {
                            if let Ok(p) = file.stream_position() { let _ = self.memory.write_u64(posp, p); res = 0; }
                        }
                    }
                }
                cpu.set_x(0, res as u64);
            }
            "fsetpos" => {
                let stream = gpr[0];
                let pos = self.memory.read_u64(gpr[1]).unwrap_or(0);
                let fd = self.file_ptrs.get(&stream).copied();
                let mut res: i64 = -1;
                if let Some(f) = fd {
                    if f >= 64 {
                        if let Some(file) = self.files.get_mut(&f) {
                            if file.seek(SeekFrom::Start(pos)).is_ok() { res = 0; }
                        }
                    }
                }
                cpu.set_x(0, res as u64);
            }
            "fclose" => {
                let stream = gpr[0];
                if let Some(fd) = self.file_ptrs.remove(&stream) {
                    if fd >= 64 {
                        self.files.remove(&fd);
                        self.file_eof.remove(&fd);
                    } else {
                        self.file_ptrs.insert(stream, fd);
                    }
                }
                cpu.set_x(0, 0);
            }
            "fflush" => {
                let stream = gpr[0];
                if stream == 0 {
                    for f in self.files.values_mut() { let _ = f.flush(); }
                    let _ = std::io::stdout().flush();
                } else if let Some(fd) = self.file_ptrs.get(&stream).copied() {
                    if fd >= 64 {
                        if let Some(f) = self.files.get_mut(&fd) { let _ = f.flush(); }
                    } else if fd == 1 { let _ = std::io::stdout().flush(); }
                }
                cpu.set_x(0, 0);
            }
            "feof" => {
                let fd = self.file_ptrs.get(&gpr[0]).copied();
                cpu.set_x(0, if fd.is_some_and(|f| self.file_eof.contains(&f)) { 1 } else { 0 });
            }
            "ferror" => cpu.set_x(0, 0),
            "fileno" => {
                let fd = self.file_ptrs.get(&gpr[0]).copied().unwrap_or(-1);
                cpu.set_x(0, fd as i64 as u64);
            }
            "fputs" => {
                let text = self.read_guest_cstr(gpr[0], 1 << 20);
                let fd = self.file_ptrs.get(&gpr[1]).copied();
                let mut res: i64 = -1;
                if let Some(f) = fd {
                    if f >= 64 {
                        if let Some(file) = self.files.get_mut(&f) {
                            if file.write_all(text.as_bytes()).is_ok() { res = 0; }
                        }
                    } else if f == 2 { eprint!("{text}"); res = 0; }
                    else { print!("{text}"); res = 0; }
                }
                cpu.set_x(0, res as u64);
            }
            "puts" => {
                let text = self.read_guest_cstr(gpr[0], 1 << 20);
                println!("{text}");
                cpu.set_x(0, 0);
            }
            "putchar" | "putc" | "fputc" | "putchar_unlocked" | "fputc_unlocked" => {
                let c = arg(0, cpu) as u8;
                let stream = if name.contains("putchar") { self.stdio_ptr(1)? } else { gpr[1] };
                let fd = self.file_ptrs.get(&stream).copied();
                if let Some(f) = fd {
                    if f >= 64 {
                        if let Some(file) = self.files.get_mut(&f) { let _ = file.write_all(&[c]); }
                    } else if f == 2 { let _ = std::io::stderr().write_all(&[c]); }
                    else { let _ = std::io::stdout().write_all(&[c]); }
                }
                cpu.set_x(0, c as u64);
            }
            "fprintf" => {
                let fmt = self.read_guest_cstr(gpr[1], 4096);
                let mut ai = 2usize;
                let mut fi = 0usize;
                let text = self.format_with(&fmt, |fp| {
                    if fp {
                        let v = if fi < 4 { vec[fi] as u64 } else { 0 };
                        fi += 1; v
                    } else {
                        let v = if ai < 8 { gpr[ai] } else { self.memory.read_u64(cpu.sp + ((ai - 8) as u64) * 8).unwrap_or(0) };
                        ai += 1; v
                    }
                });
                let fd = self.file_ptrs.get(&gpr[0]).copied();
                if let Some(f) = fd {
                    if f >= 64 {
                        if let Some(file) = self.files.get_mut(&f) { let _ = file.write_all(text.as_bytes()); }
                    } else if f == 2 { eprint!("{text}"); } else { print!("{text}"); }
                }
                cpu.set_x(0, text.len() as u64);
            }
            "vfprintf" => {
                let fmt = self.read_guest_cstr(gpr[1], 4096);
                let mut va = VaCursor::read(&self.memory, gpr[2]);
                let text = self.format_with(&fmt, |fp| if fp { va.next_fp(&self.memory) } else { va.next_gpr(&self.memory) });
                let fd = self.file_ptrs.get(&gpr[0]).copied();
                if let Some(f) = fd {
                    if f >= 64 {
                        if let Some(file) = self.files.get_mut(&f) { let _ = file.write_all(text.as_bytes()); }
                    } else if f == 2 { eprint!("{text}"); } else { print!("{text}"); }
                }
                cpu.set_x(0, text.len() as u64);
            }
            "printf" => {
                let fmt = self.read_guest_cstr(gpr[0], 4096);
                let mut ai = 1usize;
                let mut fi = 0usize;
                let text = self.format_with(&fmt, |fp| {
                    if fp {
                        let v = if fi < 4 { vec[fi] as u64 } else { 0 };
                        fi += 1; v
                    } else {
                        let v = if ai < 8 { gpr[ai] } else { self.memory.read_u64(cpu.sp + ((ai - 8) as u64) * 8).unwrap_or(0) };
                        ai += 1; v
                    }
                });
                print!("{text}");
                cpu.set_x(0, text.len() as u64);
            }
            "vprintf" => {
                let fmt = self.read_guest_cstr(gpr[0], 4096);
                let mut va = VaCursor::read(&self.memory, gpr[1]);
                let text = self.format_with(&fmt, |fp| if fp { va.next_fp(&self.memory) } else { va.next_gpr(&self.memory) });
                print!("{text}");
                cpu.set_x(0, text.len() as u64);
            }
            "sprintf" => {
                let dst = gpr[0];
                let fmt = self.read_guest_cstr(gpr[1], 4096);
                let mut ai = 2usize;
                let mut fi = 0usize;
                let text = self.format_with(&fmt, |fp| {
                    if fp {
                        let v = if fi < 4 { vec[fi] as u64 } else { 0 };
                        fi += 1; v
                    } else {
                        let v = if ai < 8 { gpr[ai] } else { self.memory.read_u64(cpu.sp + ((ai - 8) as u64) * 8).unwrap_or(0) };
                        ai += 1; v
                    }
                });
                let mut bytes = text.as_bytes().to_vec();
                bytes.push(0);
                let _ = self.memory.write_bytes(dst, &bytes);
                cpu.set_x(0, text.len() as u64);
            }
            "vsprintf" => {
                let dst = gpr[0];
                let fmt = self.read_guest_cstr(gpr[1], 4096);
                let mut va = VaCursor::read(&self.memory, gpr[2]);
                let text = self.format_with(&fmt, |fp| if fp { va.next_fp(&self.memory) } else { va.next_gpr(&self.memory) });
                let mut bytes = text.as_bytes().to_vec();
                bytes.push(0);
                let _ = self.memory.write_bytes(dst, &bytes);
                cpu.set_x(0, text.len() as u64);
            }
            "perror" => {
                let msg = self.read_guest_cstr(gpr[0], 4096);
                eprintln!("{msg}: strerror");
                cpu.set_x(0, 0);
            }
            "getline" => {
                let lineptr_p = gpr[0];
                let size_p = gpr[1];
                let stream = gpr[2];
                let fd = self.file_ptrs.get(&stream).copied();
                let mut out: Vec<u8> = Vec::new();
                let mut one = [0u8; 1];
                loop {
                    let n = match fd {
                        Some(f) if f >= 64 => self.files.get_mut(&f).and_then(|file| file.read(&mut one).ok()).unwrap_or(0),
                        Some(0) => std::io::stdin().lock().read(&mut one).unwrap_or(0),
                        _ => 0,
                    };
                    if n == 0 { break; }
                    out.push(one[0]);
                    if one[0] == b'\n' { break; }
                }
                if out.is_empty() {
                    cpu.set_x(0, (-1i64) as u64);
                } else {
                    let cur_ptr = if lineptr_p != 0 { self.memory.read_u64(lineptr_p).unwrap_or(0) } else { 0 };
                    let cur_size = if size_p != 0 { self.memory.read_u64(size_p).unwrap_or(0) as usize } else { 0 };
                    let bufp = if cur_ptr != 0 && cur_size >= out.len() + 1 {
                        cur_ptr
                    } else {
                        let a = self.alloc_guest((out.len() + 64) as u64, 1)?;
                        if lineptr_p != 0 { let _ = self.memory.write_u64(lineptr_p, a); }
                        if size_p != 0 { let _ = self.memory.write_u64(size_p, (out.len() + 64) as u64); }
                        a
                    };
                    let _ = self.memory.write_bytes(bufp, &out);
                    let _ = self.memory.write_u8(bufp + out.len() as u64, 0);
                    cpu.set_x(0, out.len() as u64);
                }
            }


            "inet_pton" => {
                let af = gpr[0] as i32;
                let src = self.read_guest_cstr(gpr[1], 256);
                let dst = gpr[2];
                let result: Option<Vec<u8>> = if af == 2 {
                    src.parse::<std::net::Ipv4Addr>().ok().map(|a| a.octets().to_vec())
                } else if af == 10 {
                    src.parse::<std::net::Ipv6Addr>().ok().map(|a| a.octets().to_vec())
                } else {
                    None
                };
                if af != 2 && af != 10 {
                    let _ = self.memory.write_u32(self.errno_addr, 97);
                    cpu.set_x(0, (-1i64) as u64);
                } else if let Some(bytes) = result {
                    let _ = self.memory.write_bytes(dst, &bytes);
                    cpu.set_x(0, 1);
                } else {
                    cpu.set_x(0, 0);
                }
            }
            "inet_ntop" => {
                let af = gpr[0] as i32;
                let src = gpr[1];
                let dst = gpr[2];
                let size = gpr[3] as usize;
                let text: Option<String> = if af == 2 {
                    let b = self.guest_bytes(src, 4);
                    if b.len() == 4 { Some(std::net::Ipv4Addr::from([b[0], b[1], b[2], b[3]]).to_string()) } else { None }
                } else if af == 10 {
                    let b = self.guest_bytes(src, 16);
                    if b.len() == 16 {
                        let mut arr = [0u8; 16];
                        arr.copy_from_slice(&b);
                        Some(std::net::Ipv6Addr::from(arr).to_string())
                    } else { None }
                } else { None };
                match text {
                    Some(t) if dst != 0 && size > t.len() => {
                        let _ = self.memory.write_bytes(dst, t.as_bytes());
                        let _ = self.memory.write_u8(dst + t.len() as u64, 0);
                        cpu.set_x(0, dst);
                    }
                    _ => {
                        let _ = self.memory.write_u32(self.errno_addr, 28);
                        cpu.set_x(0, 0);
                    }
                }
            }
            "getaddrinfo" => {
                let node_g = gpr[0];
                let service_g = gpr[1];
                let hints_g = gpr[2];
                let res_g = gpr[3];
                let node = if node_g != 0 { self.read_guest_cstr(node_g, 1024) } else { String::new() };
                let service = if service_g != 0 { self.read_guest_cstr(service_g, 256) } else { String::new() };
                let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
                if hints_g != 0 {
                    hints.ai_flags = self.memory.read_u32(hints_g).unwrap_or(0) as i32;
                    hints.ai_family = self.memory.read_u32(hints_g + 4).unwrap_or(0) as i32;
                    hints.ai_socktype = self.memory.read_u32(hints_g + 8).unwrap_or(0) as i32;
                    hints.ai_protocol = self.memory.read_u32(hints_g + 12).unwrap_or(0) as i32;
                }
                let node_c = if node_g != 0 { std::ffi::CString::new(node).ok() } else { None };
                let service_c = if service_g != 0 { std::ffi::CString::new(service).ok() } else { None };
                type GaiFn = unsafe extern "C" fn(
                    *const libc::c_char,
                    *const libc::c_char,
                    *const libc::addrinfo,
                    *mut *mut libc::addrinfo,
                ) -> libc::c_int;
                static REAL_GAI: OnceLock<Option<GaiFn>> = OnceLock::new();
                let real_gai = *REAL_GAI.get_or_init(|| unsafe {
                    let p = libc::dlsym(libc::RTLD_NEXT, b"getaddrinfo\0".as_ptr() as *const libc::c_char);
                    if p.is_null() { None } else { Some(std::mem::transmute::<*mut libc::c_void, GaiFn>(p)) }
                });
                let mut host_res: *mut libc::addrinfo = std::ptr::null_mut();
                let rc = unsafe {
                    let f = real_gai.unwrap_or(libc::getaddrinfo);
                    f(
                        node_c.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null()),
                        service_c.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null()),
                        &hints,
                        &mut host_res,
                    )
                };
                if trace_mb() {
                    eprintln!("[net-trace] getaddrinfo(node={:?}, svc={:?}) -> rc={rc}", node_c, service_c);
                }
                if rc != 0 {
                    cpu.set_x(0, rc as i64 as u64);
                } else {
                    let mut first_guest: u64 = 0;
                    let mut prev_guest: u64 = 0;
                    let mut cur = host_res;
                    while !cur.is_null() {
                        let entry = unsafe { &*cur };
                        let ai = self.alloc_guest(48, 8)?;
                        let addr_bytes = if entry.ai_addr.is_null() || entry.ai_addrlen == 0 {
                            Vec::new()
                        } else {
                            unsafe { std::slice::from_raw_parts(entry.ai_addr as *const u8, entry.ai_addrlen as usize) }.to_vec()
                        };
                        let addr_guest = if addr_bytes.is_empty() {
                            0
                        } else {
                            let a = self.alloc_guest(addr_bytes.len() as u64, 8)?;
                            let _ = self.memory.write_bytes(a, &addr_bytes);
                            a
                        };
                        let canon_guest = if entry.ai_canonname.is_null() {
                            0
                        } else {
                            let text = unsafe { std::ffi::CStr::from_ptr(entry.ai_canonname) }.to_string_lossy().into_owned();
                            let a = self.alloc_guest(text.len() as u64 + 1, 1)?;
                            let _ = self.memory.write_bytes(a, text.as_bytes());
                            let _ = self.memory.write_u8(a + text.len() as u64, 0);
                            a
                        };
                        let _ = self.memory.write_u32(ai, entry.ai_flags as u32);
                        let _ = self.memory.write_u32(ai + 4, entry.ai_family as u32);
                        let _ = self.memory.write_u32(ai + 8, entry.ai_socktype as u32);
                        let _ = self.memory.write_u32(ai + 12, entry.ai_protocol as u32);
                        let _ = self.memory.write_u32(ai + 16, entry.ai_addrlen as u32);
                        // Android Bionic struct addrinfo (netdb.h) swaps ai_canonname (24)
                        // and ai_addr (32) compared to Linux glibc.
                        let _ = self.memory.write_u64(ai + 24, canon_guest);
                        let _ = self.memory.write_u64(ai + 32, addr_guest);
                        let _ = self.memory.write_u64(ai + 40, 0);
                        if trace_mb() {
                            eprintln!("[net-trace]   ai=0x{ai:x} fam={} type={} proto={} addrlen={} canon=0x{canon_guest:x} addr=0x{addr_guest:x} bytes={:02x?}", entry.ai_family, entry.ai_socktype, entry.ai_protocol, entry.ai_addrlen, &addr_bytes[..addr_bytes.len().min(16)]);
                        }
                        if first_guest == 0 { first_guest = ai; }
                        if prev_guest != 0 {
                            let _ = self.memory.write_u64(prev_guest + 40, ai);
                        }
                        prev_guest = ai;
                        cur = entry.ai_next;
                    }
                    type FaiFn = unsafe extern "C" fn(*mut libc::addrinfo);
                    static REAL_FAI: OnceLock<Option<FaiFn>> = OnceLock::new();
                    let real_fai = *REAL_FAI.get_or_init(|| unsafe {
                        let p = libc::dlsym(libc::RTLD_NEXT, b"freeaddrinfo\0".as_ptr() as *const libc::c_char);
                        if p.is_null() { None } else { Some(std::mem::transmute::<*mut libc::c_void, FaiFn>(p)) }
                    });
                    unsafe {
                        let f = real_fai.unwrap_or(libc::freeaddrinfo);
                        f(host_res);
                    };
                    if res_g != 0 {
                        let _ = self.memory.write_u64(res_g, first_guest);
                    }
                    cpu.set_x(0, 0);
                }
            }
            "freeaddrinfo" => {
                cpu.set_x(0, 0);
            }
            "getnameinfo" => {
                cpu.set_x(0, (-2i64) as u64);
            }


            "syscall" => {
                let nr = gpr[0];
                let res: i64 = match nr {
                    220 => {
                        // clone(fn, stack, flags, arg, ...) via musl-style variadic:
                        // x1=fn, x2=stack, x4=arg (x3=flags).
                        match self.create_guest_thread(gpr[1], gpr[4], Some(gpr[2])) {
                            Ok((tid, _)) => tid as i64,
                            Err(_) => -11,
                        }
                    }
                    101 => {
                        let req = gpr[1];
                        let sec = self.memory.read_u64(req).unwrap_or(0) as i64;
                        let nsec = self.memory.read_u64(req + 8).unwrap_or(0) as i64;
                        if self.other_not_done_exists() {
                            self.yield_requested = true;
                        } else {
                            let dur = std::time::Duration::new(sec.max(0) as u64, nsec.clamp(0, 999_999_999) as u32);
                            std::thread::sleep(dur.min(std::time::Duration::from_secs(3600)));
                        }
                        0
                    }
                    172 => std::process::id() as i64,
                    178 => (self.current_tid + 1000) as i64,
                    7 => {
                        // poll(fds, nfds, timeout_ms): args in x1,x2,x3
                        self.guest_poll(gpr[1], gpr[2] as usize, gpr[3] as i32)
                    }
                    73 => {
                        // ppoll(fds, nfds, ts, sigmask, sigsetsize)
                        let ts = gpr[3];
                        let timeout_ms = if ts != 0 {
                            let sec = self.memory.read_u64(ts).unwrap_or(0) as i64;
                            let nsec = self.memory.read_u64(ts + 8).unwrap_or(0) as i64;
                            (sec * 1000 + nsec / 1_000_000) as i32
                        } else { -1 };
                        self.guest_poll(gpr[1], gpr[2] as usize, timeout_ms)
                    }
                    72 | 78 => {
                        // pselect6(nfds, read, write, except, timeout_ts, sigmask) / select
                        // Variadic syscall args start at x1: nfds, read, write, except, timeout.
                        let timeout_ms = if nr == 72 {
                            let ts = gpr[5];
                            if ts != 0 {
                                let sec = self.memory.read_u64(ts).unwrap_or(0) as i64;
                                let nsec = self.memory.read_u64(ts + 8).unwrap_or(0) as i64;
                                (sec * 1000 + nsec / 1_000_000) as i32
                            } else { -1 }
                        } else {
                            let tv = gpr[5];
                            if tv != 0 {
                                let sec = self.memory.read_u64(tv).unwrap_or(0) as i64;
                                let usec = self.memory.read_u64(tv + 8).unwrap_or(0) as i64;
                                (sec * 1000 + usec / 1000) as i32
                            } else { -1 }
                        };
                        self.guest_select(gpr[1] as i32, gpr[2], gpr[3], gpr[4], timeout_ms)
                    }
                    _ => {
                        self.warn_once(format!("guest syscall() nr={nr} unimplemented"));
                        -38
                    }
                };
                cpu.set_x(0, res as u64);
            }

            "memalign" | "aligned_alloc" | "valloc" | "pvalloc" => {
                let (alignment, size) = if name == "memalign" || name == "aligned_alloc" {
                    (gpr[0], gpr[1])
                } else if name == "valloc" {
                    (4096, gpr[0])
                } else {
                    (4096, gpr[0].next_multiple_of(4096))
                };
                match self.alloc_guest(size, alignment.max(1)) {
                    Ok(addr) => cpu.set_x(0, addr),
                    Err(_) => cpu.set_x(0, 0),
                }
            }
            "posix_memalign" => {
                let memptr = arg(0, cpu);
                let alignment = arg(1, cpu).max(1);
                let size = arg(2, cpu);
                match self.alloc_guest(size, alignment) {
                    Ok(addr) => {
                        let _ = self.memory.write_u64(memptr, addr);
                        cpu.set_x(0, 0);
                    }
                    Err(_) => cpu.set_x(0, 12),
                }
            }
            "strcspn" => {
                let s = self.read_guest_cstr(arg(0, cpu), 1 << 20);
                let reject = self.read_guest_cstr(arg(1, cpu), 4096);
                let n = s.find(|c| reject.contains(c)).unwrap_or(s.len());
                cpu.set_x(0, n as u64);
            }
            "__system_property_get" => {
                let key = self.read_guest_cstr(arg(0, cpu), 256);
                let buf = arg(1, cpu);
                let value = match key.as_str() {
                    "ro.build.version.sdk" => "34",
                    "ro.build.version.release" => "14",
                    "ro.product.cpu.abi" => "arm64-v8a",
                    "ro.product.cpu.abilist" => "arm64-v8a",
                    "ro.product.model" => "PenguDroid",
                    "ro.product.manufacturer" => "PenguDroid",
                    "ro.product.brand" => "PenguDroid",
                    "ro.hardware" => "pengudroid",
                    "ro.debuggable" => "1",
                    _ => "",
                };
                let bytes = value.as_bytes();
                let _ = self.memory.write_bytes(buf, bytes);
                let _ = self.memory.write_u8(buf + bytes.len() as u64, 0);
                cpu.set_x(0, bytes.len() as u64);
            }
            "sigaction" | "sigprocmask" | "sigfillset" | "sigemptyset" | "sigaddset"
            | "sigdelset" | "sigaltstack" | "pthread_sigmask" | "setitimer" | "getitimer" => {
                cpu.set_x(0, 0);
            }
            "pthread_cond_wait" | "pthread_cond_timedwait" => {
                let cond = gpr[0];
                let mux = gpr[1];
                if multicore_enabled() {
                    self.shared_sync.mutex_unlock(mux, self.current_tid);
                    self.set_blocked_current(BlockedState::Cond(cond, mux));
                    cpu.set_x(0, 0);
                    return Ok(());
                }
                if std::env::var_os("PENGUDROID_TRACE_EXIT").is_some() {
                    let mut chain: Vec<String> = Vec::new();
                    for i in 0..24u64 {
                        if let Ok(v) = self.memory.read_u64(cpu.sp + i * 8) {
                            if (0x1800_0000_0000..0x1900_0000_0000).contains(&v) {
                                chain.push(format!("0x{:x}", v - 0x1800_0000_0000));
                                if chain.len() >= 4 { break; }
                            }
                        }
                    }
                    eprintln!("[exit-trace] cond_wait tid={} cond=0x{cond:x} mux=0x{mux:x} x30=0x{:x} chain={chain:?}", self.current_tid, cpu.x(30));
                }
                self.guest_mutex_unlock_current(mux);
                self.set_blocked_current(BlockedState::Cond(cond, mux));
                cpu.set_x(0, 0);
            }
            "pthread_cond_signal" => {
                let cond = gpr[0];
                if multicore_enabled() {
                    self.shared_sync.cond_signal(cond);
                    cpu.set_x(0, 0);
                    return Ok(());
                }
                let mut waiters = 0u64;
                for t in self.guest_threads.values() {
                    if matches!(t.blocked, BlockedState::Cond(c, _) if c == cond) { waiters += 1; }
                }
                if matches!(self.main_blocked, BlockedState::Cond(c, _) if c == cond) { waiters += 1; }
                if std::env::var_os("PENGUDROID_TRACE_EXIT").is_some() {
                    eprintln!("[exit-trace] cond_signal tid={} cond=0x{cond:x} waiters={waiters} count_before={}", self.current_tid, self.cond_table.get(&cond).copied().unwrap_or(0));
                }
                // Match bionic pthread_cond.cpp: if no thread is waiting, do not bank a wakeup.
                if waiters > 0 {
                    *self.cond_table.entry(cond).or_insert(0) += 1;
                }
                cpu.set_x(0, 0);
            }
            "pthread_cond_broadcast" => {
                let cond = gpr[0];
                if multicore_enabled() {
                    self.shared_sync.cond_broadcast(cond, 16);
                    cpu.set_x(0, 0);
                    return Ok(());
                }
                let mut waiters = 0u64;
                for t in self.guest_threads.values() {
                    if matches!(t.blocked, BlockedState::Cond(c, _) if c == cond) { waiters += 1; }
                }
                if matches!(self.main_blocked, BlockedState::Cond(c, _) if c == cond) { waiters += 1; }
                // Match bionic pthread_cond.cpp: only pulse currently waiting threads.
                if waiters > 0 {
                    *self.cond_table.entry(cond).or_insert(0) += waiters;
                }
                cpu.set_x(0, 0);
            }
            other => {
                if self.call_gl_import(other, cpu)? {
                    return Ok(());
                }
                if crate::ndk_android17::dispatch_android17_ndk(other, cpu) {
                    return Ok(());
                }
                if crate::bionic_compat::dispatch_bionic_compat(other, cpu, &mut self.memory, self.errno_addr) {
                    return Ok(());
                }
                self.warn_once(format!("unimplemented ARM64 import '{other}' (returns 0)"));
                cpu.set_x(0, 0);
            }
        }
        Ok(())
    }
}

struct VaCursor {
    stack: u64,
    gr_top: u64,
    vr_top: u64,
    gr_offs: i32,
    vr_offs: i32,
}

impl VaCursor {
    fn read(memory: &GuestMemory, ptr: u64) -> Self {
        Self {
            stack: memory.read_u64(ptr).unwrap_or(0),
            gr_top: memory.read_u64(ptr + 8).unwrap_or(0),
            vr_top: memory.read_u64(ptr + 16).unwrap_or(0),
            gr_offs: memory.read_u32(ptr + 24).unwrap_or(0) as i32,
            vr_offs: memory.read_u32(ptr + 28).unwrap_or(0) as i32,
        }
    }
    fn next_gpr(&mut self, memory: &GuestMemory) -> u64 {
        if self.gr_offs < 0 {
            let addr = (self.gr_top as i64 + i64::from(self.gr_offs)) as u64;
            self.gr_offs += 8;
            memory.read_u64(addr).unwrap_or(0)
        } else {
            let value = memory.read_u64(self.stack).unwrap_or(0);
            self.stack += 8;
            value
        }
    }
    fn next_fp(&mut self, memory: &GuestMemory) -> u64 {
        if self.vr_offs < 0 {
            let addr = (self.vr_top as i64 + i64::from(self.vr_offs)) as u64;
            self.vr_offs += 16;
            memory.read_u64(addr).unwrap_or(0)
        } else {
            let value = memory.read_u64(self.stack).unwrap_or(0);
            self.stack += 8;
            value
        }
    }
}

fn descriptor_to_shorty(desc: &str) -> String {
    let b = desc.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    while i < b.len() && b[i] != b')' {
        if b[i] == b'(' { i += 1; continue; }
        if b[i] == b'L' || b[i] == b'[' {
            while i < b.len() && b[i] != b';' {
                if b[i] == b'[' { i += 1; continue; }
                if b[i] == b'L' { i += 1; continue; }
                i += 1;
            }
            i += 1;
            out.push('L');
            continue;
        }
        out.push(b[i] as char);
        i += 1;
    }
    if i + 1 < b.len() {
        let r = b[i + 1];
        out.insert(0, if r == b'[' || r == b'L' { 'L' } else { r as char });
    } else {
        out.insert(0, 'V');
    }
    out
}

struct NoHooks;

impl Hooks for NoHooks {}

/// Dispatch a host trampoline call against the bridge's shared runtime.
pub fn dispatch_trampoline(id: u64, regs: &mut HostRegs) {
    let mut bridge = crate::state().lock().unwrap_or_else(|e| e.into_inner());
    bridge.runtime.scheduling_active = true;
    bridge.runtime.current_tid = 1;
    bridge.runtime.main_ctx = None;
    bridge.runtime.main_blocked = BlockedState::Runnable;
    bridge.runtime.dispatch_trampoline(id, regs);
    bridge.runtime.scheduling_active = false;
}
