//! Zero-dependency x86_64 basic-block JIT for PenguDroid's AArch64 layer.
//!
//! Architecture inspired by FEX's `JIT/` + `LookupCache.h` direct-mapped L1
//! table: each compiled block is a plain leaf function taking `cpu: *mut Cpu`
//! in `rdi` and returning the next guest `pc` in `rax`. Unsupported
//! instructions cleanly terminate the block so the interpreter handles them
//! with bit-exact semantics.

use crate::cpu::Cpu;
use crate::memory::{GuestMemory, TLB_MASK};

/// Signature of a compiled ARM64 basic block: `(cpu: *mut Cpu, mem: *mut GuestMemory) -> next_pc`.
pub type BlockFn = extern "C" fn(*mut Cpu, *mut GuestMemory) -> u64;

const L1_SIZE: usize = 262_144;
const L1_MASK: usize = L1_SIZE - 1;
const MAX_BLOCK_INSNS: usize = 96;
const CODE_BUF_SIZE: usize = 64 * 1024 * 1024; // 64 MiB executable slab (auto-flushed on full)

const REGS_OFF: i32 = std::mem::offset_of!(Cpu, regs) as i32;
const SP_OFF: i32 = std::mem::offset_of!(Cpu, sp) as i32;
const NZCV_OFF: i32 = std::mem::offset_of!(Cpu, nzcv) as i32;
const V_OFF: i32 = std::mem::offset_of!(Cpu, v) as i32;
const TPIDR_OFF: i32 = std::mem::offset_of!(Cpu, tpidr_el0) as i32;
const TLB_PTR_OFF: i32 = std::mem::offset_of!(GuestMemory, tlb) as i32;
const JIT_ITERS_OFF: i32 = std::mem::offset_of!(Cpu, jit_iters) as i32;
const SELF_LOOP_MAX_ITERS: u32 = 256;

#[cfg(all(unix, target_arch = "x86_64"))]
extern "C" fn jit_mem_read(mem: *mut GuestMemory, addr: u64, size: u64) -> u64 {
    // SAFETY: `mem` is valid for the duration of the compiled block call.
    let m = unsafe { &mut *mem };
    m.read_int_fill_tlb(addr, size as usize).unwrap_or(0)
}

#[cfg(all(unix, target_arch = "x86_64"))]
extern "C" fn jit_mem_write(mem: *mut GuestMemory, addr: u64, size: u64, val: u64) {
    // SAFETY: `mem` is valid for the duration of the compiled block call.
    let m = unsafe { &mut *mem };
    let _ = m.write_int(addr, size as usize, val);
}

#[cfg(all(unix, target_arch = "x86_64"))]
unsafe extern "C" {
    fn mmap(
        addr: *mut core::ffi::c_void,
        length: usize,
        prot: core::ffi::c_int,
        flags: core::ffi::c_int,
        fd: core::ffi::c_int,
        offset: isize,
    ) -> *mut core::ffi::c_void;
    fn munmap(addr: *mut core::ffi::c_void, length: usize) -> core::ffi::c_int;
}

#[cfg(all(unix, target_arch = "x86_64"))]
struct CodeBuf {
    ptr: *mut u8,
    len: usize,
    pos: usize,
}

#[cfg(all(unix, target_arch = "x86_64"))]
impl CodeBuf {
    fn new(len: usize) -> Option<Self> {
        const PROT_READ: i32 = 0x1;
        const PROT_WRITE: i32 = 0x2;
        const PROT_EXEC: i32 = 0x4;
        const MAP_PRIVATE: i32 = 0x02;
        const MAP_ANONYMOUS: i32 = 0x20;
        const MAP_FAILED: usize = usize::MAX;
        // SAFETY: anonymous private RWX mapping for JIT code emission.
        let p = unsafe {
            mmap(
                core::ptr::null_mut(),
                len,
                PROT_READ | PROT_WRITE | PROT_EXEC,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p.is_null() || p as usize == MAP_FAILED {
            return None;
        }
        Some(Self { ptr: p.cast(), len, pos: 0 })
    }

    fn emit_slice(&mut self, bytes: &[u8]) -> Option<BlockFn> {
        let start = (self.pos + 15) & !15;
        let end = start.checked_add(bytes.len())?;
        if end > self.len {
            return None;
        }
        // SAFETY: `[start..end]` is within our RWX mapping and never overlapped.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(start), bytes.len());
            self.pos = end;
            Some(core::mem::transmute::<*const u8, BlockFn>(self.ptr.add(start)))
        }
    }

    fn reset(&mut self) {
        self.pos = 0;
    }
}

#[cfg(all(unix, target_arch = "x86_64"))]
impl Drop for CodeBuf {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: matches the `mmap` call in `new`.
            unsafe { let _ = munmap(self.ptr.cast(), self.len); }
        }
    }
}

#[cfg(all(unix, target_arch = "x86_64"))]
struct Emitter {
    buf: Vec<u8>,
}

#[cfg(all(unix, target_arch = "x86_64"))]
impl Emitter {
    fn new() -> Self { Self { buf: Vec::with_capacity(128) } }
    fn b(&mut self, byte: u8) { self.buf.push(byte); }
    fn bytes(&mut self, s: &[u8]) { self.buf.extend_from_slice(s); }
    fn i32(&mut self, v: i32) { self.buf.extend_from_slice(&v.to_le_bytes()); }
    fn u32(&mut self, v: u32) { self.buf.extend_from_slice(&v.to_le_bytes()); }
    fn u64(&mut self, v: u64) { self.buf.extend_from_slice(&v.to_le_bytes()); }

    fn mov_rax_imm64(&mut self, imm: u64) {
        self.bytes(&[0x48, 0xB8]);
        self.u64(imm);
    }

    fn mov_rcx_imm64(&mut self, imm: u64) {
        self.bytes(&[0x48, 0xB9]);
        self.u64(imm);
    }

    /// Load guest `Xn` (or `XZR` -> 0, or `SP` when `allow_sp`) into `rax`.
    /// Expects `cpu` pointer in `r15`.
    fn load_rax(&mut self, reg: u32, sf: bool, allow_sp: bool) {
        if reg == 31 && !allow_sp {
            self.bytes(&[0x31, 0xC0]); // xor eax, eax
            return;
        }
        let off = if reg == 31 { SP_OFF } else { REGS_OFF + (reg as i32) * 8 };
        if sf {
            self.bytes(&[0x49, 0x8B, 0x87]); // mov rax, [r15 + disp32]
        } else {
            self.bytes(&[0x41, 0x8B, 0x87]); // mov eax, [r15 + disp32]
        }
        self.i32(off);
    }

    /// Load guest `Xn` (or `XZR` -> 0) into `rcx`.
    /// Expects `cpu` pointer in `r15`.
    fn load_rcx(&mut self, reg: u32, sf: bool) {
        if reg == 31 {
            self.bytes(&[0x31, 0xC9]); // xor ecx, ecx
            return;
        }
        let off = REGS_OFF + (reg as i32) * 8;
        if sf {
            self.bytes(&[0x49, 0x8B, 0x8F]); // mov rcx, [r15 + disp32]
        } else {
            self.bytes(&[0x41, 0x8B, 0x8F]); // mov ecx, [r15 + disp32]
        }
        self.i32(off);
    }

    /// Store `rax` into guest `Xd` (or drop on `XZR`, or `SP` when `allow_sp`).
    /// Expects `cpu` pointer in `r15`.
    fn store_rax(&mut self, reg: u32, sf: bool, allow_sp: bool) {
        if reg == 31 && !allow_sp {
            return;
        }
        let off = if reg == 31 { SP_OFF } else { REGS_OFF + (reg as i32) * 8 };
        if !sf {
            self.bytes(&[0x89, 0xC0]); // mov eax, eax (zero-extend 32->64)
        }
        self.bytes(&[0x49, 0x89, 0x87]); // mov [r15 + disp32], rax
        self.i32(off);
    }

    fn load_xmm_s(&mut self, xmm: u8, vreg: u32, is64: bool) {
        // movss/movsd xmmN, [r15 + disp32]
        self.b(if is64 { 0xF2 } else { 0xF3 });
        self.b(0x41);
        self.b(0x0F);
        self.b(0x10);
        self.b(0x87 | (xmm << 3));
        self.i32(V_OFF + (vreg as i32) * 16);
    }

    fn store_xmm0_v(&mut self, vreg: u32, is64: bool) {
        // xorps xmm3, xmm3; movss/movsd xmm3, xmm0; movups [r15 + disp32], xmm3
        self.bytes(&[0x0F, 0x57, 0xDB]);
        self.b(if is64 { 0xF2 } else { 0xF3 });
        self.bytes(&[0x0F, 0x10, 0xD8]);
        self.bytes(&[0x41, 0x0F, 0x11, 0x9F]);
        self.i32(V_OFF + (vreg as i32) * 16);
    }

    fn emit_prologue(&mut self) {
        // push r14; push r15; sub rsp, 8 (keeps 16-byte stack alignment for helper calls)
        // mov r15, rdi (cpu); mov r14, rsi (mem)
        self.bytes(&[0x41, 0x56, 0x41, 0x57, 0x48, 0x83, 0xEC, 0x08]);
        self.bytes(&[0x49, 0x89, 0xFF]); // mov r15, rdi
        self.bytes(&[0x49, 0x89, 0xF6]); // mov r14, rsi
    }

    fn emit_prologue_loop(&mut self) {
        // Same as emit_prologue, plus [rsp] = 1 for the self-loop iteration counter.
        self.bytes(&[0x41, 0x56, 0x41, 0x57, 0x48, 0x83, 0xEC, 0x08]);
        self.bytes(&[0x48, 0xC7, 0x04, 0x24, 0x01, 0x00, 0x00, 0x00]); // mov qword [rsp], 1
        self.bytes(&[0x49, 0x89, 0xFF]); // mov r15, rdi
        self.bytes(&[0x49, 0x89, 0xF6]); // mov r14, rsi
    }

    fn emit_epilogue_ret_rax(&mut self) {
        // add rsp, 8; pop r15; pop r14; ret
        self.bytes(&[0x48, 0x83, 0xC4, 0x08, 0x41, 0x5F, 0x41, 0x5E, 0xC3]);
    }

    fn emit_epilogue_loop_ret_rax(&mut self) {
        // mov rcx, [rsp]; mov [r15 + JIT_ITERS_OFF], rcx
        // add rsp, 8; pop r15; pop r14; ret
        self.bytes(&[0x48, 0x8B, 0x0C, 0x24]);
        self.bytes(&[0x49, 0x89, 0x8F]);
        self.i32(JIT_ITERS_OFF);
        self.bytes(&[0x48, 0x83, 0xC4, 0x08, 0x41, 0x5F, 0x41, 0x5E, 0xC3]);
    }

    fn emit_ret_pc(&mut self, next_pc: u64, is_loop: bool) {
        self.mov_rax_imm64(next_pc);
        if is_loop {
            self.emit_epilogue_loop_ret_rax();
        } else {
            self.emit_epilogue_ret_rax();
        }
    }

    /// Inline TLB lookup for guest address in `rax` (size `nbytes` = 1,2,4,8).
    /// On TLB hit, loads value directly into `rax` with zero function call.
    /// On miss or cross-page, falls back to `jit_mem_read` (which fills the TLB).
    fn emit_call_mem_read(&mut self, size: u64) {
        // mov r8, rax
        self.bytes(&[0x49, 0x89, 0xC0]);
        // mov r9d, eax; and r9d, 0xfff
        self.bytes(&[0x41, 0x89, 0xC1, 0x41, 0x81, 0xE1]);
        self.u32(0xFFF);
        // cmp r9d, (4096 - size)
        self.bytes(&[0x41, 0x81, 0xF9]);
        self.u32((4096 - size) as u32);
        // ja slow
        self.bytes(&[0x0F, 0x87]);
        let ja_patch = self.buf.len();
        self.i32(0);

        // mov rcx, r8; and rcx, -4096
        self.bytes(&[0x4C, 0x89, 0xC1, 0x48, 0x81, 0xE1]);
        self.i32(-4096);
        // mov rdx, r8; shr rdx, 12; and edx, TLB_MASK; shl edx, 4
        self.bytes(&[0x4C, 0x89, 0xC2, 0x48, 0xC1, 0xEA, 0x0C, 0x81, 0xE2]);
        self.u32(TLB_MASK as u32);
        self.bytes(&[0xC1, 0xE2, 0x04]);
        // add rdx, [r14 + TLB_PTR_OFF]
        self.bytes(&[0x49, 0x03, 0x96]);
        self.i32(TLB_PTR_OFF);
        // cmp [rdx], rcx
        self.bytes(&[0x48, 0x39, 0x0A]);
        // jne slow
        self.bytes(&[0x0F, 0x85]);
        let jne_patch = self.buf.len();
        self.i32(0);

        // hit: mov rdx, [rdx + 8]
        self.bytes(&[0x48, 0x8B, 0x52, 0x08]);
        // Load [rdx + r9] into rax
        match size {
            1 => self.bytes(&[0x42, 0x0F, 0xB6, 0x04, 0x0A]), // movzx eax, byte [rdx + r9]
            2 => self.bytes(&[0x42, 0x0F, 0xB7, 0x04, 0x0A]), // movzx eax, word [rdx + r9]
            4 => self.bytes(&[0x42, 0x8B, 0x04, 0x0A]),       // mov eax, dword [rdx + r9]
            8 => self.bytes(&[0x4A, 0x8B, 0x04, 0x0A]),       // mov rax, qword [rdx + r9]
            _ => unreachable!(),
        }
        // jmp done
        self.bytes(&[0xE9]);
        let jmp_done = self.buf.len();
        self.i32(0);

        // slow:
        let slow_pos = self.buf.len();
        self.bytes(&[0x4C, 0x89, 0xF7]); // mov rdi, r14
        self.bytes(&[0x4C, 0x89, 0xC6]); // mov rsi, r8
        self.bytes(&[0x48, 0xBA]);       // mov rdx, size
        self.u64(size);
        self.mov_rax_imm64(jit_mem_read as *const () as usize as u64);
        self.bytes(&[0xFF, 0xD0]);       // call rax

        // done:
        let done_pos = self.buf.len();
        let patch = |buf: &mut [u8], at: usize, target: usize| {
            let rel = (target as i64 - (at as i64 + 4)) as i32;
            buf[at..at + 4].copy_from_slice(&rel.to_le_bytes());
        };
        patch(&mut self.buf, ja_patch, slow_pos);
        patch(&mut self.buf, jne_patch, slow_pos);
        patch(&mut self.buf, jmp_done, done_pos);
    }

