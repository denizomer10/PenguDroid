//! PenguDroid's own ARM64 native bridge.
//!
//! Exports the standard Android `NativeBridgeItf` table (version 8) so the existing
//! `pengudroid-nativebridge` client and DexVM native loader drive it directly.
//! Guest libraries are executed by `pengudroid-arm64`; host-callable entries
//! are produced by the x86_64 trampoline generator in [`trampoline`].

#![allow(non_snake_case)]

pub mod trampoline;
pub mod multicore;
mod bionic_compat;
mod ndk_android17;
#[cfg(target_arch = "x86_64")]
mod hostcall;

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::{Mutex, OnceLock};

use trampoline::{HostRegs, make_trampoline};

/// `NativeBridgeRuntimeCallbacks` from `native_bridge.h`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RuntimeCallbacks {
    pub get_method_shorty: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char,
    pub get_native_method_count: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32,
    pub get_native_methods:
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, u32) -> u32,
}

/// `NativeBridgeCallbacks` (version 8, 21 members) in declaration order.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Callbacks {
    pub version: u32,
    pub initialize:
        Option<unsafe extern "C" fn(*const RuntimeCallbacks, *const c_char, *const c_char) -> bool>,
    pub load_library: Option<unsafe extern "C" fn(*const c_char, c_int) -> *mut c_void>,
    pub get_trampoline:
        Option<unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, u32) -> *mut c_void>,
    pub is_supported: Option<unsafe extern "C" fn(*const c_char) -> bool>,
    pub get_app_env: *const c_void,
    pub is_compatible_with: Option<unsafe extern "C" fn(u32) -> bool>,
    pub get_signal_handler: *const c_void,
    pub unload_library: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    pub get_error: Option<unsafe extern "C" fn() -> *const c_char>,
    pub is_path_supported: Option<unsafe extern "C" fn(*const c_char) -> bool>,
    pub init_anonymous_namespace: *const c_void,
    pub create_namespace: *const c_void,
    pub link_namespaces: *const c_void,
    pub load_library_ext: *const c_void,
    pub get_vendor_namespace: *const c_void,
    pub get_exported_namespace: *const c_void,
    pub pre_zygote_fork: *const c_void,
    pub get_trampoline_with_jni_call_type: *const c_void,
    pub get_trampoline_for_function_pointer:
        Option<unsafe extern "C" fn(*const c_void, *const c_char, u32, bool) -> *mut c_void>,
    pub is_native_bridge_function_pointer: *const c_void,
}

// SAFETY: the table is immutable and contains only function pointers / null pointer slots.
unsafe impl Sync for Callbacks {}

/// Exported table consumed by `pengudroid-nativebridge`/libnativebridge.
#[unsafe(no_mangle)]
pub static NativeBridgeItf: Callbacks = Callbacks {
    version: 8,
    initialize: Some(bridge_initialize),
    load_library: Some(bridge_load_library),
    get_trampoline: Some(bridge_get_trampoline),
    is_supported: Some(bridge_is_supported),
    get_app_env: std::ptr::null(),
    is_compatible_with: Some(bridge_is_compatible_with),
    get_signal_handler: std::ptr::null(),
    unload_library: Some(bridge_unload_library),
    get_error: Some(bridge_get_error),
    is_path_supported: Some(bridge_is_path_supported),
    init_anonymous_namespace: std::ptr::null(),
    create_namespace: std::ptr::null(),
    link_namespaces: std::ptr::null(),
    load_library_ext: std::ptr::null(),
    get_vendor_namespace: std::ptr::null(),
    get_exported_namespace: std::ptr::null(),
    pre_zygote_fork: std::ptr::null(),
    get_trampoline_with_jni_call_type: std::ptr::null(),
    get_trampoline_for_function_pointer: Some(bridge_trampoline_for_pointer),
    is_native_bridge_function_pointer: std::ptr::null(),
};

// ---------------------------------------------------------------------------
// Error storage
// ---------------------------------------------------------------------------

fn error_cell() -> &'static Mutex<CString> {
    static CELL: OnceLock<Mutex<CString>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(CString::new("no error").unwrap()))
}

fn set_error(message: impl AsRef<str>) {
    let text = CString::new(message.as_ref().replace('\0', " ")).unwrap_or_default();
    *error_cell().lock().unwrap_or_else(|e| e.into_inner()) = text;
}

// ---------------------------------------------------------------------------
// Bridge state and resident guest runtime
// ---------------------------------------------------------------------------

mod gl_signatures;
mod resident;

struct Bridge {
    initialized: bool,
    private_dir: String,
    runtime: resident::Runtime,
}

static STATE: OnceLock<Mutex<Bridge>> = OnceLock::new();

fn state() -> &'static Mutex<Bridge> {
    STATE.get_or_init(|| {
        Mutex::new(Bridge {
            initialized: false,
            private_dir: String::new(),
            runtime: resident::Runtime::new(),
        })
    })
}

