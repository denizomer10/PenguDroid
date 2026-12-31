//! Zero-dependency x86_64 basic-block JIT for PenguDroid's AArch64 layer.
//!
//! Architecture inspired by FEX's `JIT/` + `LookupCache.h` direct-mapped L1
//! table: each compiled block is a plain leaf function taking `cpu: *mut Cpu`
//! in `rdi` and returning the next guest `pc` in `rax`. Unsupported
//! instructions cleanly terminate the block so the interpreter handles them
//! with bit-exact semantics.

use crate::cpu::Cpu;
use crate::memory::GuestMemory;

/// Signature of a compiled ARM64 basic block: `(cpu: *mut Cpu, mem: *mut GuestMemory) -> next_pc`.
pub type BlockFn = extern "C" fn(*mut Cpu, *mut GuestMemory) -> u64;

const L1_SIZE: usize = 4096;
const L1_MASK: usize = L1_SIZE - 1;
const MAX_BLOCK_INSNS: usize = 48;
const CODE_BUF_SIZE: usize = 8 * 1024 * 1024; // 8 MiB executable slab

const REGS_OFF: i32 = std::mem::offset_of!(Cpu, regs) as i32;
const SP_OFF: i32 = std::mem::offset_of!(Cpu, sp) as i32;
const V_OFF: i32 = std::mem::offset_of!(Cpu, v) as i32;