    /// Inline TLB lookup for guest address in `rax`, value in `rcx` (size `nbytes` = 1,2,4,8).
    /// On TLB hit, stores value directly to host page with zero function call.
    /// On miss or cross-page, falls back to `jit_mem_write` (which fills the TLB).
    fn emit_call_mem_write(&mut self, size: u64) {
        // mov r8, rax (addr); mov r10, rcx (val)
        self.bytes(&[0x49, 0x89, 0xC0, 0x49, 0x89, 0xCA]);
        // mov r9d, eax; and r9d, 0xfff
        self.bytes(&[0x41, 0x89, 0xC1, 0x41, 0x81, 0xE1]);
        self.u32(0xFFF);
        // cmp r9d, (4096 - size)
        self.bytes(&[0x41, 0x81, 0xF9]);
        self.u32((4096 - size) as u32);
        // ja slow
        self.bytes(&[0x0F, 0x87]);
        let ja_patch = self.buf.len();
        self.i32(0);

        // mov rcx, r8; and rcx, -4096
        self.bytes(&[0x4C, 0x89, 0xC1, 0x48, 0x81, 0xE1]);
        self.i32(-4096);
        // mov rdx, r8; shr rdx, 12; and edx, TLB_MASK; shl edx, 4
        self.bytes(&[0x4C, 0x89, 0xC2, 0x48, 0xC1, 0xEA, 0x0C, 0x81, 0xE2]);
        self.u32(TLB_MASK as u32);
        self.bytes(&[0xC1, 0xE2, 0x04]);
        // add rdx, [r14 + TLB_PTR_OFF]
        self.bytes(&[0x49, 0x03, 0x96]);
        self.i32(TLB_PTR_OFF);
        // cmp [rdx], rcx
        self.bytes(&[0x48, 0x39, 0x0A]);
        // jne slow
        self.bytes(&[0x0F, 0x85]);
        let jne_patch = self.buf.len();
        self.i32(0);

        // hit: mov rdx, [rdx + 8]
        self.bytes(&[0x48, 0x8B, 0x52, 0x08]);
        // Store r10 into [rdx + r9]
        match size {
            1 => self.bytes(&[0x46, 0x88, 0x14, 0x0A]),       // mov byte [rdx + r9], r10b
            2 => self.bytes(&[0x66, 0x46, 0x89, 0x14, 0x0A]), // mov word [rdx + r9], r10w
            4 => self.bytes(&[0x46, 0x89, 0x14, 0x0A]),       // mov dword [rdx + r9], r10d
            8 => self.bytes(&[0x4E, 0x89, 0x14, 0x0A]),       // mov qword [rdx + r9], r10
            _ => unreachable!(),
        }
        // jmp done
        self.bytes(&[0xE9]);
        let jmp_done = self.buf.len();
        self.i32(0);

        // slow:
        let slow_pos = self.buf.len();
        self.bytes(&[0x4C, 0x89, 0xF7]); // mov rdi, r14
        self.bytes(&[0x4C, 0x89, 0xC6]); // mov rsi, r8
        self.bytes(&[0x48, 0xBA]);       // mov rdx, size
        self.u64(size);
        self.bytes(&[0x4C, 0x89, 0xD1]); // mov rcx, r10
        self.mov_rax_imm64(jit_mem_write as *const () as usize as u64);
        self.bytes(&[0xFF, 0xD0]);       // call rax

        // done:
        let done_pos = self.buf.len();
        let patch = |buf: &mut [u8], at: usize, target: usize| {
            let rel = (target as i64 - (at as i64 + 4)) as i32;
            buf[at..at + 4].copy_from_slice(&rel.to_le_bytes());
        };
        patch(&mut self.buf, ja_patch, slow_pos);
        patch(&mut self.buf, jne_patch, slow_pos);
        patch(&mut self.buf, jmp_done, done_pos);
    }

    /// Capture host x86_64 `SF/ZF` after a bitwise op (`ANDS`/`TST`) into `cpu.nzcv`
    /// with ARM64 semantics (`N = SF`, `Z = ZF`, `C = 0`, `V = 0`).
    fn emit_store_nzcv_logic(&mut self) {
        self.bytes(&[0x41, 0x0F, 0x98, 0xC0]); // sets r8b
        self.bytes(&[0x41, 0x0F, 0x94, 0xC1]); // sete r9b
        self.bytes(&[0x45, 0x0F, 0xB6, 0xC0]); // movzx r8d, r8b
        self.bytes(&[0x41, 0xC1, 0xE0, 31]);   // shl r8d, 31 (N)
        self.bytes(&[0x45, 0x0F, 0xB6, 0xC9]); // movzx r9d, r9b
        self.bytes(&[0x41, 0xC1, 0xE1, 30]);   // shl r9d, 30 (Z)
        self.bytes(&[0x45, 0x09, 0xC8]);       // or r8d, r9d
        self.bytes(&[0x45, 0x89, 0x87]);       // mov [r15 + NZCV_OFF], r8d
        self.i32(NZCV_OFF);
    }

    /// Capture host x86_64 `SF/ZF/CF/OF` right after `add`/`sub` into `cpu.nzcv`
    /// using ARM64 carry semantics (`C = CF` for add, `C = !CF` for sub).
    fn emit_store_nzcv(&mut self, is_sub: bool) {
        self.bytes(&[0x41, 0x0F, 0x98, 0xC0]); // sets r8b
        self.bytes(&[0x41, 0x0F, 0x94, 0xC1]); // sete r9b
        self.bytes(&[0x41, 0x0F, if is_sub { 0x93 } else { 0x92 }, 0xC2]); // setnc/setc r10b
        self.bytes(&[0x41, 0x0F, 0x90, 0xC3]); // seto r11b
        self.bytes(&[0x45, 0x0F, 0xB6, 0xC0]); // movzx r8d, r8b
        self.bytes(&[0x41, 0xC1, 0xE0, 31]);   // shl r8d, 31 (N)
        self.bytes(&[0x45, 0x0F, 0xB6, 0xC9]); // movzx r9d, r9b
        self.bytes(&[0x41, 0xC1, 0xE1, 30]);   // shl r9d, 30 (Z)
        self.bytes(&[0x45, 0x0F, 0xB6, 0xD2]); // movzx r10d, r10b
        self.bytes(&[0x41, 0xC1, 0xE2, 29]);   // shl r10d, 29 (C)
        self.bytes(&[0x45, 0x0F, 0xB6, 0xDB]); // movzx r11d, r11b
        self.bytes(&[0x41, 0xC1, 0xE3, 28]);   // shl r11d, 28 (V)
        self.bytes(&[0x45, 0x09, 0xC8]);       // or r8d, r9d
        self.bytes(&[0x45, 0x09, 0xDA]);       // or r10d, r11d
        self.bytes(&[0x45, 0x09, 0xD0]);       // or r8d, r10d
        self.bytes(&[0x45, 0x89, 0x87]);       // mov [r15 + NZCV_OFF], r8d
        self.i32(NZCV_OFF);
    }

    /// Evaluate ARM64 condition `cond` (0..=15) from `cpu.nzcv` into `al` (0 or 1).
    /// Clobbers `ecx`, `r8d`, `r9d`, `r10d`.
    fn emit_eval_cond_al(&mut self, cond: u32) {
        // mov ecx, [r15 + NZCV_OFF]
        self.bytes(&[0x41, 0x8B, 0x8F]);
        self.i32(NZCV_OFF);
        // Extract N -> r8d (bit 31), Z -> r9d (bit 30), C -> r10d (bit 29), V -> r11d (bit 28)
        self.bytes(&[0x41, 0x89, 0xC8, 0x41, 0xC1, 0xE8, 31]);                   // r8d = N
        self.bytes(&[0x41, 0x89, 0xC9, 0x41, 0xC1, 0xE9, 30, 0x41, 0x83, 0xE1, 1]); // r9d = Z
        self.bytes(&[0x41, 0x89, 0xCA, 0x41, 0xC1, 0xEA, 29, 0x41, 0x83, 0xE2, 1]); // r10d = C
        self.bytes(&[0x41, 0x89, 0xCB, 0x41, 0xC1, 0xEB, 28, 0x41, 0x83, 0xE3, 1]); // r11d = V
        match cond >> 1 {
            0 => self.bytes(&[0x44, 0x89, 0xC8]),                   // EQ/NE: Z
            1 => self.bytes(&[0x44, 0x89, 0xD0]),                   // CS/CC: C
            2 => self.bytes(&[0x44, 0x89, 0xC0]),                   // MI/PL: N
            3 => self.bytes(&[0x44, 0x89, 0xD8]),                   // VS/VC: V
            4 => { // HI/LS: C == 1 && Z == 0
                self.bytes(&[0x41, 0x83, 0xF1, 1]);                 // r9d = !Z
                self.bytes(&[0x45, 0x21, 0xCA]);                    // r10d = C & !Z
                self.bytes(&[0x44, 0x89, 0xD0]);                    // eax = r10d
            }
            5 => { // GE/LT: N == V -> !(N ^ V)
                self.bytes(&[0x45, 0x31, 0xD8]);                    // r8d = N ^ V
                self.bytes(&[0x41, 0x83, 0xF0, 1]);                 // r8d = !(N ^ V)
                self.bytes(&[0x44, 0x89, 0xC0]);                    // eax = r8d
            }
            6 => { // GT/LE: Z == 0 && N == V
                self.bytes(&[0x45, 0x31, 0xD8]);                    // r8d = N ^ V
                self.bytes(&[0x41, 0x83, 0xF0, 1]);                 // r8d = N == V
                self.bytes(&[0x41, 0x83, 0xF1, 1]);                 // r9d = !Z
                self.bytes(&[0x45, 0x21, 0xC8]);                    // r8d &= r9d
                self.bytes(&[0x44, 0x89, 0xC0]);                    // eax = r8d
            }
            7 => self.bytes(&[0xB8, 0x01, 0x00, 0x00, 0x00]),       // AL/NV: always true (NV handled as 1 below)
            _ => unreachable!(),
        }
        if (cond & 1) != 0 && cond != 15 {
            self.bytes(&[0x83, 0xF0, 1]); // xor eax, 1
        }
    }

    /// Apply AArch64 shift (`0=LSL`, `1=LSR`, `2=ASR`, `3=ROR`) by `imm6` to `rcx` (width `sf`).
    fn emit_shift_rcx_imm(&mut self, sf: bool, shift: u32, imm6: u32) {
        if imm6 == 0 {
            return;
        }
        let op_ext = match shift {
            0 => 0xE1, // shl rcx, imm8
            1 => 0xE9, // shr rcx, imm8
            2 => 0xF9, // sar rcx, imm8
            3 => 0xC9, // ror rcx, imm8
            _ => unreachable!(),
        };
        if sf {
            self.bytes(&[0x48, 0xC1, op_ext, imm6 as u8]);
        } else {
            self.bytes(&[0xC1, op_ext, imm6 as u8]);
        }
    }

    /// Read ARM64 `decode_bit_masks` (`immr`, `imms`, `n`, `sf`) — minimal exact version.
    fn decode_bit_mask(sf: bool, n: u32, immr: u32, imms: u32) -> Option<u64> {
        let len = if n == 1 {
            6
        } else {
            let not_imms = (!imms) & 0x3F;
            if not_imms == 0 { return None; }
            31 - not_imms.leading_zeros()
        };
        if len < 1 { return None; }
        let levels = (1u32 << len) - 1;
        let s = imms & levels;
        let r = immr & levels;
        if s == levels { return None; }
        let esize = 1u32 << len;
        let welem = if s + 1 == 64 { u64::MAX } else { (1u64 << (s + 1)) - 1 };
        let rotated = if r == 0 {
            welem
        } else if esize == 64 {
            welem.rotate_right(r)
        } else {
            let mask = (1u64 << esize) - 1;
            ((welem >> r) | (welem << (esize - r))) & mask
        };
        let mut out = 0u64;
        let mut pos = 0u32;
        let total = if sf { 64 } else { 32 };
        while pos < total {
            out |= rotated << pos;
            pos += esize;
        }
        Some(if sf { out } else { out & 0xFFFF_FFFF })
    }