fn cstr(ptr: *const c_char) -> Result<String, String> {
    if ptr.is_null() {
        return Err("null string".into());
    }
    // SAFETY: callers pass NUL-terminated C strings.
    Ok(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
}

fn with_env_receiver(shorty: &str) -> String {
    let mut chars = shorty.chars();
    let Some(ret) = chars.next() else {
        return "VLL".to_string();
    };
    let rest: String = chars.collect();
    format!("{ret}LL{rest}")
}

unsafe extern "C" fn bridge_initialize(
    runtime: *const RuntimeCallbacks,
    private_dir: *const c_char,
    instruction_set: *const c_char,
) -> bool {
    let isa = match cstr(instruction_set) {
        Ok(v) => v,
        Err(e) => {
            set_error(e);
            return false;
        }
    };
    if isa != "arm64" {
        set_error(format!("unsupported guest ISA '{isa}' (only arm64)"));
        return false;
    }
    let dir = cstr(private_dir).unwrap_or_default();
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    st.initialized = true;
    st.private_dir = dir;
    let _ = runtime;
    true
}

unsafe extern "C" fn bridge_is_compatible_with(version: u32) -> bool {
    (2..=8).contains(&version)
}

unsafe extern "C" fn bridge_is_supported(name: *const c_char) -> bool {
    matches!(cstr(name).as_deref(), Ok("arm64") | Ok("arm64-v8a"))
}

unsafe extern "C" fn bridge_is_path_supported(path: *const c_char) -> bool {
    matches!(cstr(path), Ok(p) if p.contains("/lib/arm64") || p.contains("lib/arm64"))
}

unsafe extern "C" fn bridge_get_error() -> *const c_char {
    error_cell().lock().unwrap_or_else(|e| e.into_inner()).as_ptr()
}

unsafe extern "C" fn bridge_load_library(path: *const c_char, flags: c_int) -> *mut c_void {
    let path = match cstr(path) {
        Ok(v) => v,
        Err(e) => {
            set_error(e);
            return std::ptr::null_mut();
        }
    };
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    if !st.initialized {
        set_error("bridge is not initialized");
        return std::ptr::null_mut();
    }
    match st.runtime.load_module(&path, flags) {
        Ok(()) => {
            let index = st.runtime.modules.len().saturating_sub(1);
            // Non-null handle: module index + 1.
            (index + 1) as *mut c_void
        }
        Err(e) => {
            set_error(e);
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn bridge_unload_library(handle: *mut c_void) -> c_int {
    if handle.is_null() {
        return 0;
    }
    // Modules stay mapped for the process lifetime; mark the handle's slot unused.
    let encoded = handle as usize;
    if encoded == 0 {
        return 0;
    }
    let index = encoded - 1;
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    st.runtime.unload(index);
    0
}

pub(crate) unsafe fn make_guest_trampoline(module_index: usize, pc: u64, shorty: &str) -> *mut c_void {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    resident::register_trampoline(id, module_index, pc, shorty);
    match make_trampoline(id, bridge_dispatch) {
        Ok(ptr) => ptr as *mut c_void,
        Err(e) => {
            set_error(e);
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn bridge_get_trampoline(
    handle: *mut c_void,
    name: *const c_char,
    shorty: *const c_char,
    shorty_len: u32,
) -> *mut c_void {
    if handle.is_null() {
        set_error("invalid library handle");
        return std::ptr::null_mut();
    }
    let module_index = handle as usize - 1;
    let name = match cstr(name) {
        Ok(v) => v,
        Err(e) => {
            set_error(e);
            return std::ptr::null_mut();
        }
    };
    let shorty = if shorty.is_null() || shorty_len == 0 {
        // JNI_OnLoad(JavaVM*, void*) -> jint
        "(Ljava/lang/Object;Ljava/lang/Object;)I".to_string()
    } else {
        // SAFETY: shorty_len bytes are supplied by the caller.
        let bytes = unsafe { std::slice::from_raw_parts(shorty as *const u8, shorty_len as usize) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    let st = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(pc) = st.runtime.module_symbol(module_index, &name) else {
        set_error(format!("symbol not found: {name}"));
        return std::ptr::null_mut();
    };
    drop(st);
    let effective = if shorty.starts_with('(') { shorty.clone() } else { with_env_receiver(&shorty) };
    unsafe { make_guest_trampoline(module_index, pc, &effective) }
}

unsafe extern "C" fn bridge_trampoline_for_pointer(
    fn_ptr: *const c_void,
    shorty: *const c_char,
    shorty_len: u32,
    _is_static: bool,
) -> *mut c_void {
    let shorty = if shorty.is_null() || shorty_len == 0 {
        "I".to_string()
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(shorty as *const u8, shorty_len as usize) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    let raw = fn_ptr as usize;
    if raw >= pengudroid_arm64::memory::HOST_ACCESS_MIN as usize {
        // Already a host-callable trampoline (e.g. one our RegisterNatives installed).
        return fn_ptr as *mut c_void;
    }
    let effective = if shorty.starts_with('(') { shorty.clone() } else { with_env_receiver(&shorty) };
    unsafe { make_guest_trampoline(usize::MAX, raw as u64, &effective) }
}

extern "C" fn bridge_dispatch(id: u64, regs: *mut HostRegs) {
    resident::dispatch_trampoline(id, unsafe { &mut *regs });
}