#[cfg(all(unix, target_arch = "x86_64"))]
extern "C" fn jit_mem_read(mem: *mut GuestMemory, addr: u64, size: u64) -> u64 {
    // SAFETY: `mem` is valid for the duration of the compiled block call.
    let m = unsafe { &*mem };
    m.read_int(addr, size as usize).unwrap_or(0)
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

    fn emit_epilogue_ret_rax(&mut self) {
        // add rsp, 8; pop r15; pop r14; ret
        self.bytes(&[0x48, 0x83, 0xC4, 0x08, 0x41, 0x5F, 0x41, 0x5E, 0xC3]);
    }

    fn emit_ret_pc(&mut self, next_pc: u64) {
        self.mov_rax_imm64(next_pc);
        self.emit_epilogue_ret_rax();
    }

    /// Call `jit_mem_read(mem=r14, addr=rax, size=size)`. Result is returned in `rax`.
    fn emit_call_mem_read(&mut self, size: u64) {
        self.bytes(&[0x4C, 0x89, 0xF7]); // mov rdi, r14
        self.bytes(&[0x48, 0x89, 0xC6]); // mov rsi, rax
        self.bytes(&[0x48, 0xBA]);       // mov rdx, size
        self.u64(size);
        self.mov_rax_imm64(jit_mem_read as *const () as usize as u64);
        self.bytes(&[0xFF, 0xD0]);       // call rax
    }

    /// Call `jit_mem_write(mem=r14, addr=rax, size=size, val=rcx)`.
    fn emit_call_mem_write(&mut self, size: u64) {
        self.bytes(&[0x4C, 0x89, 0xF7]); // mov rdi, r14
        self.bytes(&[0x48, 0x89, 0xC6]); // mov rsi, rax
        self.bytes(&[0x48, 0xBA]);       // mov rdx, size
        self.u64(size);
        // rcx already holds val!
        self.mov_rax_imm64(jit_mem_write as *const () as usize as u64);
        self.bytes(&[0xFF, 0xD0]);       // call rax
    }

    /// Emit one AArch64 instruction. Returns `Ok(Some(branch_target))` for a
    /// block-terminating branch, `Ok(None)` to continue the block, or `Err(())`
    /// if the instruction is not lowered yet.
    fn lower(&mut self, pc: u64, instr: u32) -> Result<Option<u64>, ()> {
        // B (unconditional relative branch)
        if (instr & 0xFC00_0000) == 0x1400_0000 {
            let imm26 = (instr & 0x03FF_FFFF) as i64;
            let disp = ((imm26 << 38) >> 36) as i64;
            let target = (pc as i64).wrapping_add(disp) as u64;
            return Ok(Some(target));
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
        // LDR / STR (register offset, LSL #0 or #size, option == 0b011 UXTX)
        if (instr & 0x3B20_0C00) == 0x3820_0800 && ((instr >> 13) & 7) == 3 {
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
            self.load_rcx(rm, true);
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
        // ADD / SUB (immediate, non-flag-setting)
        if (instr & 0x3F80_0000) == 0x1100_0000 {
            let sf = (instr >> 31) != 0;
            let is_sub = ((instr >> 30) & 1) != 0;
            let shift = ((instr >> 22) & 1) != 0;
            let imm12 = ((instr >> 10) & 0xFFF) as u64;
            let imm = if shift { imm12 << 12 } else { imm12 };
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, true);
            self.mov_rcx_imm64(imm);
            if is_sub {
                self.bytes(&[0x48, 0x29, 0xC8]); // sub rax, rcx
            } else {
                self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
            }
            self.store_rax(rd, sf, true);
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
        // ADD / SUB (shifted register, shift == 0, non-flag-setting)
        if (instr & 0x3F20_0000) == 0x0B00_0000 && ((instr >> 10) & 0x3F) == 0 {
            let sf = (instr >> 31) != 0;
            let is_sub = ((instr >> 30) & 1) != 0;
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, false);
            self.load_rcx(rm, sf);
            if is_sub {
                self.bytes(&[0x48, 0x29, 0xC8]); // sub rax, rcx
            } else {
                self.bytes(&[0x48, 0x01, 0xC8]); // add rax, rcx
            }
            self.store_rax(rd, sf, false);
            return Ok(None);
        }
        // AND / ORR / EOR (shifted register, shift == 0, N == 0)
        if (instr & 0x1FE0_0000) == 0x0A00_0000 && ((instr >> 10) & 0x3F) == 0 {
            let sf = (instr >> 31) != 0;
            let opc = (instr >> 29) & 3;
            let rm = (instr >> 16) & 31;
            let rn = (instr >> 5) & 31;
            let rd = instr & 31;
            self.load_rax(rn, sf, false);
            self.load_rcx(rm, sf);
            match opc {
                0 => self.bytes(&[0x48, 0x21, 0xC8]), // and rax, rcx
                1 => self.bytes(&[0x48, 0x09, 0xC8]), // or rax, rcx
                2 => self.bytes(&[0x48, 0x31, 0xC8]), // xor rax, rcx
                _ => return Err(()),
            }
            self.store_rax(rd, sf, false);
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
        Err(())
    }
}

#[derive(Clone, Copy)]
struct JitEntry {
    pc: u64,
    func: Option<BlockFn>,
}

/// FEX-style direct-mapped L1 cache of compiled x86_64 basic blocks.
pub struct JitCache {
    #[cfg(all(unix, target_arch = "x86_64"))]
    code: Option<CodeBuf>,
    #[cfg(all(unix, target_arch = "x86_64"))]
    l1: Box<[JitEntry; L1_SIZE]>,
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
            l1: vec![JitEntry { pc: u64::MAX, func: None }; L1_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
            compiled_blocks: 0,
            executed_blocks: 0,
        }
    }

    pub fn invalidate(&mut self) {
        #[cfg(all(unix, target_arch = "x86_64"))]
        for e in self.l1.iter_mut() {
            e.pc = u64::MAX;
            e.func = None;
        }
    }

    /// Execute a compiled basic block starting at `cpu.pc`. Returns `true` if
    /// at least one instruction was executed natively (and updates `cpu.pc`).
    #[cfg(all(unix, target_arch = "x86_64"))]
    pub fn try_run(&mut self, cpu: &mut Cpu, memory: &mut GuestMemory) -> bool {
        let start_pc = cpu.pc;
        if start_pc & 3 != 0 {
            return false;
        }
        let slot = ((start_pc >> 2) as usize) & L1_MASK;
        let func = if self.l1[slot].pc == start_pc {
            self.l1[slot].func
        } else {
            let compiled = self.compile(start_pc, memory);
            self.l1[slot] = JitEntry { pc: start_pc, func: compiled };
            compiled
        };
        if let Some(f) = func {
            cpu.pc = f(cpu as *mut Cpu, memory as *mut GuestMemory);
            self.executed_blocks += 1;
            true
        } else {
            false
        }
    }

    #[cfg(not(all(unix, target_arch = "x86_64")))]
    pub fn try_run(&mut self, _cpu: &mut Cpu, _memory: &mut GuestMemory) -> bool {
        false
    }

    #[cfg(all(unix, target_arch = "x86_64"))]
    fn compile(&mut self, start_pc: u64, memory: &GuestMemory) -> Option<BlockFn> {
        let code = self.code.as_mut()?;
        let mut em = Emitter::new();
        em.emit_prologue();
        let mut pc = start_pc;
        let mut count = 0usize;
        let mut exit_pc = start_pc;
        let mut rax_has_pc = false;
        while count < MAX_BLOCK_INSNS {
            let Ok(instr) = memory.fetch_u32(pc) else { break };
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
                    break;
                }
                Err(()) => break,
            }
        }
        if count == 0 {
            return None;
        }
        if rax_has_pc {
            em.emit_epilogue_ret_rax();
        } else {
            em.emit_ret_pc(exit_pc);
        }
        let func = code.emit_slice(&em.buf)?;
        self.compiled_blocks += 1;
        Some(func)
    }
}

#[cfg(all(test, unix, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::{Hooks, Memory, step};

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
        assert!(jit.try_run(&mut cpu_jit, &mut mem));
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
        assert!(jit.try_run(&mut cpu_jit, &mut mem));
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
        assert!(jit.try_run(&mut cj, &mut mem_j));
        assert_eq!(cj.pc, ci.pc);
        assert_eq!(cj.x(3), ci.x(3));
        assert_eq!(cj.get_v_q(2), ci.get_v_q(2));
        assert_eq!(cj.get_v_q(3), ci.get_v_q(3));
        assert_eq!(mem_j.read_u32(data_base + 0x100).unwrap(), mem_i.read_u32(data_base + 0x100).unwrap());
    }
}
