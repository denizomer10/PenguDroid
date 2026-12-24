//! x86_64 host-callable trampolines for guest ARM64 functions.
//!
//! The host calls a trampoline with the System V AMD64 ABI; the trampoline saves the
//! integer and vector argument registers into a [`HostRegs`] buffer and calls a single
//! Rust dispatcher with `(guest_id, &mut HostRegs)`. The dispatcher fills the return
//! slots, which the trampoline loads into `rax` / `xmm0` before returning.

#![cfg(target_arch = "x86_64")]

/// Saved host register state. The first 0xC0 bytes are fixed by the machine code below.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostRegs {
    /// rdi (off 0x00)
    pub rdi: u64,
    /// rsi (off 0x08)
    pub rsi: u64,
    /// rdx (off 0x10)
    pub rdx: u64,
    /// rcx (off 0x18)
    pub rcx: u64,
    /// r8 (off 0x20)
    pub r8: u64,
    /// r9 (off 0x28)
    pub r9: u64,
    /// Pointer to the first stack argument (7th integer/FP argument) (off 0x30).
    pub stack_args: *const u64,
    pub _pad: u64,
    /// xmm0..xmm7 saved as 16-byte slots (off 0x40..0xBF).
    pub xmm: [u128; 8],
    /// Return value for rax (off 0xC0).
    pub ret_rax: u64,
    /// Return value for xmm0 (off 0xD0).
    pub ret_xmm0: u128,
}

impl Default for HostRegs {
    fn default() -> Self {
        Self {
            rdi: 0,
            rsi: 0,
            rdx: 0,
            rcx: 0,
            r8: 0,
            r9: 0,
            stack_args: std::ptr::null(),
            _pad: 0,
            xmm: [0; 8],
            ret_rax: 0,
            ret_xmm0: 0,
        }
    }
}

impl HostRegs {
    /// The sixth-or-later integer argument, if any. `index` is 0-based over all integer
    /// arguments: 0..6 come from the register file, >=6 from the caller's stack.
    pub unsafe fn int_arg(&self, index: usize) -> u64 {
        match index {
            0 => self.rdi,
            1 => self.rsi,
            2 => self.rdx,
            3 => self.rcx,
            4 => self.r8,
            5 => self.r9,
            n if !self.stack_args.is_null() => unsafe { *self.stack_args.add(n - 6) },
            _ => 0,
        }
    }

    /// The float argument at `index` (0-based), taking xmm0..xmm7 then the stack.
    pub unsafe fn fp_arg_bits(&self, index: usize) -> u64 {
        if index < 8 {
            self.xmm[index] as u64
        } else if !self.stack_args.is_null() {
            unsafe { *self.stack_args.add(index - 8) }
        } else {
            0
        }
    }
}

const PAGE: usize = 4096;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const PROT_EXEC: i32 = 4;
const MAP_PRIVATE: i32 = 2;
const MAP_ANONYMOUS: i32 = 0x20;

unsafe extern "C" {
    fn mmap(
        addr: *mut std::ffi::c_void,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut std::ffi::c_void;
    fn mprotect(addr: *mut std::ffi::c_void, length: usize, prot: i32) -> i32;
}

/// Build a host-callable trampoline that calls `dispatch(id, &mut HostRegs)`.
///
/// The returned pointer is executable and stays valid for the process lifetime.
pub fn make_trampoline(
    id: u64,
    dispatch: extern "C" fn(u64, *mut HostRegs),
) -> Result<*const std::ffi::c_void, String> {
    let mut code = Vec::with_capacity(256);

    // push rbp; mov rbp, rsp; sub rsp, 0x220
    code.extend_from_slice(&[0x55, 0x48, 0x89, 0xE5, 0x48, 0x81, 0xEC, 0x20, 0x02, 0x00, 0x00]);
    // Save rdi..r9.
    for (reg, disp) in [
        ([0x48u8, 0x89, 0x7C, 0x24], 0x00u8), // rdi
        ([0x48, 0x89, 0x74, 0x24], 0x08),      // rsi
        ([0x48, 0x89, 0x54, 0x24], 0x10),      // rdx
        ([0x48, 0x89, 0x4C, 0x24], 0x18),      // rcx
        ([0x4C, 0x89, 0x44, 0x24], 0x20),      // r8
        ([0x4C, 0x89, 0x4C, 0x24], 0x28),      // r9
    ] {
        code.extend_from_slice(&reg);
        code.push(disp);
    }
    // lea rax, [rbp+0x10]; mov [rsp+0x30], rax  (stack argument pointer)
    code.extend_from_slice(&[
        0x48, 0x8D, 0x45, 0x10, 0x48, 0x89, 0x44, 0x24, 0x30,
    ]);
    // Save xmm0..xmm7 at rsp+0x40+i*16 with movdqu [rsp+disp32], xmmN.
    for i in 0..8u8 {
        let disp = 0x40u32 + u32::from(i) * 16;
        code.extend_from_slice(&[0xF3, 0x0F, 0x7F, 0x84 | ((i & 7) << 3), 0x24]);
        code.extend_from_slice(&disp.to_le_bytes());
    }
    // mov rdi, id
    code.push(0x48);
    code.push(0xBF);
    code.extend_from_slice(&id.to_le_bytes());
    // mov rsi, rsp
    code.extend_from_slice(&[0x48, 0x89, 0xE6]);
    // mov rax, dispatch
    code.push(0x48);
    code.push(0xB8);
    code.extend_from_slice(&(dispatch as usize as u64).to_le_bytes());
    // call rax
    code.extend_from_slice(&[0xFF, 0xD0]);
    // mov rax, [rsp+0xC0]
    code.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24, 0xC0, 0x00, 0x00, 0x00]);
    // movdqu xmm0, [rsp+0xD0]
    code.extend_from_slice(&[0xF3, 0x0F, 0x6F, 0x84, 0x24, 0xD0, 0x00, 0x00, 0x00]);
    // leave; ret
    code.extend_from_slice(&[0xC9, 0xC3]);

    // SAFETY: anonymous RW mapping, then copied and made RX.
    let mem = unsafe {
        mmap(
            std::ptr::null_mut(),
            PAGE,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if mem.is_null() || mem as isize == -1 {
        return Err("mmap trampoline page failed".into());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), mem.cast::<u8>(), code.len());
        if mprotect(mem, PAGE, PROT_READ | PROT_EXEC) != 0 {
            return Err("mprotect trampoline page failed".into());
        }
    }
    Ok(mem.cast())
}

#[cfg(test)]
mod tests {
    use super::*;

    static mut SEEN: Option<(u64, u64, u64, u64)> = None;

    extern "C" fn test_dispatch(id: u64, regs: *mut HostRegs) {
        unsafe {
            let r = &mut *regs;
            SEEN = Some((id, r.rdi, r.rsi, r.xmm[0] as u64));
            r.ret_rax = r.rdi + r.rsi + id;
            r.ret_xmm0 = (f64::from_bits(r.xmm[0] as u64) + 1.0).to_bits() as u128;
        }
    }

    #[test]
    fn trampoline_forwards_integer_and_fp_args_and_returns() {
        let t = make_trampoline(7, test_dispatch).unwrap();
        let f: extern "C" fn(u64, u64, f64) -> f64 = unsafe { std::mem::transmute(t) };
        let out = f(10, 20, 3.5);
        assert_eq!(out, 4.5);
        unsafe {
            let (id, a, b, x) = SEEN.unwrap();
            assert_eq!((id, a, b, x), (7, 10, 20, 3.5f64.to_bits()));
        }
    }
}