    /// Emit one AArch64 instruction. Returns `Ok(Some(branch_target))` for a
    /// block-terminating branch, `Ok(None)` to continue the block, or `Err(())`
    /// if the instruction is not lowered yet.
    fn lower(&mut self, pc: u64, instr: u32) -> Result<Option<u64>, ()> {
        // ADR / ADRP (PC-relative constant address)
        if (instr & 0x1F00_0000) == 0x1000_0000 {
            let is_adrp = (instr >> 31) != 0;
            let immlo = ((instr >> 29) & 3) as i64;
            let immhi = ((instr >> 5) & 0x7FFFF) as i64;
            let imm21 = (((immhi << 2) | immlo) << 43) >> 43;
            let addr = if is_adrp {
                (pc & !0xFFF).wrapping_add((imm21 << 12) as u64)
            } else {
                pc.wrapping_add(imm21 as u64)
            };
            let rd = instr & 31;
            self.mov_rax_imm64(addr);
            self.store_rax(rd, true, false);
            return Ok(None);
        }
        // B (unconditional relative branch)
        if (instr & 0xFC00_0000) == 0x1400_0000 {
            let imm26 = (instr & 0x03FF_FFFF) as i64;
            let disp = ((imm26 << 38) >> 36) as i64;
            let target = (pc as i64).wrapping_add(disp) as u64;
            return Ok(Some(target));
        }
        // BL (branch with link)
        if (instr & 0xFC00_0000) == 0x9400_0000 {
            let imm26 = (instr & 0x03FF_FFFF) as i64;
            let disp = ((imm26 << 38) >> 36) as i64;
            let target = (pc as i64).wrapping_add(disp) as u64;
            self.mov_rax_imm64(pc.wrapping_add(4));
            self.store_rax(30, true, false);
            return Ok(Some(target));
        }
        // BR Xn / RET Xn
        if (instr & 0xFFFF_FC1F) == 0xD61F_0000 || (instr & 0xFFFF_FC1F) == 0xD65F_0000 {
            let rn = (instr >> 5) & 31;
            self.load_rax(rn, true, false);
            return Ok(Some(u64::MAX));
        }
        // BLR Xn (branch with link to register; load target before writing X30 in case rn == 30)
        if (instr & 0xFFFF_FC1F) == 0xD63F_0000 {
            let rn = (instr >> 5) & 31;
            self.load_rax(rn, true, false);
            self.mov_rcx_imm64(pc.wrapping_add(4));
            self.bytes(&[0x49, 0x89, 0x8F]); // mov [r15 + REGS_OFF + 30*8], rcx
            self.i32(REGS_OFF + 30 * 8);
            return Ok(Some(u64::MAX));
        }
        // MRS Xt, TPIDR_EL0 (0xD53B_D040)
        if (instr & 0xFFFF_FFE0) == 0xD53B_D040 {
            let rt = instr & 31;
            // mov rax, [r15 + TPIDR_OFF]
            self.bytes(&[0x49, 0x8B, 0x87]);
            self.i32(TPIDR_OFF);
            self.store_rax(rt, true, false);
            return Ok(None);
        }
        // HINT / NOP / PACIASP / AUTIASP / BTI (0xD503_201F) — no-op without pointer auth
        if (instr & 0xFFFF_F01F) == 0xD503_201F {
            return Ok(None);
        }
        // LDRSW Xt, [Xn|SP, #uimm12] (unsigned scaled 32-bit sign-extending load)
        if (instr & 0xFFC0_0000) == 0xB980_0000 {
            let uimm12 = ((instr >> 10) & 0xFFF) as u64 * 4;
            let rn = (instr >> 5) & 31;
            let rt = instr & 31;
            self.load_rax(rn, true, true);
            if uimm12 != 0 {
                self.mov_rcx_imm64(uimm12);
                self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
            }
            self.emit_call_mem_read(4);
            self.bytes(&[0x48, 0x63, 0xC0]); // movsxd rax, eax
            self.store_rax(rt, true, false);
            return Ok(None);
        }
        // UDIV Wd/Xd, Wn/Xn, Wm/Xm (returns 0 on divide-by-zero per ARMv8 spec)
        if (instr & 0x7FE0_FC00) == 0x1AC0_0800 {
            let sf = (instr >> 31) != 0;
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rcx(rm, sf);
            if sf {
                self.bytes(&[0x48, 0x85, 0xC9]); // test rcx, rcx
            } else {
                self.bytes(&[0x85, 0xC9]); // test ecx, ecx
            }
            // jz .div_zero
            let jz_pos = self.buf.len();
            self.bytes(&[0x74, 0x00]);
            self.load_rax(rn, sf, false);
            self.bytes(&[0x31, 0xD2]); // xor edx, edx
            if sf {
                self.bytes(&[0x48, 0xF7, 0xF1]); // div rcx
            } else {
                self.bytes(&[0xF7, 0xF1]); // div ecx
            }
            let jmp_done = self.buf.len();
            self.bytes(&[0xEB, 0x00]);
            // .div_zero:
            let dz_off = self.buf.len();
            self.buf[jz_pos + 1] = (dz_off - (jz_pos + 2)) as u8;
            self.bytes(&[0x31, 0xC0]); // xor eax, eax
            let done_off = self.buf.len();
            self.buf[jmp_done + 1] = (done_off - (jmp_done + 2)) as u8;
            self.store_rax(rd, sf, false);
            return Ok(None);
        }
        // B.cond
        if (instr & 0xFF00_0010) == 0x5400_0000 {
            let imm19 = ((instr >> 5) & 0x7FFFF) as i64;
            let disp = ((imm19 << 45) >> 43) as i64;
            let taken = (pc as i64).wrapping_add(disp) as u64;
            let fall = pc.wrapping_add(4);
            let cond = instr & 0xF;
            self.emit_eval_cond_al(cond);
            self.bytes(&[0x85, 0xC0]); // test eax, eax
            self.mov_rax_imm64(taken);
            self.mov_rcx_imm64(fall);
            self.bytes(&[0x48, 0x0F, 0x44, 0xC1]); // cmove rax, rcx (if false, take fall)
            return Ok(Some(u64::MAX));
        }
        // CBZ / CBNZ (compare and branch on zero/non-zero) — terminates block with exact target
        if (instr & 0x7E00_0000) == 0x3400_0000 {
            let sf = (instr >> 31) != 0;
            let is_nz = ((instr >> 24) & 1) != 0;
            let imm19 = ((instr >> 5) & 0x7FFFF) as i64;
            let disp = ((imm19 << 45) >> 43) as i64;
            let taken = (pc as i64).wrapping_add(disp) as u64;
            let fall = pc.wrapping_add(4);
            let rt = instr & 31;
            self.load_rax(rt, sf, false);
            self.bytes(&[0x48, 0x85, 0xC0]); // test rax, rax
            self.mov_rax_imm64(taken);
            self.mov_rcx_imm64(fall);
            if is_nz {
                self.bytes(&[0x48, 0x0F, 0x44, 0xC1]); // cmove rax, rcx (if zero, take fall)
            } else {
                self.bytes(&[0x48, 0x0F, 0x45, 0xC1]); // cmovne rax, rcx (if non-zero, take fall)
            }
            return Ok(Some(u64::MAX)); // sentinel: rax already set
        }
        // TBZ / TBNZ (test bit and branch on zero/non-zero)
        if (instr & 0x7E00_0000) == 0x3600_0000 {
            let b5 = (instr >> 31) & 1;
            let is_nz = ((instr >> 24) & 1) != 0;
            let b40 = (instr >> 19) & 0x1F;
            let bit = (b5 << 5) | b40;
            let imm14 = ((instr >> 5) & 0x3FFF) as i64;
            let disp = ((imm14 << 50) >> 48) as i64;
            let taken = (pc as i64).wrapping_add(disp) as u64;
            let fall = pc.wrapping_add(4);
            let rt = instr & 31;
            self.load_rax(rt, b5 != 0, false);
            if bit != 0 {
                self.bytes(&[0x48, 0xC1, 0xE8, bit as u8]); // shr rax, bit
            }
            self.bytes(&[0xA8, 0x01]); // test al, 1
            self.mov_rax_imm64(taken);
            self.mov_rcx_imm64(fall);
            if is_nz {
                self.bytes(&[0x48, 0x0F, 0x44, 0xC1]); // cmove rax, rcx (if 0, fall)
            } else {
                self.bytes(&[0x48, 0x0F, 0x45, 0xC1]); // cmovne rax, rcx (if 1, fall)
            }
            return Ok(Some(u64::MAX));
        }
        // LDP / STP (FP/SIMD scalar S/D: post-index, signed offset, pre-index)
        if (instr & 0x3E00_0000) == 0x2C00_0000 {
            let opc = (instr >> 30) & 3;
            let mode = (instr >> 23) & 3;
            if (opc != 0 && opc != 1) || mode == 0 { return Err(()); }
            let is64 = opc == 1;
            let is_load = ((instr >> 22) & 1) != 0;
            let scale = if is64 { 3 } else { 2 };
            let nbytes = 1u64 << scale;
            let imm7 = ((instr >> 15) & 0x7F) as i64;
            let imm = ((imm7 << 57) >> 57) << scale;
            let rt2 = (instr >> 10) & 31;
            let rn = (instr >> 5) & 31;
            let rt = instr & 31;
            self.load_rax(rn, true, true);
            if mode == 2 || mode == 3 {
                if imm != 0 {
                    self.mov_rcx_imm64(imm as u64);
                    self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
                }
                if mode == 3 {
                    self.store_rax(rn, true, true);
                }
            }
            self.bytes(&[0x50, 0x48, 0x83, 0xEC, 0x08]); // push rax; sub rsp, 8
            if is_load {
                self.emit_call_mem_read(nbytes);
                if !is64 { self.bytes(&[0x89, 0xC0]); }
                self.bytes(&[0x49, 0x89, 0x87]);
                self.i32(V_OFF + (rt as i32) * 16);
                self.bytes(&[0x49, 0xC7, 0x87]);
                self.i32(V_OFF + (rt as i32) * 16 + 8);
                self.i32(0);
                self.bytes(&[0x48, 0x8B, 0x44, 0x24, 0x08]); // mov rax, [rsp+8]
                self.mov_rcx_imm64(nbytes);
                self.bytes(&[0x48, 0x01, 0xC8]);
                self.emit_call_mem_read(nbytes);
                if !is64 { self.bytes(&[0x89, 0xC0]); }
                self.bytes(&[0x49, 0x89, 0x87]);
                self.i32(V_OFF + (rt2 as i32) * 16);
                self.bytes(&[0x49, 0xC7, 0x87]);
                self.i32(V_OFF + (rt2 as i32) * 16 + 8);
                self.i32(0);
            } else {
                self.bytes(&[0x49, 0x8B, 0x8F]);
                self.i32(V_OFF + (rt as i32) * 16);
                self.emit_call_mem_write(nbytes);
                self.bytes(&[0x48, 0x8B, 0x44, 0x24, 0x08]); // mov rax, [rsp+8]
                self.mov_rcx_imm64(nbytes);
                self.bytes(&[0x48, 0x01, 0xC8]);
                self.bytes(&[0x49, 0x8B, 0x8F]);
                self.i32(V_OFF + (rt2 as i32) * 16);
                self.emit_call_mem_write(nbytes);
            }
            self.bytes(&[0x48, 0x83, 0xC4, 0x08, 0x58]); // add rsp, 8; pop rax
            if mode == 1 {
                if imm != 0 {
                    self.mov_rcx_imm64(imm as u64);
                    self.bytes(&[0x48, 0x01, 0xC8]);
                }
                self.store_rax(rn, true, true);
            }
            return Ok(None);
        }
        // LDP / STP (integer 32-bit & 64-bit: post-index, signed offset, pre-index)
        if (instr & 0x3E00_0000) == 0x2800_0000 {
            let opc = (instr >> 30) & 3;
            let mode = (instr >> 23) & 3;
            if (opc != 0 && opc != 2) || mode == 0 { return Err(()); }
            let is64 = opc == 2;
            let is_load = ((instr >> 22) & 1) != 0;
            let scale = if is64 { 3 } else { 2 };
            let nbytes = 1u64 << scale;
            let imm7 = ((instr >> 15) & 0x7F) as i64;
            let imm = ((imm7 << 57) >> 57) << scale;
            let rt2 = (instr >> 10) & 31;
            let rn = (instr >> 5) & 31;
            let rt = instr & 31;
            // Compute effective addr in rax
            self.load_rax(rn, true, true);
            if mode == 2 || mode == 3 {
                if imm != 0 {
                    self.mov_rcx_imm64(imm as u64);
                    self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
                }
                if mode == 3 {
                    self.store_rax(rn, true, true); // pre-index writeback
                }
            }
            // Save addr on host stack (16-byte aligned: push rax; sub rsp, 8)
            self.bytes(&[0x50, 0x48, 0x83, 0xEC, 0x08]);
            if is_load {
                self.emit_call_mem_read(nbytes);
                self.store_rax(rt, is64, false);
                // Reload addr from [rsp + 8] and add nbytes
                self.bytes(&[0x48, 0x8B, 0x44, 0x24, 0x08]); // mov rax, [rsp+8]
                self.mov_rcx_imm64(nbytes);
                self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
                self.emit_call_mem_read(nbytes);
                self.store_rax(rt2, is64, false);
            } else {
                self.load_rcx(rt, is64);
                self.emit_call_mem_write(nbytes);
                self.bytes(&[0x48, 0x8B, 0x44, 0x24, 0x08]); // mov rax, [rsp+8]
                self.mov_rcx_imm64(nbytes);
                self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
                self.load_rcx(rt2, is64);
                self.emit_call_mem_write(nbytes);
            }
            // Restore addr and pop alignment pad
            self.bytes(&[0x48, 0x83, 0xC4, 0x08, 0x58]); // add rsp, 8; pop rax
            if mode == 1 {
                if imm != 0 {
                    self.mov_rcx_imm64(imm as u64);
                    self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
                }
                self.store_rax(rn, true, true); // post-index writeback
            }
            return Ok(None);
        }
        // LDR / STR (unsigned offset): integer (8/16/32/64) and FP/SIMD scalar S/D
        if (instr & 0x3B00_0000) == 0x3900_0000 {
            let size = (instr >> 30) & 3;
            let is_fp = ((instr >> 26) & 1) != 0;
            let opc = (instr >> 22) & 3;
            if is_fp && size < 2 { return Err(()); }
            let nbytes = 1u64 << size;
            let imm12 = ((instr >> 10) & 0xFFF) as u64;
            let offset = imm12 * nbytes;
            let rn = (instr >> 5) & 31;
            let rt = instr & 31;
            let is_store = opc == 0;
            let is_load_u = opc == 1;
            if !is_store && !is_load_u { return Err(()); }
            self.load_rax(rn, true, true);
            if offset != 0 {
                self.mov_rcx_imm64(offset);
                self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
            }
            if is_store {
                if is_fp {
                    // mov rcx, [r15 + V_OFF + rt*16]
                    self.bytes(&[0x49, 0x8B, 0x8F]);
                    self.i32(V_OFF + (rt as i32) * 16);
                } else {
                    self.load_rcx(rt, size == 3);
                }
                self.emit_call_mem_write(nbytes);
            } else {
                self.emit_call_mem_read(nbytes);
                if is_fp {
                    // Zero upper bits of Vd and write low 32/64 bits.
                    if size == 2 {
                        self.bytes(&[0x89, 0xC0]); // zero-extend 32->64
                    }
                    self.bytes(&[0x49, 0x89, 0x87]);
                    self.i32(V_OFF + (rt as i32) * 16);
                    self.bytes(&[0x49, 0xC7, 0x87]); // mov qword [r15 + disp32], 0
                    self.i32(V_OFF + (rt as i32) * 16 + 8);
                    self.i32(0);
                } else {
                    self.store_rax(rt, size == 3, false);
                }
            }
            return Ok(None);
        }
        // LDR / STR (register offset, option = UXTW(2), UXTX(3), SXTW(6), SXTX(7))
        if (instr & 0x3B20_0C00) == 0x3820_0800 {
            let opt = (instr >> 13) & 7;
            if !matches!(opt, 2 | 3 | 6 | 7) { return Err(()); }
            let size = (instr >> 30) & 3;
            let is_fp = ((instr >> 26) & 1) != 0;
            let opc = (instr >> 22) & 3;
            let shift_bit = ((instr >> 12) & 1) != 0;
            if is_fp && size < 2 { return Err(()); }
            let nbytes = 1u64 << size;
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rt = instr & 31;
            let is_store = opc == 0;
            let is_load_u = opc == 1;
            if !is_store && !is_load_u { return Err(()); }
            self.load_rax(rn, true, true);
            match opt {
                2 => self.load_rcx(rm, false),            // UXTW: zero-extended wRm
                6 => {                                    // SXTW: sign-extended wRm
                    self.load_rcx(rm, false);
                    self.bytes(&[0x48, 0x63, 0xC9]);      // movsxd rcx, ecx
                }
                _ => self.load_rcx(rm, true),             // UXTX / SXTX: full xRm
            }
            if shift_bit && size > 0 {
                self.bytes(&[0x48, 0xC1, 0xE1, size as u8]); // shl rcx, size
            }
            self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
            if is_store {
                if is_fp {
                    self.bytes(&[0x49, 0x8B, 0x8F]);
                    self.i32(V_OFF + (rt as i32) * 16);
                } else {
                    self.load_rcx(rt, size == 3);
                }
                self.emit_call_mem_write(nbytes);
            } else {
                self.emit_call_mem_read(nbytes);
                if is_fp {
                    if size == 2 {
                        self.bytes(&[0x89, 0xC0]);
                    }
                    self.bytes(&[0x49, 0x89, 0x87]);
                    self.i32(V_OFF + (rt as i32) * 16);
                    self.bytes(&[0x49, 0xC7, 0x87]);
                    self.i32(V_OFF + (rt as i32) * 16 + 8);
                    self.i32(0);
                } else {
                    self.store_rax(rt, size == 3, false);
                }
            }
            return Ok(None);
        }
        // ADD / ADDS / SUB / SUBS (extended register)
        if (instr & 0x1FE0_0000) == 0x0B20_0000 {
            let sf = (instr >> 31) != 0;
            let is_sub = ((instr >> 30) & 1) != 0;
            let set_flags = ((instr >> 29) & 1) != 0;
            let rm = (instr >> 16) & 31;
            let opt = (instr >> 13) & 7;
            let imm3 = (instr >> 10) & 7;
            if imm3 > 4 { return Err(()); }
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, true);
            self.load_rcx(rm, sf && (opt == 3 || opt == 7));
            match opt {
                0 => self.bytes(&[0x48, 0x0F, 0xB6, 0xC9]), // movzx rcx, cl (UXTB)
                1 => self.bytes(&[0x48, 0x0F, 0xB7, 0xC9]), // movzx rcx, cx (UXTH)
                2 => self.bytes(&[0x89, 0xC9]),             // mov ecx, ecx  (UXTW)
                3 | 7 => {}                                 // UXTX / SXTX
                4 => self.bytes(&[0x48, 0x0F, 0xBE, 0xC9]), // movsx rcx, cl (SXTB)
                5 => self.bytes(&[0x48, 0x0F, 0xBF, 0xC9]), // movsx rcx, cx (SXTH)
                6 => self.bytes(&[0x48, 0x63, 0xC9]),       // movsxd rcx, ecx (SXTW)
                _ => unreachable!(),
            }
            if imm3 > 0 {
                self.bytes(&[0x48, 0xC1, 0xE1, imm3 as u8]); // shl rcx, imm3
            }
            match (sf, is_sub) {
                (true, true) => self.bytes(&[0x48, 0x29, 0xC8]),  // sub rax, rcx
                (true, false) => self.bytes(&[0x48, 0x01, 0xC8]), // add rax, rcx
                (false, true) => self.bytes(&[0x29, 0xC8]),       // sub eax, ecx
                (false, false) => self.bytes(&[0x01, 0xC8]),      // add eax, ecx
            }
            if set_flags {
                self.emit_store_nzcv(is_sub);
            }
            self.store_rax(rd, sf, !set_flags);
            return Ok(None);
        }
        // SBFM (ASR imm, SXTB, SXTH, SXTW, SBFX, SBFIZ)
        if (instr & 0x7F80_0000) == 0x1300_0000 {
            let sf = (instr >> 31) != 0;
            let n = (instr >> 22) & 1;
            if (sf && n == 0) || (!sf && n != 0) { return Err(()); }
            let immr = (instr >> 16) & 0x3F;
            let imms = (instr >> 10) & 0x3F;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            let bits = if sf { 64 } else { 32 };
            if immr >= bits || imms >= bits { return Err(()); }
            self.load_rax(rn, sf, false);
            if imms >= immr {
                // Extract bits [immr..=imms] and sign-extend from bit (imms - immr)
                let width = imms - immr + 1;
                let shl = 64 - width;
                let lsr_plus_shl = shl - immr;
                if imms == bits - 1 && immr > 0 {
                    // Pure ASR immr!
                    if sf {
                        self.bytes(&[0x48, 0xC1, 0xF8, immr as u8]); // sar rax, immr
                    } else {
                        self.bytes(&[0xC1, 0xF8, immr as u8]);       // sar eax, immr
                    }
                } else {
                    // Shift left to put MSB of field at bit 63, then arithmetic shift right.
                    if lsr_plus_shl < 64 {
                        self.bytes(&[0x48, 0xC1, 0xE0, lsr_plus_shl as u8]); // shl rax, 64-(imms+1)
                    }
                    if shl > 0 && shl < 64 {
                        self.bytes(&[0x48, 0xC1, 0xF8, shl as u8]); // sar rax, 64-width
                    }
                }
            } else {
                // SBFIZ: sign-extend low (imms+1) bits and shift left by (bits - immr)
                let width = imms + 1;
                let sxt_sh = 64 - width;
                let shift = bits - immr;
                self.bytes(&[0x48, 0xC1, 0xE0, sxt_sh as u8]); // shl rax, 64-width
                self.bytes(&[0x48, 0xC1, 0xF8, sxt_sh as u8]); // sar rax, 64-width
                if sf {
                    self.bytes(&[0x48, 0xC1, 0xE0, shift as u8]); // shl rax, shift
                } else {
                    self.bytes(&[0xC1, 0xE0, shift as u8]);       // shl eax, shift
                }
            }
            self.store_rax(rd, sf, false);
            return Ok(None);
        }
        // ADD / ADDS / SUB / SUBS (immediate)
        if (instr & 0x1F80_0000) == 0x1100_0000 {
            let sf = (instr >> 31) != 0;
            let is_sub = ((instr >> 30) & 1) != 0;
            let set_flags = ((instr >> 29) & 1) != 0;
            let shift = ((instr >> 22) & 1) != 0;
            let imm12 = ((instr >> 10) & 0xFFF) as u64;
            let imm = if shift { imm12 << 12 } else { imm12 };
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, true);
            self.mov_rcx_imm64(imm);
            match (sf, is_sub) {
                (true, true) => self.bytes(&[0x48, 0x29, 0xC8]),  // sub rax, rcx
                (true, false) => self.bytes(&[0x48, 0x01, 0xC8]), // add rax, rcx
                (false, true) => self.bytes(&[0x29, 0xC8]),       // sub eax, ecx
                (false, false) => self.bytes(&[0x01, 0xC8]),      // add eax, ecx
            }
            if set_flags {
                self.emit_store_nzcv(is_sub);
            }
            self.store_rax(rd, sf, !set_flags);
            return Ok(None);
        }
        // MOVZ / MOVN / MOVK (move wide immediate)
        if (instr & 0x1F80_0000) == 0x1280_0000 {
            let sf = (instr >> 31) != 0;
            let opc = (instr >> 29) & 3;
            let hw = (instr >> 21) & 3;
            if !sf && hw >= 2 { return Err(()); }
            let imm16 = ((instr >> 5) & 0xFFFF) as u64;
            let shift = hw * 16;
            let rd = instr & 31;
            match opc {
                2 => { // MOVZ
                    let val = imm16 << shift;
                    self.mov_rax_imm64(if sf { val } else { val & 0xFFFF_FFFF });
                    self.store_rax(rd, sf, false);
                    return Ok(None);
                }
                0 => { // MOVN
                    let val = !(imm16 << shift);
                    self.mov_rax_imm64(if sf { val } else { val & 0xFFFF_FFFF });
                    self.store_rax(rd, sf, false);
                    return Ok(None);
                }
                3 => { // MOVK
                    self.load_rax(rd, sf, false);
                    let clear = !(0xFFFFu64 << shift);
                    self.mov_rcx_imm64(clear);
                    self.bytes(&[0x48, 0x21, 0xC8]); // and rax, rcx
                    self.mov_rcx_imm64(imm16 << shift);
                    self.bytes(&[0x48, 0x09, 0xC8]); // or rax, rcx
                    self.store_rax(rd, sf, false);
                    return Ok(None);
                }
                _ => return Err(()),
            }
        }
        // LDR / STR (unscaled LDUR/STUR, post-index, pre-index) — unsigned int (8/16/32/64) and FP/SIMD scalar S/D
        if (instr & 0x3B20_0000) == 0x3800_0000 {
            let size = (instr >> 30) & 3;
            let is_fp = ((instr >> 26) & 1) != 0;
            let opc = (instr >> 22) & 3;
            let idx_mode = (instr >> 10) & 3; // 0=unscaled, 1=post-index, 3=pre-index
            if idx_mode == 2 || (is_fp && size < 2) { return Err(()); }
            let is_store = opc == 0;
            let is_load_u = opc == 1;
            if !is_store && !is_load_u { return Err(()); }
            let nbytes = 1u64 << size;
            let imm9 = (((instr >> 12) & 0x1FF) as i64) << 55 >> 55;
            let rn = (instr >> 5) & 31;
            let rt = instr & 31;
            self.load_rax(rn, true, true);
            if idx_mode == 0 || idx_mode == 3 {
                // effective address = rn + imm9
                self.mov_rcx_imm64(imm9 as u64);
                self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
            }
            if idx_mode == 3 {
                // pre-index writeback
                self.store_rax(rn, true, true);
            }
            if is_store {
                if is_fp {
                    self.bytes(&[0x49, 0x8B, 0x8F]);
                    self.i32(V_OFF + (rt as i32) * 16);
                } else {
                    self.load_rcx(rt, size == 3);
                }
                self.emit_call_mem_write(nbytes);
            } else {
                self.emit_call_mem_read(nbytes);
                if is_fp {
                    if size == 2 {
                        self.bytes(&[0x89, 0xC0]); // zero-extend 32->64
                    }
                    self.bytes(&[0x49, 0x89, 0x87]);
                    self.i32(V_OFF + (rt as i32) * 16);
                    self.bytes(&[0x49, 0xC7, 0x87]);
                    self.i32(V_OFF + (rt as i32) * 16 + 8);
                    self.i32(0);
                } else {
                    self.store_rax(rt, size == 3, false);
                }
            }
            if idx_mode == 1 {
                // post-index writeback: rn = rn + imm9
                self.load_rax(rn, true, true);
                self.mov_rcx_imm64(imm9 as u64);
                self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
                self.store_rax(rn, true, true);
            }
            return Ok(None);
        }
        // UBFM (covers LSL imm, LSR imm, UBFX, UXTB, UXTH)
        if (instr & 0x1F80_0000) == 0x1300_0000 && ((instr >> 29) & 3) == 2 {
            let sf = (instr >> 31) != 0;
            let n = (instr >> 22) & 1;
            if (sf && n != 1) || (!sf && n != 0) { return Err(()); }
            let immr = (instr >> 16) & 0x3F;
            let imms = (instr >> 10) & 0x3F;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, false);
            let bits = if sf { 64 } else { 32 };
            if imms >= immr {
                // UBFX: (src >> immr) & ((1 << (imms - immr + 1)) - 1)
                if immr != 0 {
                    if sf {
                        self.bytes(&[0x48, 0xC1, 0xE8, immr as u8]); // shr rax, immr
                    } else {
                        self.bytes(&[0xC1, 0xE8, immr as u8]);       // shr eax, immr
                    }
                }
                let width = imms - immr + 1;
                if width < bits {
                    let mask = (1u64 << width) - 1;
                    self.mov_rcx_imm64(mask);
                    self.bytes(&[0x48, 0x21, 0xC8]); // and rax, rcx
                }
            } else {
                // LSL / insert low (imms + 1) bits shifted left by (bits - immr)
                let width = imms + 1;
                let shift = bits - immr;
                if width < bits {
                    let mask = (1u64 << width) - 1;
                    self.mov_rcx_imm64(mask);
                    self.bytes(&[0x48, 0x21, 0xC8]); // and rax, rcx
                }
                if sf {
                    self.bytes(&[0x48, 0xC1, 0xE0, shift as u8]); // shl rax, shift
                } else {
                    self.bytes(&[0xC1, 0xE0, shift as u8]);       // shl eax, shift
                }
            }
            self.store_rax(rd, sf, false);
            return Ok(None);
        }
        // Logical immediate (AND / ORR / EOR / ANDS)
        if (instr & 0x1F80_0000) == 0x1200_0000 {
            let sf = (instr >> 31) != 0;
            let opc = (instr >> 29) & 3;
            let n = (instr >> 22) & 1;
            if !sf && n != 0 { return Err(()); }
            let immr = (instr >> 16) & 0x3F;
            let imms = (instr >> 10) & 0x3F;
            let Some(imm) = Self::decode_bit_mask(sf, n, immr, imms) else { return Err(()) };
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, false);
            self.mov_rcx_imm64(imm);
            match opc {
                0 => self.bytes(&[0x48, 0x21, 0xC8]), // and rax, rcx
                1 => self.bytes(&[0x48, 0x09, 0xC8]), // or rax, rcx
                2 => self.bytes(&[0x48, 0x31, 0xC8]), // xor rax, rcx
                3 => {
                    if sf {
                        self.bytes(&[0x48, 0x21, 0xC8]); // and rax, rcx
                    } else {
                        self.bytes(&[0x21, 0xC8]);       // and eax, ecx
                    }
                    self.emit_store_nzcv_logic();
                    self.store_rax(rd, sf, false);
                    return Ok(None);
                }
                _ => unreachable!(),
            }
            self.store_rax(rd, sf, true);
            return Ok(None);
        }
        // MADD / MSUB (covers MUL, MNEG)
        if (instr & 0x7FE0_0000) == 0x1B00_0000 {
            let sf = (instr >> 31) != 0;
            let is_sub = ((instr >> 15) & 1) != 0;
            let rm = (instr >> 16) & 31;
            let ra = (instr >> 10) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, false);
            self.load_rcx(rm, sf);
            if sf {
                self.bytes(&[0x48, 0x0F, 0xAF, 0xC1]); // imul rax, rcx
            } else {
                self.bytes(&[0x0F, 0xAF, 0xC1]);       // imul eax, ecx
            }
            if ra != 31 || is_sub {
                self.load_rcx(ra, sf);
                if is_sub {
                    // ra - rn*rm
                    self.bytes(&[0x48, 0x29, 0xC1]); // sub rcx, rax
                    self.bytes(&[0x48, 0x89, 0xC8]); // mov rax, rcx
                } else {
                    self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
                }
            }
            self.store_rax(rd, sf, false);
            return Ok(None);
        }
        // CSEL / CSINC / CSINV / CSNEG (S == 0)
        if (instr & 0x3FE0_0800) == 0x1A80_0000 {
            let sf = (instr >> 31) != 0;
            let op = ((instr >> 30) & 1) != 0;
            let o2 = ((instr >> 10) & 1) != 0;
            let rm = (instr >> 16) & 31;
            let cond = (instr >> 12) & 0xF;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.emit_eval_cond_al(cond);
            self.bytes(&[0x41, 0x89, 0xC2]); // mov r10d, eax (cond result)
            // Compute else-value in rcx
            self.load_rcx(rm, sf);
            if op {
                self.bytes(&[0x48, 0xF7, 0xD1]); // not rcx
            }
            if o2 {
                self.bytes(&[0x48, 0xFF, 0xC1]); // inc rcx
            }
            self.load_rax(rn, sf, false);
            self.bytes(&[0x45, 0x85, 0xD2]);       // test r10d, r10d
            self.bytes(&[0x48, 0x0F, 0x44, 0xC1]); // cmove rax, rcx
            self.store_rax(rd, sf, false);
            return Ok(None);
        }
        // LSLV / LSRV / ASRV / RORV (variable shifts)
        if (instr & 0x7FE0_F000) == 0x1AC0_2000 {
            let sf = (instr >> 31) != 0;
            let op2 = (instr >> 10) & 3;
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, false);
            self.load_rcx(rm, sf);
            let ext = match op2 {
                0 => 0xE0, // shl
                1 => 0xE8, // shr
                2 => 0xF8, // sar
                3 => 0xC8, // ror
                _ => unreachable!(),
            };
            if sf {
                self.bytes(&[0x48, 0xD3, ext]);
            } else {
                self.bytes(&[0xD3, ext]);
            }
            self.store_rax(rd, sf, false);
            return Ok(None);
        }
        // ADD / ADDS / SUB / SUBS (shifted register, any LSL/LSR/ASR shift)
        if (instr & 0x1F20_0000) == 0x0B00_0000 {
            let sf = (instr >> 31) != 0;
            let shift = (instr >> 22) & 3;
            let imm6 = (instr >> 10) & 0x3F;
            if shift == 3 || (!sf && imm6 >= 32) { return Err(()); }
            let is_sub = ((instr >> 30) & 1) != 0;
            let set_flags = ((instr >> 29) & 1) != 0;
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, false);
            self.load_rcx(rm, sf);
            self.emit_shift_rcx_imm(sf, shift, imm6);
            match (sf, is_sub) {
                (true, true) => self.bytes(&[0x48, 0x29, 0xC8]),  // sub rax, rcx
                (true, false) => self.bytes(&[0x48, 0x01, 0xC8]), // add rax, rcx
                (false, true) => self.bytes(&[0x29, 0xC8]),       // sub eax, ecx
                (false, false) => self.bytes(&[0x01, 0xC8]),      // add eax, ecx
            }
            if set_flags {
                self.emit_store_nzcv(is_sub);
            }
            self.store_rax(rd, sf, false);
            return Ok(None);
        }
        // AND / ORR / EOR / ANDS (shifted register, any shift, N == 0)
        if (instr & 0x1F20_0000) == 0x0A00_0000 {
            let sf = (instr >> 31) != 0;
            let shift = (instr >> 22) & 3;
            let imm6 = (instr >> 10) & 0x3F;
            if !sf && imm6 >= 32 { return Err(()); }
            let opc = (instr >> 29) & 3;
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, false);
            self.load_rcx(rm, sf);
            self.emit_shift_rcx_imm(sf, shift, imm6);
            match opc {
                0 => self.bytes(&[0x48, 0x21, 0xC8]), // and rax, rcx
                1 => self.bytes(&[0x48, 0x09, 0xC8]), // or rax, rcx
                2 => self.bytes(&[0x48, 0x31, 0xC8]), // xor rax, rcx
                3 => {
                    if sf {
                        self.bytes(&[0x48, 0x21, 0xC8]); // and rax, rcx
                    } else {
                        self.bytes(&[0x21, 0xC8]);       // and eax, ecx
                    }
                    self.emit_store_nzcv_logic();
                    self.store_rax(rd, sf, false);
                    return Ok(None);
                }
                _ => unreachable!(),
            }
            self.store_rax(rd, sf, false);
            return Ok(None);
        }
        // BFM (BFXIL, BFI) — bitfield move (opc == 1)
        if (instr & 0x7F80_0000) == 0x3300_0000 {
            let sf = (instr >> 31) != 0;
            let n = (instr >> 22) & 1;
            if (sf && n == 0) || (!sf && n != 0) { return Err(()); }
            let immr = (instr >> 16) & 0x3F;
            let imms = (instr >> 10) & 0x3F;
            let bits = if sf { 64 } else { 32 };
            if immr >= bits || imms >= bits { return Err(()); }
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            if imms >= immr {
                // BFXIL: rd[width-1:0] = rn[imms:immr]
                let width = imms - immr + 1;
                let mask = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
                self.load_rax(rn, sf, false);
                if immr != 0 {
                    if sf {
                        self.bytes(&[0x48, 0xC1, 0xE8, immr as u8]);
                    } else {
                        self.bytes(&[0xC1, 0xE8, immr as u8]);
                    }
                }
                self.mov_rcx_imm64(mask);
                self.bytes(&[0x48, 0x21, 0xC8]); // and rax, rcx (extracted src)
                self.bytes(&[0x49, 0x89, 0xC0]); // mov r8, rax
                self.load_rax(rd, sf, false);
                self.mov_rcx_imm64(!mask);
                self.bytes(&[0x48, 0x21, 0xC8]); // and rax, !mask
                self.bytes(&[0x4C, 0x09, 0xC0]); // or rax, r8
                self.store_rax(rd, sf, false);
                return Ok(None);
            } else {
                // BFI: rd[shift+width-1:shift] = rn[width-1:0]
                let width = imms + 1;
                let shift = bits - immr;
                let mask = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
                self.load_rax(rn, sf, false);
                self.mov_rcx_imm64(mask);
                self.bytes(&[0x48, 0x21, 0xC8]); // and rax, mask
                if sf {
                    self.bytes(&[0x48, 0xC1, 0xE0, shift as u8]);
                } else {
                    self.bytes(&[0xC1, 0xE0, shift as u8]);
                }
                self.bytes(&[0x49, 0x89, 0xC0]); // mov r8, rax
                self.load_rax(rd, sf, false);
                self.mov_rcx_imm64(!(mask << shift));
                self.bytes(&[0x48, 0x21, 0xC8]); // and rax, !(mask << shift)
                self.bytes(&[0x4C, 0x09, 0xC0]); // or rax, r8
                self.store_rax(rd, sf, false);
                return Ok(None);
            }
        }
        // Scalar FP unary: FMOV / FABS / FNEG (f32 / f64, bit-exact integer bit ops)
        if (instr & 0xFF3E_7C00) == 0x1E20_4000 {
            let ftype = (instr >> 22) & 3;
            let is64 = match ftype {
                0 => false,
                1 => true,
                _ => return Err(()),
            };
            let opc = (instr >> 15) & 3;
            if opc > 2 { return Err(()); }
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            // mov rax, [r15 + V_OFF + rn*16]
            self.bytes(&[0x49, 0x8B, 0x87]);
            self.i32(V_OFF + (rn as i32) * 16);
            if !is64 {
                self.bytes(&[0x89, 0xC0]); // zero-extend 32->64
            }
            match opc {
                0 => {} // FMOV
                1 => { // FABS: clear sign bit
                    let mask = if is64 { 0x7FFF_FFFF_FFFF_FFFFu64 } else { 0x7FFF_FFFFu64 };
                    self.mov_rcx_imm64(mask);
                    self.bytes(&[0x48, 0x21, 0xC8]); // and rax, rcx
                }
                2 => { // FNEG: flip sign bit
                    let bit = if is64 { 0x8000_0000_0000_0000u64 } else { 0x8000_0000u64 };
                    self.mov_rcx_imm64(bit);
                    self.bytes(&[0x48, 0x31, 0xC8]); // xor rax, rcx
                }
                _ => unreachable!(),
            }
            self.bytes(&[0x49, 0x89, 0x87]);
            self.i32(V_OFF + (rd as i32) * 16);
            self.bytes(&[0x49, 0xC7, 0x87]);
            self.i32(V_OFF + (rd as i32) * 16 + 8);
            self.i32(0);
            return Ok(None);
        }
        // Scalar FP data-processing (2 source): FMUL/FDIV/FADD/FSUB
        if (instr & 0xFF20_0C00) == 0x1E20_0800 {
            let ftype = (instr >> 22) & 3;
            let is64 = match ftype {
                0 => false,
                1 => true,
                _ => return Err(()),
            };
            let rm = (instr >> 16) & 31;
            let op = (instr >> 12) & 0xF;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            let pfx = if is64 { 0xF2 } else { 0xF3 };
            let sse_op = match op {
                0x0 => 0x59, // FMUL -> mulss/mulsd
                0x1 => 0x5E, // FDIV -> divss/divsd
                0x2 => 0x58, // FADD -> addss/addsd
                0x3 => 0x5C, // FSUB -> subss/subsd
                _ => return Err(()),
            };
            self.load_xmm_s(0, rn, is64);
            self.load_xmm_s(1, rm, is64);
            self.bytes(&[pfx, 0x0F, sse_op, 0xC1]);
            self.store_xmm0_v(rd, is64);
            return Ok(None);
        }
        // Scalar FP data-processing (3 source): FMADD/FMSUB/FNMADD/FNMSUB
        if (instr & 0xFF00_0000) == 0x1F00_0000 {
            let ftype = (instr >> 22) & 3;
            let is64 = match ftype {
                0 => false,
                1 => true,
                _ => return Err(()),
            };
            let o1 = ((instr >> 21) & 1) != 0;
            let rm = (instr >> 16) & 31;
            let o0 = ((instr >> 15) & 1) != 0;
            let ra = (instr >> 10) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            let pfx = if is64 { 0xF2 } else { 0xF3 };
            self.load_xmm_s(0, rn, is64);
            self.load_xmm_s(1, rm, is64);
            self.load_xmm_s(2, ra, is64);
            // xmm0 = n * m
            self.bytes(&[pfx, 0x0F, 0x59, 0xC1]);
            match (o1, o0) {
                (false, false) => {
                    // FMADD: a + n*m
                    self.bytes(&[pfx, 0x0F, 0x58, 0xC2]); // addss xmm0, xmm2
                }
                (false, true) => {
                    // FMSUB: a - n*m
                    self.bytes(&[pfx, 0x0F, 0x5C, 0xD0]); // subss xmm2, xmm0
                    self.bytes(&[0x0F, 0x28, 0xC2]);      // movaps xmm0, xmm2
                }
                (true, false) => {
                    // FNMADD: -(a + n*m)
                    self.bytes(&[pfx, 0x0F, 0x58, 0xC2]); // addss xmm0, xmm2
                    self.bytes(&[0x0F, 0x57, 0xDB]);      // xorps xmm3, xmm3
                    self.bytes(&[pfx, 0x0F, 0x5C, 0xD8]); // subss xmm3, xmm0
                    self.bytes(&[0x0F, 0x28, 0xC3]);      // movaps xmm0, xmm3
                }
                (true, true) => {
                    // FNMSUB: n*m - a
                    self.bytes(&[pfx, 0x0F, 0x5C, 0xC2]); // subss xmm0, xmm2
                }
            }
            self.store_xmm0_v(rd, is64);
            return Ok(None);
        }
        // AdvSIMD FMUL (vector, by element, f32): FMUL Vd.{2S,4S}, Vn.{2S,4S}, Vm.S[idx]
        if (instr & 0xBFC0_F400) == 0x0F80_9000 {
            let q = ((instr >> 30) & 1) != 0;
            let l = (instr >> 21) & 1;
            let rm = (instr >> 16) & 31;
            let h = (instr >> 11) & 1;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            let idx = ((h << 1) | l) as u8;
            // movups xmm0, [r15 + V_OFF + rn*16]
            self.bytes(&[0x41, 0x0F, 0x10, 0x87]);
            self.i32(V_OFF + (rn as i32) * 16);
            // movups xmm1, [r15 + V_OFF + rm*16]
            self.bytes(&[0x41, 0x0F, 0x10, 0x8F]);
            self.i32(V_OFF + (rm as i32) * 16);
            // shufps xmm1, xmm1, broadcast(idx)
            self.bytes(&[0x0F, 0xC6, 0xC9, idx * 0x55]);
            // mulps xmm0, xmm1
            self.bytes(&[0x0F, 0x59, 0xC1]);
            if !q {
                // movq xmm0, xmm0 (zero upper 64 bits)
                self.bytes(&[0xF3, 0x0F, 0x7E, 0xC0]);
            }
            // movups [r15 + V_OFF + rd*16], xmm0
            self.bytes(&[0x41, 0x0F, 0x11, 0x87]);
            self.i32(V_OFF + (rd as i32) * 16);
            return Ok(None);
        }
        // AdvSIMD XTN (vector, q == 0): XTN Vd.{8B,4H,2S}, Vn.{8H,4S,2D}
        if (instr & 0xBF3F_FC00) == 0x0E21_2800 && ((instr >> 30) & 1) == 0 {
            let size = (instr >> 22) & 3;
            if size >= 3 { return Err(()); }
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            // movups xmm0, [r15 + V_OFF + rn*16]
            self.bytes(&[0x41, 0x0F, 0x10, 0x87]);
            self.i32(V_OFF + (rn as i32) * 16);
            match size {
                0 => { // 8H -> 8B
                    self.mov_rax_imm64(0x00FF_00FF_00FF_00FF);
                    self.bytes(&[0x66, 0x48, 0x0F, 0x6E, 0xCA]); // movq xmm1, rax (WAIT: 0xC8 = rax)
                    // fix below: overwrite last byte cleanly
                    self.buf.pop();
                    self.buf.push(0xC8);
                    self.bytes(&[0x66, 0x0F, 0x6C, 0xC9]);       // punpcklqdq xmm1, xmm1
                    self.bytes(&[0x66, 0x0F, 0xDB, 0xC1]);       // pand xmm0, xmm1
                    self.bytes(&[0x66, 0x0F, 0x67, 0xC0]);       // packuswb xmm0, xmm0
                }
                1 => { // 4S -> 4H
                    self.bytes(&[0xF2, 0x0F, 0x70, 0xC0, 0x08]); // pshuflw xmm0, xmm0, 0x08
                    self.bytes(&[0xF3, 0x0F, 0x70, 0xC0, 0x08]); // pshufhw xmm0, xmm0, 0x08
                    self.bytes(&[0x66, 0x0F, 0x70, 0xC0, 0x08]); // pshufd  xmm0, xmm0, 0x08
                }
                2 => { // 2D -> 2S
                    self.bytes(&[0x66, 0x0F, 0x70, 0xC0, 0x08]); // pshufd xmm0, xmm0, 0x08
                }
                _ => unreachable!(),
            }
            // movq xmm0, xmm0 (zero upper 64 bits)
            self.bytes(&[0xF3, 0x0F, 0x7E, 0xC0]);
            // movups [r15 + V_OFF + rd*16], xmm0
            self.bytes(&[0x41, 0x0F, 0x11, 0x87]);
            self.i32(V_OFF + (rd as i32) * 16);
            return Ok(None);
        }
        // AdvSIMD scalar SCVTF (vector int32/int64 -> float32/float64): SCVTF Sd, Sn / Dd, Dn
        if (instr & 0xFFBF_FC00) == 0x5E21_D800 {
            let is64 = ((instr >> 22) & 1) != 0;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            if is64 {
                // cvtsi2sd xmm0, qword [r15 + V_OFF + rn*16]
                self.bytes(&[0xF2, 0x49, 0x0F, 0x2A, 0x87]);
            } else {
                // cvtsi2ss xmm0, dword [r15 + V_OFF + rn*16]
                self.bytes(&[0xF3, 0x41, 0x0F, 0x2A, 0x87]);
            }
            self.i32(V_OFF + (rn as i32) * 16);
            self.store_xmm0_v(rd, is64);
            return Ok(None);
        }
        // AdvSIMD LD1 {Vt.S}[idx], [Xn] (single-lane 32-bit load, non-post-index)
        if (instr & 0xBFFF_EC00) == 0x0D40_8000 {
            let q = (instr >> 30) & 1;
            let s = (instr >> 12) & 1;
            let index = ((q << 1) | s) as i32;
            let rn = (instr >> 5) & 31;
            let rt = instr & 31;
            self.load_rax(rn, true, true);
            self.emit_call_mem_read(4);
            // mov dword [r15 + V_OFF + rt*16 + index*4], eax
            self.bytes(&[0x41, 0x89, 0x87]);
            self.i32(V_OFF + (rt as i32) * 16 + index * 4);
            return Ok(None);
        }
        // AdvSIMD ADD Vd.2D, Vn.2D, Vm.2D (0x4EE0_8400)
        if (instr & 0xFFE0_FC00) == 0x4EE0_8400 {
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            // movups xmm0, [r15 + V_OFF + rn*16]
            self.bytes(&[0x41, 0x0F, 0x10, 0x87]);
            self.i32(V_OFF + (rn as i32) * 16);
            // movups xmm1, [r15 + V_OFF + rm*16]
            self.bytes(&[0x41, 0x0F, 0x10, 0x8F]);
            self.i32(V_OFF + (rm as i32) * 16);
            // paddq xmm0, xmm1
            self.bytes(&[0x66, 0x0F, 0xD4, 0xC1]);
            // movups [r15 + V_OFF + rd*16], xmm0
            self.bytes(&[0x41, 0x0F, 0x11, 0x87]);
            self.i32(V_OFF + (rd as i32) * 16);
            return Ok(None);
        }
        // AdvSIMD CMHS Vd.2D, Vn.2D, Vm.2D (unsigned >= per 64-bit lane, 0x6EE0_3C00)
        if (instr & 0xFFE0_FC00) == 0x6EE0_3C00 {
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            for lane in 0..2i32 {
                let off_n = V_OFF + (rn as i32) * 16 + lane * 8;
                let off_m = V_OFF + (rm as i32) * 16 + lane * 8;
                let off_d = V_OFF + (rd as i32) * 16 + lane * 8;
                // mov rax, [r15 + off_n]
                self.bytes(&[0x49, 0x8B, 0x87]);
                self.i32(off_n);
                // cmp rax, [r15 + off_m]  (CF=1 iff unsigned a < b)
                self.bytes(&[0x49, 0x3B, 0x87]);
                self.i32(off_m);
                // sbb rax, rax  (0 if a >= b, -1 if a < b)
                self.bytes(&[0x48, 0x19, 0xC0]);
                // not rax       (-1 if a >= b, 0 if a < b)
                self.bytes(&[0x48, 0xF7, 0xD0]);
                // mov [r15 + off_d], rax
                self.bytes(&[0x49, 0x89, 0x87]);
                self.i32(off_d);
            }
            return Ok(None);
        }
        // AdvSIMD UMOV Wd, Vn.B[index] (0x0E00_3C00, imm5[0] == 1)
        if (instr & 0xFFE0_FC00) == 0x0E00_3C00 && ((instr >> 16) & 1) == 1 {
            let index = ((instr >> 17) & 0xF) as i32;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            // movzx eax, byte ptr [r15 + V_OFF + rn*16 + index]
            self.bytes(&[0x41, 0x0F, 0xB6, 0x87]);
            self.i32(V_OFF + (rn as i32) * 16 + index);
            self.store_rax(rd, false, false);
            return Ok(None);
        }
        // AdvSIMD UZP1 (vector, 8B / 4H): UZP1 Vd.{8B,4H}, Vn, Vm (q == 0)
        if (instr & 0xBFA0_FC00) == 0x0E00_1800 && ((instr >> 30) & 1) == 0 {
            let size = (instr >> 22) & 3;
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            // movq xmm0, [r15 + V_OFF + rn*16]
            self.bytes(&[0xF3, 0x41, 0x0F, 0x7E, 0x87]);
            self.i32(V_OFF + (rn as i32) * 16);
            // movq xmm1, [r15 + V_OFF + rm*16]
            self.bytes(&[0xF3, 0x41, 0x0F, 0x7E, 0x8F]);
            self.i32(V_OFF + (rm as i32) * 16);
            // punpcklqdq xmm0, xmm1 -> [a0..a7, b0..b7]
            self.bytes(&[0x66, 0x0F, 0x6C, 0xC1]);
            if size == 0 {
                // 8B: mask even bytes into u16s, then packuswb
                self.mov_rax_imm64(0x00FF_00FF_00FF_00FF);
                self.bytes(&[0x66, 0x48, 0x0F, 0x6E, 0xD0]); // movq xmm2, rax
                self.bytes(&[0x66, 0x0F, 0x6C, 0xD2]);       // punpcklqdq xmm2, xmm2
                self.bytes(&[0x66, 0x0F, 0xDB, 0xC2]);       // pand xmm0, xmm2
                self.bytes(&[0x66, 0x0F, 0x67, 0xC0]);       // packuswb xmm0, xmm0
            } else {
                // 4H: pure SSE2 permute [a0,a2, b0,b2] into low 64 bits
                self.bytes(&[0xF2, 0x0F, 0x70, 0xC0, 0xD8]); // pshuflw xmm0, xmm0, 0xD8
                self.bytes(&[0xF3, 0x0F, 0x70, 0xC0, 0xD8]); // pshufhw xmm0, xmm0, 0xD8
                self.bytes(&[0x66, 0x0F, 0x70, 0xC0, 0xD8]); // pshufd  xmm0, xmm0, 0xD8
            }
            // movq xmm0, xmm0 (zero upper 64 bits)
            self.bytes(&[0xF3, 0x0F, 0x7E, 0xC0]);
            // movups [r15 + V_OFF + rd*16], xmm0
            self.bytes(&[0x41, 0x0F, 0x11, 0x87]);
            self.i32(V_OFF + (rd as i32) * 16);
            return Ok(None);
        }
        // AdvSIMD REV64 (vector, 32-bit elements): REV64 Vd.{2S,4S}, Vn.{2S,4S}
        if (instr & 0xBFFF_FC00) == 0x0EA0_0800 {
            let q = ((instr >> 30) & 1) != 0;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            // movups xmm0, [r15 + V_OFF + rn*16]
            self.bytes(&[0x41, 0x0F, 0x10, 0x87]);
            self.i32(V_OFF + (rn as i32) * 16);
            // shufps xmm0, xmm0, 0xB1 (swap [0<->1], [2<->3])
            self.bytes(&[0x0F, 0xC6, 0xC0, 0xB1]);
            if !q {
                self.bytes(&[0xF3, 0x0F, 0x7E, 0xC0]);
            }
            // movups [r15 + V_OFF + rd*16], xmm0
            self.bytes(&[0x41, 0x0F, 0x11, 0x87]);
            self.i32(V_OFF + (rd as i32) * 16);
            return Ok(None);
        }
        // AdvSIMD FADD/FSUB/FMUL (vector, three same, f32 2S/4S)
        let vec_fp_op = if (instr & 0xBFE0_FC00) == 0x0E20_D400 {
            Some(0x58u8) // addps
        } else if (instr & 0xBFE0_FC00) == 0x0EA0_D400 {
            Some(0x5Cu8) // subps
        } else if (instr & 0xBFE0_FC00) == 0x2E20_DC00 {
            Some(0x59u8) // mulps
        } else {
            None
        };
        if let Some(sse_op) = vec_fp_op {
            let q = ((instr >> 30) & 1) != 0;
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            // movups xmm0, [r15 + V_OFF + rn*16]
            self.bytes(&[0x41, 0x0F, 0x10, 0x87]);
            self.i32(V_OFF + (rn as i32) * 16);
            // movups xmm1, [r15 + V_OFF + rm*16]
            self.bytes(&[0x41, 0x0F, 0x10, 0x8F]);
            self.i32(V_OFF + (rm as i32) * 16);
            // addps/subps/mulps xmm0, xmm1
            self.bytes(&[0x0F, sse_op, 0xC1]);
            if !q {
                self.bytes(&[0xF3, 0x0F, 0x7E, 0xC0]);
            }
            // movups [r15 + V_OFF + rd*16], xmm0
            self.bytes(&[0x41, 0x0F, 0x11, 0x87]);
            self.i32(V_OFF + (rd as i32) * 16);
            return Ok(None);
        }
        Err(())
    }
}

#[derive(Clone, Copy)]
struct JitEntry {
    pc: u64,
    func: Option<BlockFn>,
    insns: u64,
}

/// FEX-style direct-mapped L1 cache backed by an L2 HashMap of compiled x86_64 basic blocks.
pub struct JitCache {
    #[cfg(all(unix, target_arch = "x86_64"))]
    code: Option<CodeBuf>,
    #[cfg(all(unix, target_arch = "x86_64"))]
    l1: Box<[JitEntry; L1_SIZE]>,
    #[cfg(all(unix, target_arch = "x86_64"))]
    l2: std::collections::HashMap<u64, (Option<BlockFn>, u64)>,
    pub compiled_blocks: u64,
    pub executed_blocks: u64,
}

impl Default for JitCache {
    fn default() -> Self { Self::new() }
}

impl JitCache {
    pub fn new() -> Self {
        Self {
            #[cfg(all(unix, target_arch = "x86_64"))]
            code: CodeBuf::new(CODE_BUF_SIZE),
            #[cfg(all(unix, target_arch = "x86_64"))]
            l1: vec![JitEntry { pc: u64::MAX, func: None, insns: 0 }; L1_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
            #[cfg(all(unix, target_arch = "x86_64"))]
            l2: std::collections::HashMap::with_capacity(16384),
            compiled_blocks: 0,
            executed_blocks: 0,
        }
    }

    pub fn invalidate(&mut self) {
        #[cfg(all(unix, target_arch = "x86_64"))]
        {
            for e in self.l1.iter_mut() {
                e.pc = u64::MAX;
                e.func = None;
                e.insns = 0;
            }
            self.l2.clear();
        }
    }

    /// Execute a compiled basic block starting at `cpu.pc`. Returns the number
    /// of guest instructions executed natively (`0` if uncompiled/unsupported).
    #[cfg(all(unix, target_arch = "x86_64"))]
    pub fn try_run(&mut self, cpu: &mut Cpu, memory: &mut GuestMemory) -> u64 {
        let start_pc = cpu.pc;
        if start_pc & 3 != 0 {
            return 0;
        }
        let slot = ((start_pc >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 46) as usize & L1_MASK;
        let (func, insns) = if self.l1[slot].pc == start_pc {
            (self.l1[slot].func, self.l1[slot].insns)
        } else if let Some(&(f, n)) = self.l2.get(&start_pc) {
            self.l1[slot] = JitEntry { pc: start_pc, func: f, insns: n };
            (f, n)
        } else {
            let compiled = self.compile(start_pc, memory);
            let (f, n) = match compiled {
                Some((f, n)) => (Some(f), n),
                None => (None, 0),
            };
            self.l2.insert(start_pc, (f, n));
            self.l1[slot] = JitEntry { pc: start_pc, func: f, insns: n };
            (f, n)
        };
        if let Some(f) = func {
            cpu.jit_iters = 1;
            cpu.pc = f(cpu as *mut Cpu, memory as *mut GuestMemory);
            self.executed_blocks += 1;
            insns.saturating_mul(cpu.jit_iters.max(1))
        } else {
            0
        }
    }

    #[cfg(not(all(unix, target_arch = "x86_64")))]
    pub fn try_run(&mut self, _cpu: &mut Cpu, _memory: &mut GuestMemory) -> u64 {
        0
    }

    /// Execute compiled basic blocks back-to-back while `cpu.pc` stays in
    /// `[lo, hi)` and executed guest instructions stay below `budget`.
    /// Returns `(ran_insns, missed)`.
    #[cfg(all(unix, target_arch = "x86_64"))]
    #[inline]
    pub fn try_run_burst(
        &mut self,
        cpu: &mut Cpu,
        memory: &mut GuestMemory,
        lo: u64,
        hi: u64,
        budget: u64,
    ) -> (u64, bool) {
        let mut ran = 0u64;
        while ran < budget {
            let start_pc = cpu.pc;
            if start_pc < lo || start_pc >= hi || (start_pc & 3) != 0 {
                return (ran, false);
            }
            let slot = ((start_pc >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 46) as usize & L1_MASK;
            let (func, insns) = if self.l1[slot].pc == start_pc {
                (self.l1[slot].func, self.l1[slot].insns)
            } else if let Some(&(f, n)) = self.l2.get(&start_pc) {
                self.l1[slot] = JitEntry { pc: start_pc, func: f, insns: n };
                (f, n)
            } else {
                let (f, n) = match self.compile(start_pc, memory) {
                    Some((f, n)) => (Some(f), n),
                    None => (None, 0),
                };
                self.l2.insert(start_pc, (f, n));
                self.l1[slot] = JitEntry { pc: start_pc, func: f, insns: n };
                (f, n)
            };
            if let Some(f) = func {
                cpu.jit_iters = 1;
                cpu.pc = f(cpu as *mut Cpu, memory as *mut GuestMemory);
                self.executed_blocks += 1;
                ran += insns.saturating_mul(cpu.jit_iters.max(1));
            } else {
                return (ran, true);
            }
        }
        (ran, false)
    }

    #[cfg(not(all(unix, target_arch = "x86_64")))]
    pub fn try_run_burst(
        &mut self,
        _cpu: &mut Cpu,
        _memory: &mut GuestMemory,
        _lo: u64,
        _hi: u64,
        _budget: u64,
    ) -> (u64, bool) {
        (0, true)
    }

    #[cfg(all(unix, target_arch = "x86_64"))]
    fn compile(&mut self, start_pc: u64, memory: &GuestMemory) -> Option<(BlockFn, u64)> {
        let code = self.code.as_mut()?;
        // Pre-scan up to MAX_BLOCK_INSNS to detect whether this block closes a
        // direct self-loop back to `start_pc`; non-loop blocks skip the counter.
        let mut is_self_loop = false;
        {
            let mut spc = start_pc;
            for _ in 0..MAX_BLOCK_INSNS {
                let Ok(ins) = memory.fetch_u32(spc) else { break };
                if (ins & 0xFF00_0010) == 0x5400_0000 {
                    let imm19 = ((ins >> 5) & 0x7FFFF) as i64;
                    let disp = ((imm19 << 45) >> 43) as i64;
                    if (spc as i64).wrapping_add(disp) as u64 == start_pc {
                        is_self_loop = true;
                        break;
                    }
                    break;
                } else if (ins & 0x7E00_0000) == 0x3400_0000 {
                    let imm19 = ((ins >> 5) & 0x7FFFF) as i64;
                    let disp = ((imm19 << 45) >> 43) as i64;
                    if (spc as i64).wrapping_add(disp) as u64 == start_pc {
                        is_self_loop = true;
                        break;
                    }
                    break;
                } else if (ins & 0xFC00_0000) == 0x1400_0000
                    || (ins & 0xFC00_0000) == 0x9400_0000
                    || (ins & 0xFFFF_FC1F) == 0xD61F_0000
                    || (ins & 0xFFFF_FC1F) == 0xD63F_0000
                    || (ins & 0xFFFF_FC1F) == 0xD65F_0000
                    || (ins & 0x7E00_0000) == 0x3600_0000
                {
                    break;
                }
                spc = spc.wrapping_add(4);
            }
        }
        let mut em = Emitter::new();
        if is_self_loop {
            em.emit_prologue_loop();
        } else {
            em.emit_prologue();
        }
        let loop_body = em.buf.len();
        let mut pc = start_pc;
        let mut count = 0usize;
        let mut exit_pc = start_pc;
        let mut rax_has_pc = false;
        let mut terminated = false;
        while count < MAX_BLOCK_INSNS {
            let Ok(instr) = memory.fetch_u32(pc) else { break };
            // In-block x86_64 self-loop chaining for B.cond / CBZ / CBNZ back to start_pc.
            if (instr & 0xFF00_0010) == 0x5400_0000 {
                let imm19 = ((instr >> 5) & 0x7FFFF) as i64;
                let disp = ((imm19 << 45) >> 43) as i64;
                let taken = (pc as i64).wrapping_add(disp) as u64;
                if taken == start_pc && is_self_loop {
                    let fall = pc.wrapping_add(4);
                    let cond = instr & 0xF;
                    em.emit_eval_cond_al(cond);
                    em.bytes(&[0x85, 0xC0]); // test eax, eax
                    // je exit_fall
                    em.bytes(&[0x0F, 0x84]);
                    let je_fall = em.buf.len();
                    em.i32(0);
                    // cmp qword [rsp], SELF_LOOP_MAX_ITERS; jae exit_budget
                    em.bytes(&[0x48, 0x81, 0x3C, 0x24]);
                    em.u32(SELF_LOOP_MAX_ITERS);
                    em.bytes(&[0x0F, 0x83]);
                    let jae_budget = em.buf.len();
                    em.i32(0);
                    // inc qword [rsp]; jmp loop_body
                    em.bytes(&[0x48, 0xFF, 0x04, 0x24]);
                    em.bytes(&[0xE9]);
                    let rel = (loop_body as i64 - (em.buf.len() as i64 + 4)) as i32;
                    em.i32(rel);
                    // exit_budget: mov rax, start_pc; epilogue
                    let budget_pos = em.buf.len();
                    em.emit_ret_pc(start_pc, true);
                    // exit_fall:
                    let fall_pos = em.buf.len();
                    let patch = |buf: &mut [u8], at: usize, tgt: usize| {
                        let r = (tgt as i64 - (at as i64 + 4)) as i32;
                        buf[at..at + 4].copy_from_slice(&r.to_le_bytes());
                    };
                    patch(&mut em.buf, je_fall, fall_pos);
                    patch(&mut em.buf, jae_budget, budget_pos);
                    exit_pc = fall;
                    count += 1;
                    terminated = true;
                    break;
                }
            } else if (instr & 0x7E00_0000) == 0x3400_0000 {
                let sf = (instr >> 31) != 0;
                let is_nz = ((instr >> 24) & 1) != 0;
                let imm19 = ((instr >> 5) & 0x7FFFF) as i64;
                let disp = ((imm19 << 45) >> 43) as i64;
                let taken = (pc as i64).wrapping_add(disp) as u64;
                if taken == start_pc && is_self_loop {
                    let fall = pc.wrapping_add(4);
                    let rt = instr & 31;
                    em.load_rax(rt, sf, false);
                    em.bytes(&[0x48, 0x85, 0xC0]); // test rax, rax
                    // If NOT taken -> exit_fall
                    em.bytes(&[0x0F, if is_nz { 0x84 } else { 0x85 }]);
                    let j_fall = em.buf.len();
                    em.i32(0);
                    // cmp qword [rsp], SELF_LOOP_MAX_ITERS; jae exit_budget
                    em.bytes(&[0x48, 0x81, 0x3C, 0x24]);
                    em.u32(SELF_LOOP_MAX_ITERS);
                    em.bytes(&[0x0F, 0x83]);
                    let jae_budget = em.buf.len();
                    em.i32(0);
                    // inc qword [rsp]; jmp loop_body
                    em.bytes(&[0x48, 0xFF, 0x04, 0x24]);
                    em.bytes(&[0xE9]);
                    let rel = (loop_body as i64 - (em.buf.len() as i64 + 4)) as i32;
                    em.i32(rel);
                    let budget_pos = em.buf.len();
                    em.emit_ret_pc(start_pc, true);
                    let fall_pos = em.buf.len();
                    let patch = |buf: &mut [u8], at: usize, tgt: usize| {
                        let r = (tgt as i64 - (at as i64 + 4)) as i32;
                        buf[at..at + 4].copy_from_slice(&r.to_le_bytes());
                    };
                    patch(&mut em.buf, j_fall, fall_pos);
                    patch(&mut em.buf, jae_budget, budget_pos);
                    exit_pc = fall;
                    count += 1;
                    terminated = true;
                    break;
                }
            }
            match em.lower(pc, instr) {
                Ok(None) => {
                    pc = pc.wrapping_add(4);
                    exit_pc = pc;
                    count += 1;
                }
                Ok(Some(target)) => {
                    if target == u64::MAX {
                        rax_has_pc = true;
                    } else {
                        exit_pc = target;
                    }
                    count += 1;
                    terminated = true;
                    break;
                }
                Err(()) => break,
            }
        }
        if count == 0 || (count < 2 && !terminated) {
            return None;
        }
        if rax_has_pc {
            if is_self_loop {
                em.emit_epilogue_loop_ret_rax();
            } else {
                em.emit_epilogue_ret_rax();
            }
        } else {
            em.emit_ret_pc(exit_pc, is_self_loop);
        }
        let func = match code.emit_slice(&em.buf) {
            Some(f) => f,
            None => {
                // Flush the executable slab and L1 table (no live JIT frames on stack).
                code.reset();
                let f = code.emit_slice(&em.buf)?;
                for e in self.l1.iter_mut() {
                    e.pc = u64::MAX;
                    e.func = None;
                    e.insns = 0;
                }
                self.l2.clear();
                f
            }
        };
        self.compiled_blocks += 1;
        Some((func, count as u64))
    }
}

#[cfg(all(test, unix, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::{Hooks, step};

    struct NoHooks;
    impl Hooks for NoHooks {}

    #[test]
    fn jit_matches_interpreter_for_alu_and_branch() {
        let base = 0x10000u64;
        let program: [u32; 7] = [
            0xD280_0540, // movz x0, #42
            0x9100_2001, // add  x1, x0, #8       -> 50
            0xD100_1422, // sub  x2, x1, #5       -> 45
            0x8B01_0043, // add  x3, x2, x1       -> 95
            0xAA00_0064, // orr  x4, x3, x0       -> 95 | 42 = 127
            0xCA02_0085, // eor  x5, x4, x2       -> 127 ^ 45 = 82
            0x1400_0010, // b    base + 24 + 64   -> 0x10058
        ];
        let mut mem = GuestMemory::new();
        mem.map_zero(base, 0x1000).unwrap();
        for (i, ins) in program.iter().enumerate() {
            mem.write_u32(base + (i as u64) * 4, *ins).unwrap();
        }

        let mut cpu_interp = Cpu::new();
        cpu_interp.pc = base;
        let mut hooks = NoHooks;
        for _ in 0..program.len() {
            step(&mut cpu_interp, &mut mem, &mut hooks).unwrap();
        }

        let mut cpu_jit = Cpu::new();
        cpu_jit.pc = base;
        let mut jit = JitCache::new();
        assert!(jit.try_run(&mut cpu_jit, &mut mem) > 0);
        assert_eq!(jit.compiled_blocks, 1);
        assert_eq!(jit.executed_blocks, 1);
        assert_eq!(cpu_jit.regs[..6], cpu_interp.regs[..6]);
        assert_eq!(cpu_jit.x(0), 42);
        assert_eq!(cpu_jit.x(1), 50);
        assert_eq!(cpu_jit.x(2), 45);
        assert_eq!(cpu_jit.x(3), 95);
        assert_eq!(cpu_jit.x(4), 127);
        assert_eq!(cpu_jit.x(5), 82);
        assert_eq!(cpu_jit.pc, cpu_interp.pc);
    }

    #[test]
    fn jit_matches_interpreter_for_scalar_fp() {
        let base = 0x20000u64;
        let program: [u32; 5] = [
            0x1E21_0802, // fmul  s2, s0, s1
            0x1E21_2843, // fadd  s3, s2, s1
            0x1E20_3864, // fsub  s4, s3, s0
            0x1F01_0085, // fmadd s5, s4, s1, s0
            0x1F01_8486, // fmsub s6, s4, s1, s1
        ];
        let mut mem = GuestMemory::new();
        mem.map_zero(base, 0x1000).unwrap();
        for (i, ins) in program.iter().enumerate() {
            mem.write_u32(base + (i as u64) * 4, *ins).unwrap();
        }
        let mut cpu_interp = Cpu::new();
        cpu_interp.pc = base;
        cpu_interp.set_v_s_f32(0, 3.0);
        cpu_interp.set_v_s_f32(1, 2.5);
        let mut hooks = NoHooks;
        for _ in 0..program.len() {
            step(&mut cpu_interp, &mut mem, &mut hooks).unwrap();
        }

        let mut cpu_jit = Cpu::new();
        cpu_jit.pc = base;
        cpu_jit.set_v_s_f32(0, 3.0);
        cpu_jit.set_v_s_f32(1, 2.5);
        let mut jit = JitCache::new();
        assert!(jit.try_run(&mut cpu_jit, &mut mem) > 0);
        for r in 0..=6 {
            assert_eq!(cpu_jit.get_v_q(r), cpu_interp.get_v_q(r), "v{r} mismatch");
        }
        assert_eq!(cpu_jit.pc, cpu_interp.pc);
    }

    #[test]
    fn jit_matches_interpreter_for_fmod_imdct_and_cbz() {
        let code_base = 0x30000u64;
        let data_base = 0x40000u64;
        // Exact FMOD Vorbis IMDCT inner pattern (0xb4a24..0xb4a44) + CBZ
        let program: [u32; 8] = [
            0xBC61_6982, // ldr   s2, [x12, x1]
            0xBC62_6943, // ldr   s3, [x10, x2]
            0x1E21_0842, // fmul  s2, s2, s1
            0x1F20_8862, // fmsub s2, s3, s0, s2 (Wait: o1=0,o0=1,rm=0,ra=2,rn=3 -> s2 - s3*s0)
            0xBC23_6A82, // str   s2, [x20, x3]
            0x9100_1063, // add   x3, x3, #4
            0x3500_0086, // cbnz  w6, +16
            0xD280_0027, // movz  x7, #1
        ];
        let mut mem_i = GuestMemory::new();
        let mut mem_j = GuestMemory::new();
        for m in [&mut mem_i, &mut mem_j] {
            m.map_zero(code_base, 0x1000).unwrap();
            m.map_zero(data_base, 0x1000).unwrap();
            for (i, ins) in program.iter().enumerate() {
                m.write_u32(code_base + (i as u64) * 4, *ins).unwrap();
            }
            m.write_u32(data_base + 0x10, 3.5f32.to_bits()).unwrap();
            m.write_u32(data_base + 0x20, 2.0f32.to_bits()).unwrap();
        }
        let setup = |c: &mut Cpu| {
            c.pc = code_base;
            c.set_x(12, data_base);
            c.set_x(1, 0x10);
            c.set_x(10, data_base);
            c.set_x(2, 0x20);
            c.set_x(20, data_base + 0x100);
            c.set_x(3, 0);
            c.set_x(6, 1); // taken CBNZ
            c.set_v_s_f32(0, 1.5);
            c.set_v_s_f32(1, 4.0);
        };
        let mut ci = Cpu::new();
        let mut cj = Cpu::new();
        setup(&mut ci);
        setup(&mut cj);
        let mut hooks = NoHooks;
        for _ in 0..7 {
            step(&mut ci, &mut mem_i, &mut hooks).unwrap();
        }
        let mut jit = JitCache::new();
        assert!(jit.try_run(&mut cj, &mut mem_j) > 0);
        assert_eq!(cj.pc, ci.pc);
        assert_eq!(cj.x(3), ci.x(3));
        assert_eq!(cj.get_v_q(2), ci.get_v_q(2));
        assert_eq!(cj.get_v_q(3), ci.get_v_q(3));
        assert_eq!(mem_j.read_u32(data_base + 0x100).unwrap(), mem_i.read_u32(data_base + 0x100).unwrap());
    }

    #[test]
    fn jit_matches_interpreter_for_xtn_scvtf_and_ld1_lane_s() {
        let code_base = 0xD0000u64;
        let data_base = 0xE0000u64;
        let program: [u32; 5] = [
            0x0EA1_28A5, // xtn   v5.2s, v5.2d
            0x5E21_D800, // scvtf s0, s0
            0x0D40_91A0, // ld1   {v0.s}[1], [x13]
            0x4D40_81A0, // ld1   {v0.s}[2], [x13]
            0x4D40_91A0, // ld1   {v0.s}[3], [x13]
        ];
        let mut mem_i = GuestMemory::new();
        let mut mem_j = GuestMemory::new();
        for m in [&mut mem_i, &mut mem_j] {
            m.map_zero(code_base, 0x1000).unwrap();
            m.map_zero(data_base, 0x1000).unwrap();
            for (i, ins) in program.iter().enumerate() {
                m.write_u32(code_base + (i as u64) * 4, *ins).unwrap();
            }
            m.write_u32(data_base, 0x3F80_0000).unwrap(); // 1.0f32
        }
        let setup = |c: &mut Cpu| {
            c.pc = code_base;
            c.set_x(13, data_base);
            c.set_v_q(5, 0xDEAD_BEEF_1234_5678_CAFE_BABE_9ABC_DEF0u128);
            c.set_v_q(0, 0xFFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFB_u128); // s0 = -5
        };
        let mut ci = Cpu::new();
        let mut cj = Cpu::new();
        setup(&mut ci);
        setup(&mut cj);
        let mut hooks = NoHooks;
        for _ in 0..program.len() {
            step(&mut ci, &mut mem_i, &mut hooks).unwrap();
        }
        let mut jit = JitCache::new();
        assert_eq!(jit.try_run(&mut cj, &mut mem_j), program.len() as u64);
        assert_eq!(cj.pc, ci.pc);
        assert_eq!(cj.get_v_q(5), ci.get_v_q(5), "v5 xtn mismatch");
        assert_eq!(cj.get_v_q(0), ci.get_v_q(0), "v0 scvtf+ld1 mismatch");
    }

    #[test]
    fn jit_matches_interpreter_for_uzp1_8b_4h() {
        let base = 0xC0000u64;
        let program: [u32; 2] = [
            0x0E06_1806, // uzp1 v6.8b, v0.8b, v6.8b
            0x0E45_1805, // uzp1 v5.4h, v0.4h, v5.4h
        ];
        let mut mem = GuestMemory::new();
        mem.map_zero(base, 0x1000).unwrap();
        for (i, ins) in program.iter().enumerate() {
            mem.write_u32(base + (i as u64) * 4, *ins).unwrap();
        }
        let setup = |c: &mut Cpu| {
            c.pc = base;
            c.set_v_q(0, 0xDEAD_BEEF_CAFE_BABE_0706_0504_0302_0100u128);
            c.set_v_q(5, 0x1111_2222_3333_4444_F00D_CCDD_AABB_9988u128);
            c.set_v_q(6, 0x5555_6666_7777_8888_1716_1514_1312_1110u128);
        };
        let mut ci = Cpu::new();
        let mut cj = Cpu::new();
        setup(&mut ci);
        setup(&mut cj);
        let mut hooks = NoHooks;
        for _ in 0..program.len() {
            step(&mut ci, &mut mem, &mut hooks).unwrap();
        }
        let mut jit = JitCache::new();
        assert_eq!(jit.try_run(&mut cj, &mut mem), program.len() as u64);
        assert_eq!(cj.pc, ci.pc);
        assert_eq!(cj.get_v_q(6), ci.get_v_q(6), "v6 uzp1.8b mismatch");
        assert_eq!(cj.get_v_q(5), ci.get_v_q(5), "v5 uzp1.4h mismatch");
    }

    #[test]
    fn jit_matches_interpreter_for_and_lsr_bfm_and_fabs_fneg() {
        let base = 0xB0000u64;
        let program: [u32; 5] = [
            0x0A43_05CE, // and   w14, w14, w3, lsr #1
            0x3300_0377, // bfxil w23, w27, #0, #1
            0x1E20_C000, // fabs  s0, s0
            0x1E21_4021, // fneg  s1, s1
            0x1E60_C042, // fabs  d2, d2
        ];
        let mut mem = GuestMemory::new();
        mem.map_zero(base, 0x1000).unwrap();
        for (i, ins) in program.iter().enumerate() {
            mem.write_u32(base + (i as u64) * 4, *ins).unwrap();
        }
        let setup = |c: &mut Cpu| {
            c.pc = base;
            c.set_x(14, 0xFFFF_FFFF);
            c.set_x(3, 0x1234_5678);
            c.set_x(23, 0xABCD_EF00);
            c.set_x(27, 0x0000_0001);
            c.set_v_s_f32(0, -3.5);
            c.set_v_s_f32(1, 0.0); // check -0.0 sign flip!
            c.set_v_d_f64(2, -9.25);
        };
        let mut ci = Cpu::new();
        let mut cj = Cpu::new();
        setup(&mut ci);
        setup(&mut cj);
        let mut hooks = NoHooks;
        for _ in 0..program.len() {
            step(&mut ci, &mut mem, &mut hooks).unwrap();
        }
        let mut jit = JitCache::new();
        assert_eq!(jit.try_run(&mut cj, &mut mem), program.len() as u64);
        assert_eq!(cj.pc, ci.pc);
        assert_eq!(cj.x(14), ci.x(14));
        assert_eq!(cj.x(23), ci.x(23));
        for r in 0..=2 {
            assert_eq!(cj.get_v_q(r), ci.get_v_q(r), "v{r} mismatch");
        }
    }

    #[test]
    fn jit_matches_interpreter_for_adrp_ands_and_single_bl() {
        let base = 0x1808_A66A8u64;
        let program: [u32; 4] = [
            0xD000_2C28, // adrp x8, #page
            0x7200_811F, // tst  w8, #1
            0xEA01_001F, // tst  x0, x1
            0x9400_0004, // bl   +16
        ];
        let mut mem = GuestMemory::new();
        mem.map_zero(0x1808_A6000, 0x2000).unwrap();
        for (i, ins) in program.iter().enumerate() {
            mem.write_u32(base + (i as u64) * 4, *ins).unwrap();
        }
        for (x0, x1) in [(0u64, 0xFFu64), (0x8000_0000_0000_0001u64, 0x8000_0000_0000_0000u64), (5u64, 1u64)] {
            let mut ci = Cpu::new();
            let mut cj = Cpu::new();
            ci.pc = base; cj.pc = base;
            ci.set_x(0, x0); cj.set_x(0, x0);
            ci.set_x(1, x1); cj.set_x(1, x1);
            let mut hooks = NoHooks;
            for _ in 0..program.len() {
                step(&mut ci, &mut mem, &mut hooks).unwrap();
            }
            let mut jit = JitCache::new();
            assert_eq!(jit.try_run(&mut cj, &mut mem), program.len() as u64);
            assert_eq!(cj.pc, ci.pc);
            assert_eq!(cj.x(8), ci.x(8));
            assert_eq!(cj.x(30), ci.x(30));
            assert_eq!(cj.nzcv, ci.nzcv, "nzcv mismatch for x0={x0:#x} x1={x1:#x}");
        }
        // Single standalone BL block must also compile now (count == 1 && terminated).
        let mut ci = Cpu::new();
        let mut cj = Cpu::new();
        ci.pc = base + 12; cj.pc = base + 12;
        let mut hooks = NoHooks;
        step(&mut ci, &mut mem, &mut hooks).unwrap();
        let mut jit = JitCache::new();
        assert_eq!(jit.try_run(&mut cj, &mut mem), 1);
        assert_eq!(cj.pc, ci.pc);
        assert_eq!(cj.x(30), ci.x(30));
    }

    #[test]
    fn jit_matches_interpreter_for_tbz_and_fp_ldp_stp() {
        let code_base = 0x90000u64;
        let data_base = 0xA0000u64;
        let program: [u32; 5] = [
            0x6D00_07E0, // stp  d0, d1, [sp]
            0x6D40_0FE2, // ldp  d2, d3, [sp]
            0x6DC2_23E9, // ldp  d9, d8, [sp, #0x20]
            0x36F8_0088, // tbz  w8, #31, +16
            0xD280_0029, // movz x9, #1
        ];
        let mut mem_i = GuestMemory::new();
        let mut mem_j = GuestMemory::new();
        for m in [&mut mem_i, &mut mem_j] {
            m.map_zero(code_base, 0x1000).unwrap();
            m.map_zero(data_base, 0x1000).unwrap();
            for (i, ins) in program.iter().enumerate() {
                m.write_u32(code_base + (i as u64) * 4, *ins).unwrap();
            }
            m.write_u64(data_base + 0x20, 1.5f64.to_bits()).unwrap();
            m.write_u64(data_base + 0x28, (-2.25f64).to_bits()).unwrap();
        }
        for init_x8 in [0x0000_0000u64, 0x8000_0000u64] {
            let setup = |c: &mut Cpu| {
                c.pc = code_base;
                c.sp = data_base;
                c.set_v_d_f64(0, 3.125);
                c.set_v_d_f64(1, -7.5);
                c.set_x(8, init_x8);
            };
            let mut ci = Cpu::new();
            let mut cj = Cpu::new();
            setup(&mut ci);
            setup(&mut cj);
            let mut hooks = NoHooks;
            for _ in 0..4 {
                step(&mut ci, &mut mem_i, &mut hooks).unwrap();
            }
            let mut jit = JitCache::new();
            assert_eq!(jit.try_run(&mut cj, &mut mem_j), 4);
            assert_eq!(cj.pc, ci.pc, "init_x8={init_x8:#x} pc mismatch");
            for r in [2, 3, 8, 9] {
                assert_eq!(cj.get_v_q(r), ci.get_v_q(r), "v{r} mismatch");
            }
        }
    }

    #[test]
    fn jit_matches_interpreter_for_advsimd_fmod_ops() {
        let base = 0x80000u64;
        let program: [u32; 6] = [
            0x0F80_9020, // fmul  v0.2s, v1.2s, v0.s[0]
            0x0EA0_0800, // rev64 v0.2s, v0.2s
            0x4F82_9062, // fmul  v2.4s, v3.4s, v2.s[0]
            0x4E23_D444, // fadd  v4.4s, v2.4s, v3.4s
            0x4EA1_D485, // fsub  v5.4s, v4.4s, v1.4s
            0x2E22_DC06, // fmul  v6.2s, v0.2s, v2.2s
        ];
        let mut mem = GuestMemory::new();
        mem.map_zero(base, 0x1000).unwrap();
        for (i, ins) in program.iter().enumerate() {
            mem.write_u32(base + (i as u64) * 4, *ins).unwrap();
        }
        let pack = |a: f32, b: f32, c: f32, d: f32| -> u128 {
            (a.to_bits() as u128)
                | ((b.to_bits() as u128) << 32)
                | ((c.to_bits() as u128) << 64)
                | ((d.to_bits() as u128) << 96)
        };
        let setup = |c: &mut Cpu| {
            c.pc = base;
            c.set_v_q(0, pack(2.0, -3.5, 99.0, -12.0));
            c.set_v_q(1, pack(1.25, 4.0, 0.5, -2.0));
            c.set_v_q(2, pack(0.5, 1.0, 2.0, 3.0));
            c.set_v_q(3, pack(3.0, -4.0, 5.0, -6.0));
        };
        let mut ci = Cpu::new();
        let mut cj = Cpu::new();
        setup(&mut ci);
        setup(&mut cj);
        let mut hooks = NoHooks;
        for _ in 0..program.len() {
            step(&mut ci, &mut mem, &mut hooks).unwrap();
        }
        let mut jit = JitCache::new();
        assert_eq!(jit.try_run(&mut cj, &mut mem), program.len() as u64);
        assert_eq!(cj.pc, ci.pc);
        for r in 0..=6 {
            assert_eq!(cj.get_v_q(r), ci.get_v_q(r), "v{r} mismatch");
        }
    }

    #[test]
    fn jit_matches_interpreter_for_flags_bcond_bl_ret() {
        let base = 0x50000u64;
        let program: [u32; 5] = [
            0x9100_1400, // add  x0, x0, #5
            0xF100_281F, // cmp  x0, #10   (subs xzr, x0, #10)
            0x5400_006A, // b.ge +12       (to base + 20)
            0xD280_0021, // movz x1, #1
            0xD65F_03C0, // ret
        ];
        let mut mem = GuestMemory::new();
        mem.map_zero(base, 0x1000).unwrap();
        for (i, ins) in program.iter().enumerate() {
            mem.write_u32(base + (i as u64) * 4, *ins).unwrap();
        }
        for init_x0 in [3u64, 5u64, 9u64] {
            let mut ci = Cpu::new();
            let mut cj = Cpu::new();
            ci.pc = base; cj.pc = base;
            ci.set_x(0, init_x0); cj.set_x(0, init_x0);
            ci.set_x(30, 0xDEAD_BEE0); cj.set_x(30, 0xDEAD_BEE0);
            let mut hooks = NoHooks;
            for _ in 0..3 {
                step(&mut ci, &mut mem, &mut hooks).unwrap();
            }
            let mut jit = JitCache::new();
            assert!(jit.try_run(&mut cj, &mut mem) > 0);
            assert_eq!(cj.pc, ci.pc, "init_x0={init_x0} pc mismatch");
            assert_eq!(cj.x(0), ci.x(0), "init_x0={init_x0} x0 mismatch");
            assert_eq!(cj.nzcv, ci.nzcv, "init_x0={init_x0} nzcv mismatch: jit=0x{:x} interp=0x{:x}", cj.nzcv, ci.nzcv);
        }
    }

    #[test]
    fn jit_matches_interpreter_for_lzma_inner_loop() {
        let code_base = 0x60000u64;
        let data_base = 0x70000u64;
        // Verbatim hot instructions from libmain.so 0xb6bee8..0xb6bf44 (LZMA range decoder)
        let program: [u32; 24] = [
            0x5318_7C75, // lsr   w21, w3, #24
            0x3500_0095, // cbnz  w21, +16
            0x3840_15B5, // ldrb  w21, [x13], #1
            0x5318_5C63, // lsl   w3, w3, #8
            0x2A16_22B6, // orr   w22, w21, w22, lsl #8
            0x7871_78B5, // ldrh  w21, [x5, x17, lsl #1]
            0x530B_7C77, // lsr   w23, w3, #11
            0x1B15_7EF9, // mul   w25, w23, w21
            0xD37F_FA37, // lsl   x23, x17, #1
            0x4B15_031A, // sub   w26, w24, w21
            0x4B55_16BB, // sub   w27, w21, w21, lsr #5
            0x0B5A_16B5, // add   w21, w21, w26, lsr #5
            0xB240_02FA, // orr   x26, x23, #1
            0x6B19_02DF, // cmp   w22, w25
            0x4B19_0063, // sub   w3, w3, w25
            0x4B19_02C7, // sub   w7, w22, w25
            0x9A97_2357, // csel  x23, x26, x23, cs
            0x1A95_2375, // csel  w21, w27, w21, cs
            0x1A99_2063, // csel  w3, w3, w25, cs
            0x1A96_20F6, // csel  w22, w7, w22, cs
            0xF104_02FF, // cmp   x23, #0x100
            0x7831_78B5, // strh  w21, [x5, x17, lsl #1]
            0xAA17_03F1, // mov   x17, x23
            0x54FF_FD23, // b.cc  -92
        ];
        let mut mem_i = GuestMemory::new();
        let mut mem_j = GuestMemory::new();
        for m in [&mut mem_i, &mut mem_j] {
            m.map_zero(code_base, 0x1000).unwrap();
            m.map_zero(data_base, 0x1000).unwrap();
            for (i, ins) in program.iter().enumerate() {
                m.write_u32(code_base + (i as u64) * 4, *ins).unwrap();
            }
            m.write_u8(data_base + 0x100, 0xAB).unwrap();
            m.write_u16(data_base + 0x202, 1024).unwrap();
            m.write_u16(data_base + 0x204, 1500).unwrap();
            m.write_u16(data_base + 0x206, 800).unwrap();
        }
        let setup = |c: &mut Cpu| {
            c.pc = code_base;
            c.set_x(3, 0x00FF_FFFF); // triggers range refill!
            c.set_x(5, data_base + 0x200);
            c.set_x(13, data_base + 0x100);
            c.set_x(17, 1);
            c.set_x(22, 0x1234_56);
            c.set_x(24, 2048);
        };
        let mut ci = Cpu::new();
        let mut cj = Cpu::new();
        setup(&mut ci);
        setup(&mut cj);
        let mut hooks = NoHooks;
        // First step is CBNZ (not taken -> runs body 0..24 = 24 steps)
        let mut jit = JitCache::new();
        assert!(jit.try_run(&mut cj, &mut mem_j) > 0);
        // Step interpreter until it reaches the same branch boundary (2 steps for CBNZ, then 22 steps)
        for _ in 0..2 {
            step(&mut ci, &mut mem_i, &mut hooks).unwrap();
        }
        assert_eq!(cj.pc, ci.pc);
        // Now run the entire 22-instruction LZMA body natively in ONE compiled block!
        assert!(jit.try_run(&mut cj, &mut mem_j) > 0);
        for _ in 0..22 {
            step(&mut ci, &mut mem_i, &mut hooks).unwrap();
        }
        assert_eq!(cj.pc, ci.pc, "pc mismatch");
        assert_eq!(cj.regs, ci.regs, "regs mismatch");
        assert_eq!(cj.nzcv, ci.nzcv, "nzcv mismatch");
        assert_eq!(mem_j.read_u16(data_base + 0x202).unwrap(), mem_i.read_u16(data_base + 0x202).unwrap());
    }

    #[test]
    fn bench_lzma_jit_vs_instcache() {
        let code_base = 0x60000u64;
        let data_base = 0x70000u64;
        let program: [u32; 22] = [
            0x3840_15B5, 0x5318_5C63, 0x2A16_22B6, 0x7871_78B5,
            0x530B_7C77, 0x1B15_7EF9, 0xD37F_FA37, 0x4B15_031A,
            0x4B55_16BB, 0x0B5A_16B5, 0xB240_02FA, 0x6B19_02DF,
            0x4B19_0063, 0x4B19_02C7, 0x9A97_2357, 0x1A95_2375,
            0x1A99_2063, 0x1A96_20F6, 0xF104_02FF, 0x7831_78B5,
            0xAA17_03F1, 0x54FF_FD23,
        ];
        let mut mem_i = GuestMemory::new();
        let mut mem_j = GuestMemory::new();
        for m in [&mut mem_i, &mut mem_j] {
            m.map_zero(code_base, 0x1000).unwrap();
            m.map_zero(data_base, 0x2000).unwrap();
            for (i, ins) in program.iter().enumerate() {
                m.write_u32(code_base + (i as u64) * 4, *ins).unwrap();
            }
            m.write_u16(data_base + 0x202, 1024).unwrap();
        }
        let iters = 200_000u64;
        let mut ci = Cpu::new();
        let mut cj = Cpu::new();
        for c in [&mut ci, &mut cj] {
            c.set_x(3, 0x00FF_FFFF);
            c.set_x(5, data_base + 0x200);
            c.set_x(13, data_base + 0x100);
            c.set_x(17, 1);
            c.set_x(22, 0x1234_56);
            c.set_x(24, 2048);
        }
        let mut hooks = NoHooks;
        let mut ic = crate::InstCache::new();
        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            ci.pc = code_base;
            ci.set_x(13, data_base + 0x100);
            ci.set_x(17, 1);
            ci.set_x(3, 0x00FF_FFFF);
            for _ in 0..22 {
                let _ = ic.step_cached(&mut ci, &mut mem_i, &mut hooks);
            }
        }
        let dt_i = t0.elapsed();
        let mut jit = JitCache::new();
        let t1 = std::time::Instant::now();
        for _ in 0..iters {
            cj.pc = code_base;
            cj.set_x(13, data_base + 0x100);
            cj.set_x(17, 1);
            cj.set_x(3, 0x00FF_FFFF);
            assert!(jit.try_run(&mut cj, &mut mem_j) > 0);
        }
        let dt_j = t1.elapsed();
        eprintln!(
            "LZMA 22-insn x {iters}: InstCache={:.2}ms JIT={:.2}ms speedup={:.2}x",
            dt_i.as_secs_f64() * 1e3,
            dt_j.as_secs_f64() * 1e3,
            dt_i.as_secs_f64() / dt_j.as_secs_f64().max(1e-9),
        );
    }
}
