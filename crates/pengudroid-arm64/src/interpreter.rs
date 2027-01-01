//! AArch64 (ARM64) user-mode instruction interpreter.
//!
//! The interpreter favours correctness and clear diagnostics over speed: every
//! unsupported or invalid encoding yields a [`Fault`] containing the faulting
//! `pc`, the raw instruction word and a descriptive message. No instruction
//! decoder panics on malformed input.

use crate::cpu::Cpu;
use crate::memory::GuestMemory;
use std::fmt;

/// Classification of an interpreter fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultKind {
    /// The encoding is not implemented or is architecturally unallocated.
    Unsupported,
    /// A memory access failed (unmapped address, invalid address, ...).
    Memory {
        addr: u64,
        size: u64,
        write: bool,
    },
    /// The PC (or a branch target) is not 4-byte aligned.
    PcAlignment(u64),
    /// Any other execution fault (e.g. BRK, WFI with no wakeup, step limit).
    Other,
}

/// A clean execution fault, never a panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub pc: u64,
    pub opcode: u32,
    pub kind: FaultKind,
    pub message: String,
}

impl Fault {
    pub fn unsupported(pc: u64, opcode: u32, message: impl Into<String>) -> Self {
        Self {
            pc,
            opcode,
            kind: FaultKind::Unsupported,
            message: message.into(),
        }
    }

    pub fn memory(
        pc: u64,
        opcode: u32,
        addr: u64,
        size: u64,
        write: bool,
        message: impl Into<String>,
    ) -> Self {
        Self {
            pc,
            opcode,
            kind: FaultKind::Memory { addr, size, write },
            message: message.into(),
        }
    }

    pub fn pc_alignment(pc: u64, opcode: u32, target: u64) -> Self {
        Self {
            pc,
            opcode,
            kind: FaultKind::PcAlignment(target),
            message: format!("misaligned PC target 0x{target:x} (pc=0x{pc:x})"),
        }
    }

    pub fn other(pc: u64, opcode: u32, message: impl Into<String>) -> Self {
        Self {
            pc,
            opcode,
            kind: FaultKind::Other,
            message: message.into(),
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "fault at pc=0x{:x} opcode=0x{:08x}: {}",
            self.pc, self.opcode, self.message
        )
    }
}

impl std::error::Error for Fault {}

/// Result of executing one instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Normal instruction execution; continue at `cpu.pc`.
    Continue,
    /// `SVC` was executed. `cpu.pc` already points to the instruction after
    /// the `SVC`; the handler should write the result with
    /// [`Cpu::set_syscall_return`] and resume execution.
    Syscall { number: u64, args: [u64; 6] },
    /// `RET` was executed and `cpu.pc` has been set to the return address.
    Return,
}

/// Hooks for interpreter events. All methods default to no-ops.
pub trait Hooks {
    fn on_instruction(&mut self, _cpu: &mut Cpu, _pc: u64, _instr: u32) {}
    fn on_svc(&mut self, _cpu: &mut Cpu, _number: u64, _args: [u64; 6]) {}
}

impl Hooks for () {}

const L1_SIZE: usize = 4096;
const L1_MASK: usize = L1_SIZE - 1;

#[derive(Clone, Copy)]
struct CacheEntry {
    pc: u64,
    instr: u32,
    group: u8,
}

/// Lock-free direct-mapped L1 decoded-instruction cache (inspired by FEX's
/// `LookupCache` L1 table). Eliminates `GuestMemory::fetch_u32` and top-level
/// encoding classification on hot-loop hits.
pub struct InstCache {
    entries: Box<[CacheEntry; L1_SIZE]>,
}

impl Default for InstCache {
    fn default() -> Self {
        Self::new()
    }
}

impl InstCache {
    pub fn new() -> Self {
        Self {
            entries: vec![CacheEntry { pc: u64::MAX, instr: 0, group: 0xFF }; L1_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        }
    }

    pub fn invalidate(&mut self) {
        for e in self.entries.iter_mut() {
            e.pc = u64::MAX;
        }
    }

    #[inline(always)]
    pub fn step_cached<H: Hooks + ?Sized>(
        &mut self,
        cpu: &mut Cpu,
        memory: &mut GuestMemory,
        hooks: &mut H,
    ) -> Result<Step, Fault> {
        let pc = cpu.pc;
        if pc & 3 != 0 {
            return Err(Fault::pc_alignment(pc, 0, pc));
        }
        let slot = ((pc >> 2) as usize) & L1_MASK;
        let entry = &mut self.entries[slot];
        let (instr, group) = if entry.pc == pc {
            (entry.instr, entry.group)
        } else {
            let instr = match memory.fetch_u32(pc) {
                Ok(v) => v,
                Err(e) => {
                    return Err(Fault::memory(
                        pc,
                        0,
                        pc,
                        4,
                        false,
                        format!("instruction fetch failed: {e}"),
                    ));
                }
            };
            let group = match (instr >> 25) & 0xF {
                0b1000 | 0b1001 => 0,
                0b1010 | 0b1011 => 1,
                0b0100 | 0b0110 | 0b1100 | 0b1110 => 2,
                0b0101 | 0b1101 => 3,
                0b0111 | 0b1111 => 4,
                _ => 5,
            };
            entry.pc = pc;
            entry.instr = instr;
            entry.group = group;
            (instr, group)
        };
        hooks.on_instruction(cpu, pc, instr);
        cpu.pc = pc.wrapping_add(4);
        match group {
            0 => { if let Some(r) = exec_dp_immediate(cpu, pc, instr) { return r; } }
            1 => { if let Some(r) = exec_branch_system(cpu, memory, hooks, pc, instr) { return r; } }
            2 => { if let Some(r) = exec_load_store(cpu, memory, pc, instr) { return r; } }
            3 => { if let Some(r) = exec_dp_register(cpu, pc, instr) { return r; } }
            4 => {
                if let Some(r) = exec_fp_simd(cpu, memory, pc, instr) { return r; }
                if let Some(r) = exec_load_store(cpu, memory, pc, instr) { return r; }
            }
            _ => {}
        }
        if let Some(res) = exec_load_store(cpu, memory, pc, instr) { return res; }
        if let Some(res) = exec_dp_immediate(cpu, pc, instr) { return res; }
        if let Some(res) = exec_dp_register(cpu, pc, instr) { return res; }
        if let Some(res) = exec_branch_system(cpu, memory, hooks, pc, instr) { return res; }
        if let Some(res) = exec_fp_simd(cpu, memory, pc, instr) { return res; }
        Err(Fault::unsupported(pc, instr, "unrecognised or unsupported instruction"))
    }
}

/// Execute one instruction at `cpu.pc`.
pub fn step<H: Hooks + ?Sized>(
    cpu: &mut Cpu,
    memory: &mut GuestMemory,
    hooks: &mut H,
) -> Result<Step, Fault> {
    let pc = cpu.pc;
    if pc & 3 != 0 {
        return Err(Fault::pc_alignment(pc, 0, pc));
    }
    let instr = match memory.fetch_u32(pc) {
        Ok(v) => v,
        Err(e) => {
            return Err(Fault::memory(
                pc,
                0,
                pc,
                4,
                false,
                format!("instruction fetch failed: {e}"),
            ));
        }
    };
    hooks.on_instruction(cpu, pc, instr);
    cpu.pc = pc.wrapping_add(4);

    // Fast O(1) top-level ARMv8-A encoding-group dispatch on op0 = bits[28:25].
    // Falls through cleanly on None so no instruction can ever be misrouted.
    match (instr >> 25) & 0xF {
        0b1000 | 0b1001 => {
            if let Some(res) = exec_dp_immediate(cpu, pc, instr) { return res; }
        }
        0b1010 | 0b1011 => {
            if let Some(res) = exec_branch_system(cpu, memory, hooks, pc, instr) { return res; }
        }
        0b0100 | 0b0110 | 0b1100 | 0b1110 => {
            if let Some(res) = exec_load_store(cpu, memory, pc, instr) { return res; }
        }
        0b0101 | 0b1101 => {
            if let Some(res) = exec_dp_register(cpu, pc, instr) { return res; }
        }
        0b0111 | 0b1111 => {
            if let Some(res) = exec_fp_simd(cpu, memory, pc, instr) { return res; }
            if let Some(res) = exec_load_store(cpu, memory, pc, instr) { return res; }
        }
        _ => {}
    }
    if let Some(res) = exec_load_store(cpu, memory, pc, instr) {
        return res;
    }
    if let Some(res) = exec_dp_immediate(cpu, pc, instr) {
        return res;
    }
    if let Some(res) = exec_dp_register(cpu, pc, instr) {
        return res;
    }
    if let Some(res) = exec_branch_system(cpu, memory, hooks, pc, instr) {
        return res;
    }
    if let Some(res) = exec_fp_simd(cpu, memory, pc, instr) {
        return res;
    }
    Err(Fault::unsupported(pc, instr, "unrecognised or unsupported instruction"))
}

// ---------------------------------------------------------------------------
// Common helpers
// ---------------------------------------------------------------------------

#[inline]
fn bit(v: u32, pos: u32) -> u32 {
    (v >> pos) & 1
}

#[inline]
fn bits(v: u32, hi: u32, lo: u32) -> u32 {
    let width = hi - lo + 1;
    if width == 32 {
        v >> lo
    } else {
        (v >> lo) & ((1u32 << width) - 1)
    }
}

#[inline]
fn sign_extend(value: u64, bits: u32) -> i64 {
    debug_assert!((1..=64).contains(&bits));
    let shift = 64 - bits;
    ((value << shift) as i64) >> shift
}

#[inline]
fn width_mask(is64: bool) -> u64 {
    if is64 { u64::MAX } else { 0xFFFF_FFFF }
}

#[inline]
fn trunc_width(value: u64, is64: bool) -> u64 {
    if is64 { value } else { value & 0xFFFF_FFFF }
}

#[inline]
fn low_mask(bits_count: u32) -> u64 {
    if bits_count >= 64 {
        u64::MAX
    } else if bits_count == 0 {
        0
    } else {
        (1u64 << bits_count) - 1
    }
}

fn add_with_carry(a: u64, b: u64, carry_in: bool, is64: bool) -> (u64, u32) {
    let width = if is64 { 64u32 } else { 32u32 };
    let mask = width_mask(is64);
    let a = a & mask;
    let b = b & mask;
    let cin = carry_in as u64;

    let unsigned_sum = a as u128 + b as u128 + cin as u128;
    let res = (unsigned_sum as u64) & mask;
    let carry = if is64 {
        (unsigned_sum >> 64) != 0
    } else {
        (unsigned_sum >> 32) != 0
    };

    let to_signed = |v: u64| -> i128 {
        if is64 {
            (v as i64) as i128
        } else {
            (v as u32 as i32) as i128
        }
    };
    let signed_sum = to_signed(a) + to_signed(b) + cin as i128;
    let overflow = signed_sum != to_signed(res);
    let n = ((res >> (width - 1)) & 1) != 0;
    let z = res == 0;
    let mut flags = 0u32;
    if n {
        flags |= 1 << 31;
    }
    if z {
        flags |= 1 << 30;
    }
    if carry {
        flags |= 1 << 29;
    }
    if overflow {
        flags |= 1 << 28;
    }
    (res, flags)
}

fn do_add(a: u64, b: u64, sub: bool, set_flags: bool, is64: bool) -> (u64, Option<u32>) {
    let mask = width_mask(is64);
    let (res, flags) = if sub {
        add_with_carry(a, (!b) & mask, true, is64)
    } else {
        add_with_carry(a, b, false, is64)
    };
    let res = res & mask;
    (res, if set_flags { Some(flags) } else { None })
}

/// Shift `value` by `amount` using kind 0=LSL, 1=LSR, 2=ASR, 3=ROR.
/// `amount` is expected to be already reduced modulo the register width where
/// the instruction semantics require it.
fn shift_value(value: u64, amount: u32, kind: u32, is64: bool) -> u64 {
    let width = if is64 { 64u32 } else { 32u32 };
    let mask = width_mask(is64);
    let v = value & mask;
    let sh = amount % width;
    match kind {
        0 => {
            if is64 {
                v.wrapping_shl(sh)
            } else {
                ((v as u32).wrapping_shl(sh)) as u64
            }
        }
        1 => {
            if is64 {
                v >> sh
            } else {
                ((v as u32) >> sh) as u64
            }
        }
        2 => {
            if is64 {
                ((v as i64) >> sh) as u64
            } else {
                (((v as u32 as i32) >> sh) as u32) as u64
            }
        }
        3 => {
            if is64 {
                v.rotate_right(sh)
            } else {
                ((v as u32).rotate_right(sh)) as u64
            }
        }
        _ => unreachable!(),
    }
}

fn extend_reg(value: u64, option: u32) -> u64 {
    match option & 7 {
        0 => (value & 0xFF) as u64,
        1 => (value & 0xFFFF) as u64,
        2 => (value & 0xFFFF_FFFF) as u64,
        3 => value,
        4 => ((value as u8 as i8) as i64) as u64,
        5 => ((value as u16 as i16) as i64) as u64,
        6 => ((value as u32 as i32) as i64) as u64,
        7 => value,
        _ => unreachable!(),
    }
}

fn sign_extend_bits(value: u64, width: u32) -> u64 {
    sign_extend(value, width) as u64
}

fn read_zr_w(cpu: &Cpu, r: u32, is64: bool) -> u64 {
    let v = cpu.x(r);
    if is64 { v } else { v & 0xFFFF_FFFF }
}

fn write_zr(cpu: &mut Cpu, r: u32, value: u64, is64: bool) {
    let v = if is64 { value } else { value & 0xFFFF_FFFF };
    cpu.set_x(r, v);
}

fn read_sp_or_zr(cpu: &Cpu, r: u32, is64: bool) -> u64 {
    if r == 31 {
        if is64 { cpu.sp } else { (cpu.sp as u32) as u64 }
    } else {
        read_zr_w(cpu, r, is64)
    }
}

fn write_sp_or_zr(cpu: &mut Cpu, r: u32, value: u64, is64: bool, allow_sp: bool) {
    let v = if is64 { value } else { value & 0xFFFF_FFFF };
    if r == 31 {
        if allow_sp {
            if is64 {
                cpu.sp = v;
            } else {
                cpu.sp = (cpu.sp & !0xFFFF_FFFF) | v;
            }
        }
    } else {
        cpu.regs[r as usize] = v;
    }
}

fn check_branch_target(pc: u64, instr: u32, target: u64) -> Result<u64, Fault> {
    // Host pointers (above HOST_ACCESS_MIN) are intercepted by the bridge
    // run loop and forwarded to the host; x86-64 entry points are not
    // required to be 4-byte aligned (LTO may merge trivial stubs to odd
    // offsets), so only guest targets need the AArch64 alignment check.
    if target & 3 != 0 && target < crate::memory::HOST_ACCESS_MIN {
        return Err(Fault::pc_alignment(pc, instr, target));
    }
    Ok(target)
}

fn mem_read_bytes<const N: usize>(
    mem: &GuestMemory,
    pc: u64,
    instr: u32,
    addr: u64,
) -> Result<[u8; N], Fault> {
    let mut buf = [0u8; N];
    mem.read_bytes(addr, &mut buf).map_err(|e| {
        Fault::memory(
            pc,
            instr,
            addr,
            N as u64,
            false,
            format!("read of {N} bytes at 0x{addr:x} failed: {e}"),
        )
    })?;
    Ok(buf)
}

fn mem_write_bytes(
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
    addr: u64,
    data: &[u8],
) -> Result<(), Fault> {
    mem.write_bytes(addr, data).map_err(|e| {
        Fault::memory(
            pc,
            instr,
            addr,
            data.len() as u64,
            true,
            format!("write of {} bytes at 0x{addr:x} failed: {e}", data.len()),
        )
    })
}

fn mem_read_le(
    mem: &GuestMemory,
    pc: u64,
    instr: u32,
    addr: u64,
    size: usize,
) -> Result<u64, Fault> {
    if let Some(v) = mem.read_int(addr, size) {
        return Ok(v);
    }
    let mut buf = [0u8; 8];
    mem.read_bytes(addr, &mut buf[..size]).map_err(|e| {
        Fault::memory(
            pc,
            instr,
            addr,
            size as u64,
            false,
            format!("read of {size} bytes at 0x{addr:x} failed: {e}"),
        )
    })?;
    Ok(u64::from_le_bytes(buf))
}

fn mem_write_le(
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
    addr: u64,
    size: usize,
    value: u64,
) -> Result<(), Fault> {
    if mem.write_int(addr, size, value) {
        return Ok(());
    }
    let bytes = value.to_le_bytes();
    mem_write_bytes(mem, pc, instr, addr, &bytes[..size])
}

fn mem_read_u128(
    mem: &GuestMemory,
    pc: u64,
    instr: u32,
    addr: u64,
) -> Result<u128, Fault> {
    let b = mem_read_bytes::<16>(mem, pc, instr, addr)?;
    Ok(u128::from_le_bytes(b))
}

fn mem_write_u128(
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
    addr: u64,
    value: u128,
) -> Result<(), Fault> {
    let b = value.to_le_bytes();
    mem_write_bytes(mem, pc, instr, addr, &b)
}

// ---------------------------------------------------------------------------
// Data processing - immediate
// ---------------------------------------------------------------------------

fn decode_bitmask_immediate(n: u32, imms: u32, immr: u32, sf: bool) -> Option<u64> {
    let combined = ((n & 1) << 6) | ((!imms) & 0x3F);
    if combined == 0 {
        return None;
    }
    let len = 31 - combined.leading_zeros();
    if len < 1 {
        return None;
    }
    if !sf && n != 0 {
        return None;
    }
    if !sf && len > 5 {
        return None;
    }
    if len > 6 {
        return None;
    }
    let esize = 1u32 << len;
    let s = imms & (esize - 1);
    let r = immr & (esize - 1);
    if s == esize - 1 {
        // All-zeros / all-ones patterns are not encodable as bitmask immediates.
        return None;
    }
    let mask_e = low_mask(esize);
    let ones = low_mask(s + 1);
    let rot = if r == 0 {
        ones
    } else {
        ((ones >> r) | (ones << (esize - r))) & mask_e
    };
    let width = if sf { 64 } else { 32 };
    let mut result = 0u64;
    let mut pos = 0u32;
    while pos < width {
        result |= rot << pos;
        pos += esize;
    }
    if sf {
        Some(result)
    } else {
        Some(result & 0xFFFF_FFFF)
    }
}

fn exec_dp_immediate(cpu: &mut Cpu, pc: u64, instr: u32) -> Option<Result<Step, Fault>> {
    // PC-relative addressing: ADR / ADRP.
    if (instr & 0x1F00_0000) == 0x1000_0000 {
        let op = bit(instr, 31);
        let immlo = bits(instr, 30, 29);
        let immhi = bits(instr, 23, 5);
        let imm21 = ((immhi << 2) | immlo) as u64;
        let rd = bits(instr, 4, 0);
        let value = if op == 0 {
            (pc as i64).wrapping_add(sign_extend(imm21, 21)) as u64
        } else {
            let base = pc & !0xFFF;
            let imm = sign_extend(imm21, 21) << 12;
            (base as i64).wrapping_add(imm) as u64
        };
        write_zr(cpu, rd, value, true);
        return Some(Ok(Step::Continue));
    }

    // Add/subtract (immediate).
    if (instr & 0x1F00_0000) == 0x1100_0000 {
        let sf = bit(instr, 31) != 0;
        let op = bit(instr, 30) != 0;
        let set_flags = bit(instr, 29) != 0;
        let shift = bit(instr, 22) != 0;
        let imm12 = bits(instr, 21, 10) as u64;
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let imm = if shift { imm12 << 12 } else { imm12 };
        let a = read_sp_or_zr(cpu, rn, sf);
        let (res, flags) = do_add(a, imm, op, set_flags, sf);
        if let Some(f) = flags {
            cpu.set_nzcv(f);
        }
        write_sp_or_zr(cpu, rd, res, sf, !set_flags);
        return Some(Ok(Step::Continue));
    }

    // Logical (immediate).
    if (instr & 0x1F80_0000) == 0x1200_0000 {
        let sf = bit(instr, 31) != 0;
        let opc = bits(instr, 30, 29);
        let n = bit(instr, 22);
        let immr = bits(instr, 21, 16);
        let imms = bits(instr, 15, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let wmask = match decode_bitmask_immediate(n, imms, immr, sf) {
            Some(m) => m,
            None => {
                return Some(Err(Fault::unsupported(
                    pc,
                    instr,
                    "invalid logical immediate bitmask encoding",
                )));
            }
        };
        let a = read_zr_w(cpu, rn, sf);
        let res = match opc {
            0 => a & wmask,
            1 => a | wmask,
            2 => a ^ wmask,
            3 => a & wmask,
            _ => unreachable!(),
        };
        let res = trunc_width(res, sf);
        if opc == 3 {
            let nflag = if sf {
                ((res >> 63) & 1) != 0
            } else {
                ((res >> 31) & 1) != 0
            };
            cpu.set_flags(nflag, res == 0, false, false);
            write_zr(cpu, rd, res, sf);
        } else {
            // AND/ORR/EOR immediate with rd == 31 writes SP, not XZR.
            if rd == 31 {
                cpu.set_sp(res);
            } else {
                write_zr(cpu, rd, res, sf);
            }
        }
        return Some(Ok(Step::Continue));
    }

    // Move wide (immediate): MOVN / MOVZ / MOVK.
    if (instr & 0x1F80_0000) == 0x1280_0000 {
        let sf = bit(instr, 31) != 0;
        let opc = bits(instr, 30, 29);
        let hw = bits(instr, 22, 21);
        let imm16 = bits(instr, 20, 5) as u64;
        let rd = bits(instr, 4, 0);
        if opc == 1 || (!sf && hw >= 2) {
            return Some(Err(Fault::unsupported(
                pc,
                instr,
                "unallocated move-wide immediate encoding",
            )));
        }
        let shift = hw * 16;
        let mask = width_mask(sf);
        let value = match opc {
            0 => (!(imm16 << shift)) & mask,             // MOVN
            2 => (imm16 << shift) & mask,                // MOVZ
            3 => {
                let old = read_zr_w(cpu, rd, sf);
                let clear = !(0xFFFFu64 << shift);
                ((old & clear) | ((imm16 & 0xFFFF) << shift)) & mask
            }
            _ => unreachable!(),
        };
        write_zr(cpu, rd, value, sf);
        return Some(Ok(Step::Continue));
    }

    // Bitfield: SBFM / BFM / UBFM.
    if (instr & 0x1F80_0000) == 0x1300_0000 {
        let sf = bit(instr, 31) != 0;
        let opc = bits(instr, 30, 29);
        let n = bit(instr, 22);
        let immr = bits(instr, 21, 16);
        let imms = bits(instr, 15, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let width = if sf { 64u32 } else { 32u32 };
        if opc == 3 || (sf && n != 1) || (!sf && n != 0) {
            return Some(Err(Fault::unsupported(
                pc,
                instr,
                "unallocated bitfield encoding (opc/N)",
            )));
        }
        if immr >= width || imms >= width {
            return Some(Err(Fault::unsupported(
                pc,
                instr,
                "bitfield immediate out of range for register width",
            )));
        }
        let mask = width_mask(sf);
        let src = read_zr_w(cpu, rn, sf) & mask;
        let (field_mask, moved, pos) = if imms >= immr {
            let w = imms - immr + 1;
            let m = low_mask(w);
            let moved = (src >> immr) & m;
            (m, moved, w - 1)
        } else {
            let w = imms + 1;
            let m = low_mask(w) << (width - immr);
            let moved = ((src & low_mask(w)) << (width - immr)) & mask;
            (m, moved, imms + width - immr)
        };
        let result = match opc {
            0 => {
                // SBFM
                let sign_bit = (src >> imms) & 1;
                let mut res = moved & mask;
                if sign_bit != 0 {
                    let upper = if pos + 1 >= width {
                        0
                    } else {
                        (!low_mask(pos + 1)) & mask
                    };
                    res |= upper;
                }
                res & mask
            }
            1 => {
                // BFM
                let dst = read_zr_w(cpu, rd, sf) & mask;
                ((dst & !field_mask) | (moved & field_mask)) & mask
            }
            2 => moved & mask, // UBFM
            _ => unreachable!(),
        };
        write_zr(cpu, rd, result, sf);
        return Some(Ok(Step::Continue));
    }

    // Extract: EXTR (including ROR immediate alias).
    if (instr & 0x7F80_0000) == 0x1380_0000 {
        let sf = bit(instr, 31) != 0;
        let n = bit(instr, 22);
        let o0 = bit(instr, 21);
        let rm = bits(instr, 20, 16);
        let imms = bits(instr, 15, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let width = if sf { 64u32 } else { 32u32 };
        if (sf && n != 1) || (!sf && n != 0) || o0 != 0 || imms >= width {
            return Some(Err(Fault::unsupported(
                pc,
                instr,
                "unallocated EXTR encoding",
            )));
        }
        let a = read_zr_w(cpu, rn, sf);
        let b = read_zr_w(cpu, rm, sf);
        // EXTR Rd, Rn, Rm, #lsb: concat = Rn:Rm (Rn high, Rm low), take bits [lsb + w - 1 : lsb].
        let result = if imms == 0 {
            b
        } else if sf {
            (b >> imms) | (a << (64 - imms))
        } else {
            let a = a as u32;
            let b = b as u32;
            ((b >> imms) | (a << (32 - imms))) as u64
        };
        write_zr(cpu, rd, result, sf);
        return Some(Ok(Step::Continue));
    }

    None
}

// ---------------------------------------------------------------------------
// Data processing - register
// ---------------------------------------------------------------------------

fn exec_dp_register(cpu: &mut Cpu, pc: u64, instr: u32) -> Option<Result<Step, Fault>> {
    // Logical (shifted register).
    if (instr & 0x1F00_0000) == 0x0A00_0000 {
        let sf = bit(instr, 31) != 0;
        let opc = bits(instr, 30, 29);
        let shift = bits(instr, 23, 22);
        let n = bit(instr, 21);
        let rm = bits(instr, 20, 16);
        let imm6 = bits(instr, 15, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let width = if sf { 64u32 } else { 32u32 };
        if imm6 >= width {
            return Some(Err(Fault::unsupported(
                pc,
                instr,
                "logical shifted-register shift amount out of range",
            )));
        }
        let a = read_zr_w(cpu, rn, sf);
        let braw = read_zr_w(cpu, rm, sf);
        let mut b = shift_value(braw, imm6, shift, sf);
        let mask = width_mask(sf);
        if n == 1 {
            b = (!b) & mask;
        }
        let res = match opc {
            0 => (a & b) & mask,
            1 => (a | b) & mask,
            2 => (a ^ b) & mask,
            3 => (a & b) & mask,
            _ => unreachable!(),
        };
        if opc == 3 {
            let nflag = if sf {
                ((res >> 63) & 1) != 0
            } else {
                ((res >> 31) & 1) != 0
            };
            cpu.set_flags(nflag, res == 0, false, false);
        }
        write_zr(cpu, rd, res, sf);
        return Some(Ok(Step::Continue));
    }

    // Add/subtract (shifted register).
    if (instr & 0x1F20_0000) == 0x0B00_0000 {
        let sf = bit(instr, 31) != 0;
        let op = bit(instr, 30) != 0;
        let set_flags = bit(instr, 29) != 0;
        let shift = bits(instr, 23, 22);
        let rm = bits(instr, 20, 16);
        let imm6 = bits(instr, 15, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let width = if sf { 64u32 } else { 32u32 };
        if shift == 3 || imm6 >= width {
            return Some(Err(Fault::unsupported(
                pc,
                instr,
                "add/sub shifted-register shift encoding invalid",
            )));
        }
        let a = read_zr_w(cpu, rn, sf);
        let braw = read_zr_w(cpu, rm, sf);
        let b = shift_value(braw, imm6, shift, sf);
        let (res, flags) = do_add(a, b, op, set_flags, sf);
        if let Some(f) = flags {
            cpu.set_nzcv(f);
        }
        write_zr(cpu, rd, res, sf);
        return Some(Ok(Step::Continue));
    }

    // Add/subtract (extended register).
    if (instr & 0x1F20_0000) == 0x0B20_0000 {
        let sf = bit(instr, 31) != 0;
        let op = bit(instr, 30) != 0;
        let set_flags = bit(instr, 29) != 0;
        let opt = bits(instr, 23, 22);
        let rm = bits(instr, 20, 16);
        let option = bits(instr, 15, 13);
        let imm3 = bits(instr, 12, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        if opt != 0 || imm3 > 4 {
            return Some(Err(Fault::unsupported(
                pc,
                instr,
                "add/sub extended-register immediate/option invalid",
            )));
        }
        let a = read_sp_or_zr(cpu, rn, sf);
        let raw = cpu.x(rm);
        let ext = extend_reg(raw, option);
        let b = trunc_width(ext.wrapping_shl(imm3), sf);
        let (res, flags) = do_add(a, b, op, set_flags, sf);
        if let Some(f) = flags {
            cpu.set_nzcv(f);
        }
        write_sp_or_zr(cpu, rd, res, sf, !set_flags);
        return Some(Ok(Step::Continue));
    }

    // Add/subtract (with carry): ADC/ADCS/SBC/SBCS.
    if (instr & 0x1FE0_0000) == 0x1A00_0000 {
        let sf = bit(instr, 31) != 0;
        let op = bit(instr, 30) != 0;
        let set_flags = bit(instr, 29) != 0;
        let rm = bits(instr, 20, 16);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let mask = width_mask(sf);
        let a = read_zr_w(cpu, rn, sf) & mask;
        let b = read_zr_w(cpu, rm, sf) & mask;
        let carry = cpu.flag_c();
        let (res, flags) = if op {
            add_with_carry(a, (!b) & mask, carry, sf)
        } else {
            add_with_carry(a, b, carry, sf)
        };
        if set_flags {
            cpu.set_nzcv(flags);
        }
        write_zr(cpu, rd, res, sf);
        return Some(Ok(Step::Continue));
    }

    // Conditional compare (immediate): CCMP / CCMN with a 5-bit immediate.
    if (instr & 0x1FE0_0C10) == 0x1A40_0800 {
        let sf = bit(instr, 31) != 0;
        let op = bit(instr, 30);
        let imm = bits(instr, 20, 16) as u64;
        let cond = bits(instr, 15, 12) as u8;
        let rn = bits(instr, 9, 5);
        let nzcv_imm = bits(instr, 3, 0);
        if cpu.condition_holds(cond) {
            let a = read_zr_w(cpu, rn, sf);
            let b = imm & width_mask(sf);
            let mask = width_mask(sf);
            let (_, flags) = if op == 0 {
                add_with_carry(a, b, false, sf)
            } else {
                add_with_carry(a, (!b) & mask, true, sf)
            };
            cpu.set_nzcv(flags);
        } else {
            cpu.set_nzcv(nzcv_imm << 28);
        }
        return Some(Ok(Step::Continue));
    }

    // Conditional compare (register): CCMP / CCMN.
    if (instr & 0x1FE0_0C10) == 0x1A40_0000 {
        let sf = bit(instr, 31) != 0;
        let op = bit(instr, 30);
        let rm = bits(instr, 20, 16);
        let cond = bits(instr, 15, 12) as u8;
        let rn = bits(instr, 9, 5);
        let nzcv_imm = bits(instr, 3, 0);
        if cpu.condition_holds(cond) {
            let a = read_zr_w(cpu, rn, sf);
            let b = read_zr_w(cpu, rm, sf);
            let mask = width_mask(sf);
            let (_, flags) = if op == 0 {
                add_with_carry(a, b, false, sf)
            } else {
                add_with_carry(a, (!b) & mask, true, sf)
            };
            cpu.set_nzcv(flags);
        } else {
            cpu.set_nzcv(nzcv_imm << 28);
        }
        return Some(Ok(Step::Continue));
    }

    // Conditional select: CSEL / CSINC / CSINV / CSNEG.
    if (instr & 0x1FE0_0800) == 0x1A80_0000 {
        let sf = bit(instr, 31) != 0;
        let op = bit(instr, 30);
        let rm = bits(instr, 20, 16);
        let cond = bits(instr, 15, 12) as u8;
        let op2 = bit(instr, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let mask = width_mask(sf);
        let res = if cpu.condition_holds(cond) {
            read_zr_w(cpu, rn, sf) & mask
        } else {
            let mut v = read_zr_w(cpu, rm, sf) & mask;
            if op == 1 {
                v = (!v) & mask;
            }
            if op2 == 1 {
                v = v.wrapping_add(1) & mask;
            }
            v
        };
        write_zr(cpu, rd, res, sf);
        return Some(Ok(Step::Continue));
    }

    // Data-processing (2 source): divides and variable shifts.
    if (instr & 0x7FE0_0000) == 0x1AC0_0000 {
        let sf = bit(instr, 31) != 0;
        let rm = bits(instr, 20, 16);
        let opcode = bits(instr, 15, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let a = read_zr_w(cpu, rn, sf);
        let b = read_zr_w(cpu, rm, sf);
        let width = if sf { 64u32 } else { 32u32 };
        let res = match opcode {
            2 => {
                // UDIV
                if b == 0 {
                    0
                } else if sf {
                    a / b
                } else {
                    ((a as u32) / (b as u32)) as u64
                }
            }
            3 => {
                // SDIV
                if b == 0 {
                    0
                } else if sf {
                    let ai = a as i64;
                    let bi = b as i64;
                    if ai == i64::MIN && bi == -1 {
                        i64::MIN as u64
                    } else {
                        (ai / bi) as u64
                    }
                } else {
                    let ai = a as u32 as i32;
                    let bi = b as u32 as i32;
                    if ai == i32::MIN && bi == -1 {
                        (i32::MIN as u32) as u64
                    } else {
                        ((ai / bi) as u32) as u64
                    }
                }
            }
            8 => {
                // LSLV
                let sh = (b as u32) & (width - 1);
                shift_value(a, sh, 0, sf)
            }
            9 => {
                // LSRV
                let sh = (b as u32) & (width - 1);
                shift_value(a, sh, 1, sf)
            }
            10 => {
                // ASRV
                let sh = (b as u32) & (width - 1);
                shift_value(a, sh, 2, sf)
            }
            11 => {
                // RORV
                let sh = (b as u32) & (width - 1);
                shift_value(a, sh, 3, sf)
            }
            _ => {
                return Some(Err(Fault::unsupported(
                    pc,
                    instr,
                    format!("unsupported data-processing 2-source opcode {opcode:#x}"),
                )));
            }
        };
        write_zr(cpu, rd, res, sf);
        return Some(Ok(Step::Continue));
    }

    // Data-processing (1 source): RBIT/REV/CLZ/CLS.
    if (instr & 0x7FFF_0000) == 0x5AC0_0000 {
        let sf = bit(instr, 31) != 0;
        let opcode = bits(instr, 15, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let src = read_zr_w(cpu, rn, sf);
        let mask = width_mask(sf);
        let res = match opcode {
            0 => {
                // RBIT
                if sf {
                    src.reverse_bits()
                } else {
                    (src as u32).reverse_bits() as u64
                }
            }
            1 => {
                // REV16
                if sf {
                    ((src & 0x00FF_00FF_00FF_00FF) << 8)
                        | ((src & 0xFF00_FF00_FF00_FF00) >> 8)
                } else {
                    let x = src as u32;
                    (((x & 0x00FF_00FF) << 8) | ((x & 0xFF00_FF00) >> 8)) as u64
                }
            }
            2 => {
                // REV32 (64-bit) / REV (32-bit)
                if sf {
                    let lo = (src as u32).swap_bytes() as u64;
                    let hi = ((src >> 32) as u32).swap_bytes() as u64;
                    (hi << 32) | lo
                } else {
                    (src as u32).swap_bytes() as u64
                }
            }
            3 => {
                // REV (64-bit)
                if sf {
                    src.swap_bytes()
                } else {
                    (src as u32).swap_bytes() as u64
                }
            }
            4 => {
                // CLZ
                if sf {
                    src.leading_zeros() as u64
                } else {
                    (src as u32).leading_zeros() as u64
                }
            }
            5 => {
                // CLS
                let width = if sf { 64u32 } else { 32u32 };
                let sign = ((src >> (width - 1)) & 1) != 0;
                let masked = if sign {
                    (!src) & mask
                } else {
                    src & mask
                };
                let lz = if sf {
                    masked.leading_zeros()
                } else {
                    (masked as u32).leading_zeros()
                };
                (lz - 1) as u64
            }
            _ => {
                return Some(Err(Fault::unsupported(
                    pc,
                    instr,
                    format!("unsupported data-processing 1-source opcode {opcode:#x}"),
                )));
            }
        };
        write_zr(cpu, rd, res, sf);
        return Some(Ok(Step::Continue));
    }

    // Data-processing (3 source): MADD/MSUB/SMADDL/UMADDL/SMULH/UMULH.
    if (instr & 0x7F00_0000) == 0x1B00_0000 {
        let sf = bit(instr, 31) != 0;
        let op31 = bits(instr, 23, 21);
        let rm = bits(instr, 20, 16);
        let o0 = bit(instr, 15);
        let ra = bits(instr, 14, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let a = read_zr_w(cpu, rn, sf);
        let b = read_zr_w(cpu, rm, sf);
        let acc = read_zr_w(cpu, ra, sf);
        let res = match op31 {
            0 => {
                let mask = width_mask(sf);
                let prod = a.wrapping_mul(b) & mask;
                if o0 == 0 {
                    acc.wrapping_add(prod) & mask
                } else {
                    acc.wrapping_sub(prod) & mask
                }
            }
            1 => {
                // SMADDL / SMSUBL
                if !sf {
                    return Some(Err(Fault::unsupported(
                        pc,
                        instr,
                        "SMADDL/SMSUBL requires 64-bit form",
                    )));
                }
                let ai = (a as u32 as i32) as i64;
                let bi = (b as u32 as i32) as i64;
                let prod = ai.wrapping_mul(bi);
                let acc = read_zr_w(cpu, ra, true) as i64;
                if o0 == 0 {
                    acc.wrapping_add(prod) as u64
                } else {
                    acc.wrapping_sub(prod) as u64
                }
            }
            2 => {
                // SMULH
                if !sf || o0 != 0 {
                    return Some(Err(Fault::unsupported(
                        pc,
                        instr,
                        "invalid SMULH encoding",
                    )));
                }
                let prod = (a as i64 as i128).wrapping_mul(b as i64 as i128);
                (prod >> 64) as u64
            }
            5 => {
                // UMADDL / UMSUBL
                if !sf {
                    return Some(Err(Fault::unsupported(
                        pc,
                        instr,
                        "UMADDL/UMSUBL requires 64-bit form",
                    )));
                }
                let prod = (a & 0xFFFF_FFFF).wrapping_mul(b & 0xFFFF_FFFF);
                let acc = read_zr_w(cpu, ra, true);
                if o0 == 0 {
                    acc.wrapping_add(prod)
                } else {
                    acc.wrapping_sub(prod)
                }
            }
            6 => {
                // UMULH
                if !sf || o0 != 0 {
                    return Some(Err(Fault::unsupported(
                        pc,
                        instr,
                        "invalid UMULH encoding",
                    )));
                }
                let prod = (a as u128).wrapping_mul(b as u128);
                (prod >> 64) as u64
            }
            _ => {
                return Some(Err(Fault::unsupported(
                    pc,
                    instr,
                    format!("unsupported three-source opcode {op31:#x}"),
                )));
            }
        };
        write_zr(cpu, rd, res, sf);
        return Some(Ok(Step::Continue));
    }

    None
}

// ---------------------------------------------------------------------------
// Branches, exceptions and system instructions
// ---------------------------------------------------------------------------

fn exec_branch_system<H: Hooks + ?Sized>(
    cpu: &mut Cpu,
    _memory: &mut GuestMemory,
    hooks: &mut H,
    pc: u64,
    instr: u32,
) -> Option<Result<Step, Fault>> {
    // B.cond
    if (instr & 0xFF00_0010) == 0x5400_0000 {
        let imm19 = sign_extend(bits(instr, 23, 5) as u64, 19) << 2;
        let cond = bits(instr, 3, 0) as u8;
        if cpu.condition_holds(cond) {
            let target = (pc as i64).wrapping_add(imm19) as u64;
            match check_branch_target(pc, instr, target) {
                Ok(t) => cpu.pc = t,
                Err(e) => return Some(Err(e)),
            }
        }
        return Some(Ok(Step::Continue));
    }

    // B / BL
    if (instr & 0x7C00_0000) == 0x1400_0000 {
        let is_link = bit(instr, 31) != 0;
        let imm26 = sign_extend(bits(instr, 25, 0) as u64, 26) << 2;
        let target = (pc as i64).wrapping_add(imm26) as u64;
        match check_branch_target(pc, instr, target) {
            Ok(t) => {
                if is_link {
                    cpu.set_x(30, pc.wrapping_add(4));
                }
                cpu.pc = t;
            }
            Err(e) => return Some(Err(e)),
        }
        return Some(Ok(Step::Continue));
    }

    // CBZ / CBNZ
    if (instr & 0x7E00_0000) == 0x3400_0000 {
        let sf = bit(instr, 31) != 0;
        let is_nz = bit(instr, 24) != 0;
        let imm19 = sign_extend(bits(instr, 23, 5) as u64, 19) << 2;
        let rt = bits(instr, 4, 0);
        let val = read_zr_w(cpu, rt, sf);
        let taken = if is_nz { val != 0 } else { val == 0 };
        if taken {
            let target = (pc as i64).wrapping_add(imm19) as u64;
            match check_branch_target(pc, instr, target) {
                Ok(t) => cpu.pc = t,
                Err(e) => return Some(Err(e)),
            }
        }
        return Some(Ok(Step::Continue));
    }

    // TBZ / TBNZ
    if (instr & 0x7E00_0000) == 0x3600_0000 {
        let b5 = bit(instr, 31);
        let is_nz = bit(instr, 24) != 0;
        let b40 = bits(instr, 23, 19);
        let bitpos = (b5 << 5) | b40;
        let imm14 = sign_extend(bits(instr, 18, 5) as u64, 14) << 2;
        let rt = bits(instr, 4, 0);
        let val = cpu.x(rt);
        let bit_set = ((val >> bitpos) & 1) != 0;
        let taken = if is_nz { bit_set } else { !bit_set };
        if taken {
            let target = (pc as i64).wrapping_add(imm14) as u64;
            match check_branch_target(pc, instr, target) {
                Ok(t) => cpu.pc = t,
                Err(e) => return Some(Err(e)),
            }
        }
        return Some(Ok(Step::Continue));
    }

    // BR / BLR / RET
    let branch_key = instr & 0xFFFF_FC1F;
    if branch_key == 0xD61F_0000 || branch_key == 0xD63F_0000 || branch_key == 0xD65F_0000 {
        let rn = bits(instr, 9, 5);
        let target = cpu.x(rn);
        return Some(match check_branch_target(pc, instr, target) {
            Ok(t) => {
                if branch_key == 0xD63F_0000 {
                    cpu.set_x(30, pc.wrapping_add(4));
                    cpu.pc = t;
                    Ok(Step::Continue)
                } else if branch_key == 0xD65F_0000 {
                    cpu.pc = t;
                    Ok(Step::Return)
                } else {
                    cpu.pc = t;
                    Ok(Step::Continue)
                }
            }
            Err(e) => Err(e),
        });
    }

    // SVC #imm16
    if (instr & 0xFFE0_001F) == 0xD400_0001 {
        let number = cpu.x(8);
        let args = cpu.syscall_args();
        hooks.on_svc(cpu, number, args);
        return Some(Ok(Step::Syscall { number, args }));
    }

    // Other exception generation instructions (BRK, HLT, HVC, SMC).
    if (instr & 0xFF00_0000) == 0xD400_0000 {
        let opc = bits(instr, 23, 21);
        let ll = bits(instr, 1, 0);
        let imm16 = bits(instr, 20, 5);
        if opc == 0 && ll == 0 {
            // HVC / SMC etc. are not useful in user mode.
            return Some(Err(Fault::unsupported(
                pc,
                instr,
                format!("unsupported exception instruction (opc={opc}, LL={ll}, imm={imm16})"),
            )));
        }
        if opc == 1 || (opc == 0 && ll == 0) {
            return Some(Err(Fault::other(
                pc,
                instr,
                format!("BRK/HLT #0x{imm16:x}"),
            )));
        }
        if opc == 2 && ll == 0 {
            return Some(Err(Fault::other(
                pc,
                instr,
                format!("HLT #0x{imm16:x}"),
            )));
        }
        return Some(Err(Fault::unsupported(
            pc,
            instr,
            "unsupported exception generating instruction",
        )));
    }

    // HINT / NOP / YIELD / WFE / WFI / SEV / barriers.
    if (instr & 0xFFFF_F01F) == 0xD503_201F {
        // All HINT encodings are no-ops in this interpreter.
        return Some(Ok(Step::Continue));
    }
    if (instr & 0xFFFF_F01F) == 0xD503_301F {
        // DMB / DSB / ISB barriers are no-ops for single-threaded emulation.
        return Some(Ok(Step::Continue));
    }

    // MRS / MSR (register) for selected EL0 system registers.
    if (instr & 0xFFC0_0000) == 0xD500_0000 {
        let key = instr & 0xFFFF_FFE0; // clear Rt
        let is_read = bit(instr, 21) != 0;
        let rt = bits(instr, 4, 0);
        match key {
            0xD53B_D040 | 0xD51B_D040 => {
                // TPIDR_EL0
                if is_read {
                    cpu.set_x(rt, cpu.tpidr_el0);
                } else {
                    cpu.tpidr_el0 = cpu.x(rt);
                }
                return Some(Ok(Step::Continue));
            }
            0xD53B_D060 | 0xD51B_D060 => {
                // TPIDRRO_EL0 (we allow writes in emulation for testability)
                if is_read {
                    cpu.set_x(rt, cpu.tpidrro_el0);
                } else {
                    cpu.tpidrro_el0 = cpu.x(rt);
                }
                return Some(Ok(Step::Continue));
            }
            0xD53B_4200 | 0xD51B_4200 => {
                // NZCV
                if is_read {
                    cpu.set_x(rt, (cpu.nzcv & 0xF000_0000) as u64);
                } else {
                    cpu.set_nzcv(cpu.x(rt) as u32);
                }
                return Some(Ok(Step::Continue));
            }
            0xD53B_4400 | 0xD51B_4400 => {
                // FPCR
                if is_read {
                    cpu.set_x(rt, cpu.fpcr as u64);
                } else {
                    cpu.fpcr = cpu.x(rt) as u32;
                }
                return Some(Ok(Step::Continue));
            }
            0xD53B_E040 => {
                // CNTVCT_EL0: nanosecond monotonic counter (CNTFRQ_EL0 = 1 GHz).
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                cpu.set_x(rt, now);
                return Some(Ok(Step::Continue));
            }
            0xD53B_E000 => {
                // CNTFRQ_EL0
                cpu.set_x(rt, 1_000_000_000);
                return Some(Ok(Step::Continue));
            }
            0xD53B_4420 | 0xD51B_4420 => {
                // FPSR
                if is_read {
                    cpu.set_x(rt, cpu.fpsr as u64);
                } else {
                    cpu.fpsr = cpu.x(rt) as u32;
                }
                return Some(Ok(Step::Continue));
            }
            _ => {
                return Some(Err(Fault::unsupported(
                    pc,
                    instr,
                    format!("unsupported system register access (key=0x{key:08x})"),
                )));
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Loads and stores
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum LsKind {
    GpStore { bytes: usize, log2: u32 },
    GpLoad { bytes: usize, log2: u32, write_w: bool },
    GpLoadSign64 { bytes: usize, log2: u32 },
    GpLoadSign32 { bytes: usize, log2: u32 },
    Prefetch,
    FpStore { bytes: usize, log2: u32 },
    FpLoad { bytes: usize, log2: u32 },
}

impl LsKind {
    fn log2(self) -> u32 {
        match self {
            LsKind::GpStore { log2, .. }
            | LsKind::GpLoad { log2, .. }
            | LsKind::GpLoadSign64 { log2, .. }
            | LsKind::GpLoadSign32 { log2, .. }
            | LsKind::FpStore { log2, .. }
            | LsKind::FpLoad { log2, .. } => log2,
            LsKind::Prefetch => 3,
        }
    }
}

fn decode_ls_kind(v: bool, size: u32, opc: u32) -> Option<LsKind> {
    if !v {
        match (size, opc) {
            (0..=2, 0) => Some(LsKind::GpStore {
                bytes: 1usize << size,
                log2: size,
            }),
            (0..=2, 1) => Some(LsKind::GpLoad {
                bytes: 1usize << size,
                log2: size,
                write_w: true,
            }),
            (0..=2, 2) => Some(LsKind::GpLoadSign64 {
                bytes: 1usize << size,
                log2: size,
            }),
            (0..=1, 3) => Some(LsKind::GpLoadSign32 {
                bytes: 1usize << size,
                log2: size,
            }),
            (3, 0) => Some(LsKind::GpStore { bytes: 8, log2: 3 }),
            (3, 1) => Some(LsKind::GpLoad {
                bytes: 8,
                log2: 3,
                write_w: false,
            }),
            (3, 2) => Some(LsKind::Prefetch),
            _ => None,
        }
    } else {
        match (size, opc) {
            (0, 0) => Some(LsKind::FpStore { bytes: 1, log2: 0 }),
            (0, 1) => Some(LsKind::FpLoad { bytes: 1, log2: 0 }),
            (0, 2) => Some(LsKind::FpStore { bytes: 16, log2: 4 }),
            (0, 3) => Some(LsKind::FpLoad { bytes: 16, log2: 4 }),
            (1, 0) => Some(LsKind::FpStore { bytes: 2, log2: 1 }),
            (1, 1) => Some(LsKind::FpLoad { bytes: 2, log2: 1 }),
            (2, 0) => Some(LsKind::FpStore { bytes: 4, log2: 2 }),
            (2, 1) => Some(LsKind::FpLoad { bytes: 4, log2: 2 }),
            (3, 0) => Some(LsKind::FpStore { bytes: 8, log2: 3 }),
            (3, 1) => Some(LsKind::FpLoad { bytes: 8, log2: 3 }),
            _ => None,
        }
    }
}

fn do_ls_access(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
    kind: LsKind,
    addr: u64,
    rt: u32,
) -> Result<(), Fault> {
    match kind {
        LsKind::GpStore { bytes, .. } => {
            let val = cpu.x(rt);
            mem_write_le(mem, pc, instr, addr, bytes, val)
        }
        LsKind::GpLoad { bytes, write_w, .. } => {
            let val = mem_read_le(mem, pc, instr, addr, bytes)?;
            if write_w {
                write_zr(cpu, rt, val, false);
            } else {
                write_zr(cpu, rt, val, true);
            }
            Ok(())
        }
        LsKind::GpLoadSign64 { bytes, .. } => {
            let raw = mem_read_le(mem, pc, instr, addr, bytes)?;
            let val = sign_extend_bits(raw, (bytes * 8) as u32);
            write_zr(cpu, rt, val, true);
            Ok(())
        }
        LsKind::GpLoadSign32 { bytes, .. } => {
            let raw = mem_read_le(mem, pc, instr, addr, bytes)?;
            let val = sign_extend_bits(raw, (bytes * 8) as u32) as u32;
            write_zr(cpu, rt, val as u64, false);
            Ok(())
        }
        LsKind::Prefetch => Ok(()),
        LsKind::FpStore { bytes, .. } => {
            let val = cpu.get_v_q(rt);
            if bytes == 16 {
                mem_write_u128(mem, pc, instr, addr, val)
            } else {
                mem_write_le(mem, pc, instr, addr, bytes, val as u64)
            }
        }
        LsKind::FpLoad { bytes, .. } => {
            if bytes == 16 {
                let val = mem_read_u128(mem, pc, instr, addr)?;
                cpu.set_v_q(rt, val);
            } else {
                let val = mem_read_le(mem, pc, instr, addr, bytes)?;
                cpu.set_v_q(rt, val as u128);
            }
            Ok(())
        }
    }
}

fn exec_pair_load_store(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let opc = bits(instr, 31, 30);
    let v = bit(instr, 26) != 0;
    let mode = bits(instr, 25, 23);
    let load = bit(instr, 22) != 0;
    let imm7 = bits(instr, 21, 15);
    let rt2 = bits(instr, 14, 10);
    let rn = bits(instr, 9, 5);
    let rt = bits(instr, 4, 0);
    if mode > 3 {
        return Err(Fault::unsupported(pc, instr, "unallocated load/store pair mode"));
    }
    let (width, signed_sw): (usize, bool) = if v {
        match opc {
            0 => (4, false),
            1 => (8, false),
            2 => (16, false),
            _ => {
                return Err(Fault::unsupported(
                    pc,
                    instr,
                    "unallocated SIMD load/store pair opc",
                ));
            }
        }
    } else {
        match opc {
            0 => (4, false),
            1 => {
                if !load {
                    return Err(Fault::unsupported(
                        pc,
                        instr,
                        "STPSW/opc=01 store pair is unallocated",
                    ));
                }
                (4, true)
            }
            2 => (8, false),
            _ => {
                return Err(Fault::unsupported(
                    pc,
                    instr,
                    "unallocated GP load/store pair opc",
                ));
            }
        }
    };
    let log2 = width.trailing_zeros();
    let offset = sign_extend(imm7 as u64, 7) << log2;
    let base = cpu.x_sp(rn);
    let addr = match mode {
        1 => base,
        0 | 2 | 3 => base.wrapping_add(offset as u64),
        _ => unreachable!(),
    };
    let addr2 = addr.wrapping_add(width as u64);

    if load {
        if v {
            if width == 16 {
                let v1 = mem_read_u128(mem, pc, instr, addr)?;
                let v2 = mem_read_u128(mem, pc, instr, addr2)?;
                cpu.set_v_q(rt, v1);
                cpu.set_v_q(rt2, v2);
            } else {
                let v1 = mem_read_le(mem, pc, instr, addr, width)?;
                let v2 = mem_read_le(mem, pc, instr, addr2, width)?;
                cpu.set_v_q(rt, v1 as u128);
                cpu.set_v_q(rt2, v2 as u128);
            }
        } else if signed_sw {
            let r1 = mem_read_le(mem, pc, instr, addr, 4)?;
            let r2 = mem_read_le(mem, pc, instr, addr2, 4)?;
            let v1 = sign_extend_bits(r1, 32);
            let v2 = sign_extend_bits(r2, 32);
            write_zr(cpu, rt, v1, true);
            write_zr(cpu, rt2, v2, true);
        } else if width == 4 {
            let v1 = mem_read_le(mem, pc, instr, addr, 4)?;
            let v2 = mem_read_le(mem, pc, instr, addr2, 4)?;
            write_zr(cpu, rt, v1, false);
            write_zr(cpu, rt2, v2, false);
        } else {
            let v1 = mem_read_le(mem, pc, instr, addr, 8)?;
            let v2 = mem_read_le(mem, pc, instr, addr2, 8)?;
            write_zr(cpu, rt, v1, true);
            write_zr(cpu, rt2, v2, true);
        }
    } else if v {
        if width == 16 {
            let v1 = cpu.get_v_q(rt);
            let v2 = cpu.get_v_q(rt2);
            mem_write_u128(mem, pc, instr, addr, v1)?;
            mem_write_u128(mem, pc, instr, addr2, v2)?;
        } else {
            let v1 = cpu.get_v_q(rt) as u64;
            let v2 = cpu.get_v_q(rt2) as u64;
            mem_write_le(mem, pc, instr, addr, width, v1)?;
            mem_write_le(mem, pc, instr, addr2, width, v2)?;
        }
    } else {
        let v1 = cpu.x(rt);
        let v2 = cpu.x(rt2);
        mem_write_le(mem, pc, instr, addr, width, v1)?;
        mem_write_le(mem, pc, instr, addr2, width, v2)?;
    }

    if mode == 1 || mode == 3 {
        cpu.set_x_sp(rn, base.wrapping_add(offset as u64));
    }
    Ok(Step::Continue)
}

fn exec_literal_load(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let opc = bits(instr, 31, 30);
    let v = bit(instr, 26) != 0;
    let imm19 = bits(instr, 23, 5);
    let rt = bits(instr, 4, 0);
    let addr = pc.wrapping_add((sign_extend(imm19 as u64, 19) << 2) as u64);
    if v {
        match opc {
            0 => {
                let f = cpu.fpcr;
                let _ = f;
                let val = mem_read_le(mem, pc, instr, addr, 4)?;
                cpu.set_v_q(rt, val as u128);
            }
            1 => {
                let val = mem_read_le(mem, pc, instr, addr, 8)?;
                cpu.set_v_q(rt, val as u128);
            }
            2 => {
                let val = mem_read_u128(mem, pc, instr, addr)?;
                cpu.set_v_q(rt, val);
            }
            _ => {
                return Err(Fault::unsupported(
                    pc,
                    instr,
                    "unallocated SIMD literal load opc",
                ));
            }
        }
    } else {
        match opc {
            0 => {
                let val = mem_read_le(mem, pc, instr, addr, 4)?;
                write_zr(cpu, rt, val, false);
            }
            1 => {
                let val = mem_read_le(mem, pc, instr, addr, 8)?;
                write_zr(cpu, rt, val, true);
            }
            2 => {
                let val = mem_read_le(mem, pc, instr, addr, 4)?;
                let v = sign_extend_bits(val, 32);
                write_zr(cpu, rt, v, true);
            }
            _ => {
                return Err(Fault::unsupported(pc, instr, "unallocated literal load opc"));
            }
        }
    }
    Ok(Step::Continue)
}

fn exec_exclusive_ordered(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let size = bits(instr, 31, 30);
    let o2 = bit(instr, 23);
    let load = bit(instr, 22) != 0;
    let o1 = bit(instr, 21);
    let rs = bits(instr, 20, 16);
    let o0 = bit(instr, 15);
    let rt2 = bits(instr, 14, 10);
    let rn = bits(instr, 9, 5);
    let rt = bits(instr, 4, 0);
    let bytes = 1usize << size;

    if o2 == 0 && o1 == 0 {
        if load && rs == 31 && rt2 == 31 {
            // LDXR / LDAXR
            let addr = cpu.x_sp(rn);
            let val = mem_read_le(mem, pc, instr, addr, bytes)?;
            write_zr(cpu, rt, val, size == 3);
            Ok(Step::Continue)
        } else if !load && rt2 == 31 {
            // STXR / STLXR: single-thread emulation always reports success.
            let addr = cpu.x_sp(rn);
            let val = cpu.x(rt);
            mem_write_le(mem, pc, instr, addr, bytes, val)?;
            write_zr(cpu, rs, 0, false);
            Ok(Step::Continue)
        } else {
            Err(Fault::unsupported(
                pc,
                instr,
                "exclusive pair or invalid exclusive encoding is unsupported",
            ))
        }
    } else if o2 == 1 && o1 == 0 && o0 == 1 && rs == 31 && rt2 == 31 {
        // LDAR / STLR
        let addr = cpu.x_sp(rn);
        if load {
            let val = mem_read_le(mem, pc, instr, addr, bytes)?;
            write_zr(cpu, rt, val, size == 3);
        } else {
            let val = cpu.x(rt);
            mem_write_le(mem, pc, instr, addr, bytes, val)?;
        }
        Ok(Step::Continue)
    } else {
        Err(Fault::unsupported(
            pc,
            instr,
            "unsupported load/store exclusive or ordered encoding",
        ))
    }
}

fn exec_register_load_store(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let size = bits(instr, 31, 30);
    let v = bit(instr, 26) != 0;
    let opc = bits(instr, 23, 22);
    let rn = bits(instr, 9, 5);
    let rt = bits(instr, 4, 0);
    let kind = match decode_ls_kind(v, size, opc) {
        Some(k) => k,
        None => {
            return Err(Fault::unsupported(
                pc,
                instr,
                format!("unsupported load/store kind V={v} size={size} opc={opc}"),
            ));
        }
    };
    let log2 = kind.log2();
    let base = cpu.x_sp(rn);

    if (instr & 0x3B00_0000) == 0x3900_0000 {
        // Unsigned immediate offset.
        let imm12 = bits(instr, 21, 10) as u64;
        let addr = base.wrapping_add(imm12 << log2);
        do_ls_access(cpu, mem, pc, instr, kind, addr, rt)?;
        return Ok(Step::Continue);
    }

    // Unscaled / pre-index / post-index / register offset.
    let mut writeback: Option<u64> = None;
    let addr = if bit(instr, 21) != 0 {
        // Register offset.
        if bits(instr, 11, 10) != 2 {
            return Err(Fault::unsupported(
                pc,
                instr,
                "unallocated load/store register-offset encoding",
            ));
        }
        let rm = bits(instr, 20, 16);
        let option = bits(instr, 15, 13);
        let s = bit(instr, 12) != 0;
        let off = extend_reg(cpu.x(rm), option);
        let shift = if s { log2 } else { 0 };
        base.wrapping_add(off.wrapping_shl(shift))
    } else {
        let imm9 = bits(instr, 20, 12);
        let offset = sign_extend(imm9 as u64, 9);
        match bits(instr, 11, 10) {
            0 | 2 => {
                // LDUR/STUR (and unprivileged LDTR/STTR treated as unscaled).
                base.wrapping_add(offset as u64)
            }
            1 => {
                // Post-index.
                writeback = Some(base.wrapping_add(offset as u64));
                base
            }
            3 => {
                // Pre-index.
                let a = base.wrapping_add(offset as u64);
                writeback = Some(a);
                a
            }
            _ => unreachable!(),
        }
    };

    do_ls_access(cpu, mem, pc, instr, kind, addr, rt)?;
    if let Some(new_base) = writeback {
        cpu.set_x_sp(rn, new_base);
    }
    Ok(Step::Continue)
}

fn exec_load_store(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
) -> Option<Result<Step, Fault>> {
    // Load/store pair (bit25 == 0 distinguishes it from SIMD 01110 patterns).
    if (instr & 0x3A00_0000) == 0x2800_0000 {
        return Some(exec_pair_load_store(cpu, mem, pc, instr));
    }
    // Load literal.
    if (instr & 0x3B00_0000) == 0x1800_0000 {
        return Some(exec_literal_load(cpu, mem, pc, instr));
    }
    // Load/store exclusive / ordered.
    if (instr & 0x3F00_0000) == 0x0800_0000 {
        return Some(exec_exclusive_ordered(cpu, mem, pc, instr));
    }
    // Load/store register (unsigned offset, unscaled, pre/post, register).
    if (instr & 0x3800_0000) == 0x3800_0000 {
        let masked = instr & 0x3B00_0000;
        if masked == 0x3900_0000 || masked == 0x3800_0000 {
            return Some(exec_register_load_store(cpu, mem, pc, instr));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Floating point and SIMD
// ---------------------------------------------------------------------------

fn round_ties_away_f64(x: f64) -> f64 {
    if x.is_nan() || x.is_infinite() {
        x
    } else if x >= 0.0 {
        (x + 0.5).floor()
    } else {
        (x - 0.5).ceil()
    }
}

fn fp_expand_imm8(imm8: u8, is64: bool) -> u64 {
    let a = ((imm8 >> 7) & 1) as u64;
    let b = ((imm8 >> 6) & 1) as u64;
    let cd = ((imm8 >> 4) & 3) as u64;
    let nibble = (imm8 & 0xF) as u64;
    if is64 {
        let exp = ((!b & 1) << 10) | (if b != 0 { 0xFFu64 << 2 } else { 0 }) | cd;
        (a << 63) | (exp << 52) | (nibble << 48)
    } else {
        let exp = ((!b & 1) << 7) | (if b != 0 { 0x1Fu64 << 2 } else { 0 }) | cd;
        (a << 31) | (exp << 23) | (nibble << 19)
    }
}

fn fp_scalar_f64(cpu: &Cpu, reg: u32, is64: bool) -> f64 {
    if is64 {
        cpu.get_v_d_f64(reg)
    } else {
        cpu.get_v_s_f32(reg) as f64
    }
}

fn fp_write_scalar_f64(cpu: &mut Cpu, reg: u32, is64: bool, value: f64) {
    if is64 {
        cpu.set_v_d_f64(reg, value);
    } else {
        cpu.set_v_s_f32(reg, value as f32);
    }
}

fn exec_fp_scalar(
    cpu: &mut Cpu,
    _mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
) -> Option<Result<Step, Fault>> {
    // Floating-point <-> fixed-point conversions (scalar, GPR source/dest):
    // sf/type select W<->S (00) or X<->D (11); fbits = 64 - scale.
    if (instr & 0x7F20_0000) == 0x1E00_0000 {
        let sf = bit(instr, 31) != 0;
        let is64 = bit(instr, 22) != 0;
        if sf != is64 {
            return Some(Err(Fault::unsupported(pc, instr, "unallocated fixed-point conversion encoding")));
        }
        let rmode = bits(instr, 20, 19);
        let opcode = bits(instr, 18, 16);
        let scale = bits(instr, 15, 10) as i32;
        let fbits = 64 - scale;
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let factor = (2f64).powi(fbits);
        let res: Result<(), Fault> = match (rmode, opcode, is64) {
            (0, 2, false) => {
                let v = (cpu.x(rn) as u32 as i32) as f64 / factor;
                cpu.set_v_s_f32(rd, v as f32);
                Ok(())
            }
            (0, 2, true) => {
                let v = (cpu.x(rn) as i64) as f64 / factor;
                cpu.set_v_d_f64(rd, v);
                Ok(())
            }
            (0, 3, false) => {
                let v = (cpu.x(rn) as u32) as f64 / factor;
                cpu.set_v_s_f32(rd, v as f32);
                Ok(())
            }
            (0, 3, true) => {
                let v = (cpu.x(rn)) as f64 / factor;
                cpu.set_v_d_f64(rd, v);
                Ok(())
            }
            (3, 0, false) => {
                let v = cpu.get_v_s_f32(rn) as f64 * factor;
                cpu.set_x(rd, (v as i32) as u32 as u64);
                Ok(())
            }
            (3, 0, true) => {
                let v = cpu.get_v_d_f64(rn) * factor;
                cpu.set_x(rd, (v as i64) as u64);
                Ok(())
            }
            (3, 1, false) => {
                let v = cpu.get_v_s_f32(rn) as f64 * factor;
                cpu.set_x(rd, (v as u32) as u64);
                Ok(())
            }
            (3, 1, true) => {
                let v = cpu.get_v_d_f64(rn) * factor;
                cpu.set_x(rd, v as u64);
                Ok(())
            }
            _ => Err(Fault::unsupported(pc, instr, format!("unsupported fixed-point conversion rmode={rmode} opcode={opcode}"))),
        };
        return Some(res.map(|_| Step::Continue));
    }

    // Floating-point data-processing (1 source).
    if (instr & 0xFFA0_7C00) == 0x1E20_4000 {
        let is64 = bit(instr, 22) != 0;
        let opcode = bits(instr, 20, 15);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let res: Result<(), Fault> = match opcode {
            0 => {
                // FMOV register
                if is64 {
                    let v = cpu.get_v_d(rn);
                    cpu.set_v_d(rd, v);
                } else {
                    let v = cpu.get_v_s(rn);
                    cpu.set_v_s(rd, v);
                }
                Ok(())
            }
            1 => {
                // FABS
                if is64 {
                    let v = cpu.get_v_d(rn) & !(1u64 << 63);
                    cpu.set_v_d(rd, v);
                } else {
                    let v = cpu.get_v_s(rn) & !(1u32 << 31);
                    cpu.set_v_s(rd, v);
                }
                Ok(())
            }
            2 => {
                // FNEG
                if is64 {
                    let v = cpu.get_v_d(rn) ^ (1u64 << 63);
                    cpu.set_v_d(rd, v);
                } else {
                    let v = cpu.get_v_s(rn) ^ (1u32 << 31);
                    cpu.set_v_s(rd, v);
                }
                Ok(())
            }
            3 => {
                // FSQRT
                if is64 {
                    cpu.set_v_d_f64(rd, cpu.get_v_d_f64(rn).sqrt());
                } else {
                    cpu.set_v_s_f32(rd, cpu.get_v_s_f32(rn).sqrt());
                }
                Ok(())
            }
            4 => {
                // FCVT Sd, Dn (from double to single)
                if is64 {
                    let v = cpu.get_v_d_f64(rn) as f32;
                    cpu.set_v_s_f32(rd, v);
                    Ok(())
                } else {
                    Err(Fault::unsupported(pc, instr, "unallocated FCVT encoding"))
                }
            }
            5 => {
                // FCVT Dd, Sn (from single to double)
                if !is64 {
                    let v = cpu.get_v_s_f32(rn) as f64;
                    cpu.set_v_d_f64(rd, v);
                    Ok(())
                } else {
                    Err(Fault::unsupported(pc, instr, "unallocated FCVT encoding"))
                }
            }
            8..=12 | 14 | 15 => {
                // FRINTN/P/M/Z/A/X/I
                let round = |x: f64| -> f64 {
                    match opcode {
                        8 => x.round_ties_even(),
                        9 => x.ceil(),
                        10 => x.floor(),
                        11 => x.trunc(),
                        12 => round_ties_away_f64(x),
                        14 => x.round_ties_even(),
                        15 => x.round_ties_even(),
                        _ => x,
                    }
                };
                if is64 {
                    let v = round(cpu.get_v_d_f64(rn));
                    cpu.set_v_d_f64(rd, v);
                } else {
                    let x = cpu.get_v_s_f32(rn);
                    let r = match opcode {
                        8 => x.round_ties_even(),
                        9 => x.ceil(),
                        10 => x.floor(),
                        11 => x.trunc(),
                        12 => x.round(),
                        14 => x.round_ties_even(),
                        15 => x.round_ties_even(),
                        _ => x,
                    };
                    cpu.set_v_s_f32(rd, r);
                }
                Ok(())
            }
            _ => Err(Fault::unsupported(
                pc,
                instr,
                format!("unsupported FP 1-source opcode {opcode:#x}"),
            )),
        };
        return Some(res.map(|_| Step::Continue));
    }

    // Floating-point data-processing (2 source).
    if (instr & 0xFFA0_0C00) == 0x1E20_0800 {
        let is64 = bit(instr, 22) != 0;
        let rm = bits(instr, 20, 16);
        let opcode = bits(instr, 15, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let res = (|| -> Result<(), Fault> {
            match (opcode, is64) {
                (10, false) => cpu.set_v_s_f32(rd, cpu.get_v_s_f32(rn) + cpu.get_v_s_f32(rm)),
                (10, true) => cpu.set_v_d_f64(rd, cpu.get_v_d_f64(rn) + cpu.get_v_d_f64(rm)),
                (14, false) => cpu.set_v_s_f32(rd, cpu.get_v_s_f32(rn) - cpu.get_v_s_f32(rm)),
                (14, true) => cpu.set_v_d_f64(rd, cpu.get_v_d_f64(rn) - cpu.get_v_d_f64(rm)),
                (2, false) => cpu.set_v_s_f32(rd, cpu.get_v_s_f32(rn) * cpu.get_v_s_f32(rm)),
                (2, true) => cpu.set_v_d_f64(rd, cpu.get_v_d_f64(rn) * cpu.get_v_d_f64(rm)),
                (34, false) => cpu.set_v_s_f32(rd, -(cpu.get_v_s_f32(rn) * cpu.get_v_s_f32(rm))),
                (34, true) => cpu.set_v_d_f64(rd, -(cpu.get_v_d_f64(rn) * cpu.get_v_d_f64(rm))),
                (6, false) => cpu.set_v_s_f32(rd, cpu.get_v_s_f32(rn) / cpu.get_v_s_f32(rm)),
                (6, true) => cpu.set_v_d_f64(rd, cpu.get_v_d_f64(rn) / cpu.get_v_d_f64(rm)),
                (18, false) => cpu.set_v_s_f32(rd, cpu.get_v_s_f32(rn).max(cpu.get_v_s_f32(rm))),
                (18, true) => cpu.set_v_d_f64(rd, cpu.get_v_d_f64(rn).max(cpu.get_v_d_f64(rm))),
                (22, false) => cpu.set_v_s_f32(rd, cpu.get_v_s_f32(rn).min(cpu.get_v_s_f32(rm))),
                (22, true) => cpu.set_v_d_f64(rd, cpu.get_v_d_f64(rn).min(cpu.get_v_d_f64(rm))),
                (26, false) => {
                    let v = cpu.get_v_s_f32(rm);
                    let r = if v.is_nan() {
                        cpu.get_v_s_f32(rn)
                    } else {
                        cpu.get_v_s_f32(rn).max(v)
                    };
                    cpu.set_v_s_f32(rd, r);
                }
                (26, true) => {
                    let v = cpu.get_v_d_f64(rm);
                    let r = if v.is_nan() {
                        cpu.get_v_d_f64(rn)
                    } else {
                        cpu.get_v_d_f64(rn).max(v)
                    };
                    cpu.set_v_d_f64(rd, r);
                }
                (30, false) => {
                    let v = cpu.get_v_s_f32(rm);
                    let r = if v.is_nan() {
                        cpu.get_v_s_f32(rn)
                    } else {
                        cpu.get_v_s_f32(rn).min(v)
                    };
                    cpu.set_v_s_f32(rd, r);
                }
                (30, true) => {
                    let v = cpu.get_v_d_f64(rm);
                    let r = if v.is_nan() {
                        cpu.get_v_d_f64(rn)
                    } else {
                        cpu.get_v_d_f64(rn).min(v)
                    };
                    cpu.set_v_d_f64(rd, r);
                }
                _ => {
                    return Err(Fault::unsupported(
                        pc,
                        instr,
                        format!("unsupported FP 2-source opcode {opcode:#x}"),
                    ));
                }
            }
            Ok(())
        })();
        return Some(res.map(|_| Step::Continue));
    }

    // Floating-point compare: FCMP / FCMPE.
    if (instr & 0xFFA0_FC07) == 0x1E20_2000 {
        let is64 = bit(instr, 22) != 0;
        let rm = bits(instr, 20, 16);
        let rn = bits(instr, 9, 5);
        let compare_zero = bit(instr, 3) != 0;
        // bit 4 distinguishes FCMP (0) from FCMPE (1); the difference only
        // matters for signaling NaNs, which this interpreter does not trap.
        let (a, b) = if is64 {
            let a = cpu.get_v_d_f64(rn);
            let b = if compare_zero {
                0.0
            } else {
                cpu.get_v_d_f64(rm)
            };
            (a, b)
        } else {
            let a = cpu.get_v_s_f32(rn) as f64;
            let b = if compare_zero {
                0.0
            } else {
                cpu.get_v_s_f32(rm) as f64
            };
            (a, b)
        };
        if a.is_nan() || b.is_nan() {
            cpu.set_flags(false, false, true, true);
        } else if a == b {
            cpu.set_flags(false, true, true, false);
        } else if a < b {
            cpu.set_flags(true, false, false, false);
        } else {
            cpu.set_flags(false, false, true, false);
        }
        return Some(Ok(Step::Continue));
    }

    // Floating-point conditional compare: FCCMP / FCCMPE.
    if (instr & 0xFFA0_0C00) == 0x1E20_0400 {
        let is64 = bit(instr, 22) != 0;
        let rm = bits(instr, 20, 16);
        let cond = bits(instr, 15, 12) as u8;
        let rn = bits(instr, 9, 5);
        let imm = bits(instr, 3, 0);
        if cpu.condition_holds(cond) {
            let (a, b) = if is64 {
                (cpu.get_v_d_f64(rn), cpu.get_v_d_f64(rm))
            } else {
                (cpu.get_v_s_f32(rn) as f64, cpu.get_v_s_f32(rm) as f64)
            };
            if a.is_nan() || b.is_nan() {
                cpu.set_flags(false, false, true, true);
            } else if a == b {
                cpu.set_flags(false, true, true, false);
            } else if a < b {
                cpu.set_flags(true, false, false, false);
            } else {
                cpu.set_flags(false, false, true, false);
            }
        } else {
            cpu.set_nzcv(imm << 28);
        }
        return Some(Ok(Step::Continue));
    }

    // Floating-point conditional select: FCSEL.
    if (instr & 0xFFA0_0C00) == 0x1E20_0C00 {
        let is64 = bit(instr, 22) != 0;
        let rm = bits(instr, 20, 16);
        let cond = bits(instr, 15, 12) as u8;
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let src = if cpu.condition_holds(cond) { rn } else { rm };
        if is64 {
            let v = cpu.get_v_d(src);
            cpu.set_v_d(rd, v);
        } else {
            let v = cpu.get_v_s(src);
            cpu.set_v_s(rd, v);
        }
        return Some(Ok(Step::Continue));
    }

    // Floating-point immediate: FMOV (scalar immediate).
    if (instr & 0xFFA0_1FE0) == 0x1E20_1000 {
        let is64 = bit(instr, 22) != 0;
        let imm8 = bits(instr, 20, 13) as u8;
        let rd = bits(instr, 4, 0);
        if is64 {
            cpu.set_v_d(rd, fp_expand_imm8(imm8, true));
        } else {
            cpu.set_v_s(rd, fp_expand_imm8(imm8, false) as u32);
        }
        return Some(Ok(Step::Continue));
    }

    // Floating-point data-processing (3 source): FMADD/FMSUB/FNMADD/FNMSUB.
    if (instr & 0xFF80_0000) == 0x1F00_0000 {
        let is64 = bit(instr, 22) != 0;
        let o1 = bit(instr, 21) != 0;
        let rm = bits(instr, 20, 16);
        let o0 = bit(instr, 15) != 0;
        let ra = bits(instr, 14, 10);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let neg_ra_o0 = o0;
        let neg_result_o1 = o1;
        if is64 {
            let n = cpu.get_v_d_f64(rn);
            let m = cpu.get_v_d_f64(rm);
            let a = cpu.get_v_d_f64(ra);
            let mut sum = if neg_ra_o0 {
                (-n).mul_add(m, a)
            } else {
                n.mul_add(m, a)
            };
            if neg_result_o1 {
                sum = -sum;
            }
            cpu.set_v_d_f64(rd, sum);
        } else {
            let n = cpu.get_v_s_f32(rn);
            let m = cpu.get_v_s_f32(rm);
            let a = cpu.get_v_s_f32(ra);
            let mut sum = if neg_ra_o0 {
                (-n).mul_add(m, a)
            } else {
                n.mul_add(m, a)
            };
            if neg_result_o1 {
                sum = -sum;
            }
            cpu.set_v_s_f32(rd, sum);
        }
        return Some(Ok(Step::Continue));
    }

    // Conversion between floating-point and integer.
    if (instr & 0x7FA0_0000) == 0x1E20_0000 && (instr & 0x0000_FC00) == 0 {
        let is64_dest = bit(instr, 31) != 0;
        let is_double = bit(instr, 22) != 0;
        let rmode = bits(instr, 20, 19);
        let opcode = bits(instr, 18, 16);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let res: Result<(), Fault> = match opcode {
            2 => {
                // SCVTF
                let val = if is64_dest {
                    cpu.x(rn) as i64 as f64
                } else {
                    cpu.x(rn) as u32 as i32 as f64
                };
                fp_write_scalar_f64(cpu, rd, is_double, val);
                Ok(())
            }
            3 => {
                // UCVTF
                let val = if is64_dest {
                    cpu.x(rn) as f64
                } else {
                    cpu.x(rn) as u32 as f64
                };
                fp_write_scalar_f64(cpu, rd, is_double, val);
                Ok(())
            }
            7 => {
                // FMOV Sd/Dd, Wn/Xn (raw bit transfer general -> FP)
                if is_double {
                    cpu.set_v_d(rd, cpu.x(rn));
                } else {
                    cpu.set_v_s(rd, cpu.x(rn) as u32);
                }
                Ok(())
            }
            6 => {
                // FMOV Wd/Xd, Sn/Dn (raw bit transfer FP -> general)
                if is_double {
                    cpu.set_x(rd, cpu.get_v_d(rn));
                } else {
                    cpu.set_x(rd, cpu.get_v_s(rn) as u64);
                }
                Ok(())
            }
            0 | 1 => {
                let val = fp_scalar_f64(cpu, rn, is_double);
                let rounded = match rmode {
                    0 => val.round_ties_even(),
                    1 => val.floor(),
                    2 => val.ceil(),
                    3 => val.trunc(),
                    _ => val,
                };
                if opcode == 0 {
                    // signed
                    if is64_dest {
                        let out = rounded as i64 as u64;
                        cpu.set_x(rd, out);
                    } else {
                        let out = rounded as i32 as u32;
                        cpu.set_x(rd, out as u64);
                    }
                } else if is64_dest {
                    let out = rounded as u64;
                    cpu.set_x(rd, out);
                } else {
                    let out = rounded as u32;
                    cpu.set_x(rd, out as u64);
                }
                Ok(())
            }
            _ => Err(Fault::unsupported(
                pc,
                instr,
                format!("unsupported FP/integer conversion opcode {opcode:#x}"),
            )),
        };
        return Some(res.map(|_| Step::Continue));
    }

    None
}

fn nan_max(a: f64, b: f64) -> f64 {
    if a.is_nan() { b } else if b.is_nan() { a } else { a.max(b) }
}
fn nan_min(a: f64, b: f64) -> f64 {
    if a.is_nan() { b } else if b.is_nan() { a } else { a.min(b) }
}
fn nan_maxf(a: f32, b: f32) -> f32 {
    if a.is_nan() { b } else if b.is_nan() { a } else { a.max(b) }
}
fn nan_minf(a: f32, b: f32) -> f32 {
    if a.is_nan() { b } else if b.is_nan() { a } else { a.min(b) }
}

fn get_lane(value: u128, idx: u32, bits: u32) -> u64 {
    let shift = idx * bits;
    let m = if bits == 64 {
        u64::MAX as u128
    } else {
        (1u128 << bits) - 1
    };
    ((value >> shift) & m) as u64
}

fn set_lane(value: &mut u128, idx: u32, bits: u32, lane: u64) {
    let shift = idx * bits;
    let m = if bits == 64 {
        u64::MAX as u128
    } else {
        (1u128 << bits) - 1
    };
    *value &= !(m << shift);
    *value |= ((lane as u128) & m) << shift;
}

fn replicate_element(element: u64, elem_bits: u32, count: u32) -> u128 {
    let mut out = 0u128;
    let m = if elem_bits == 64 {
        u64::MAX
    } else {
        (1u64 << elem_bits) - 1
    };
    let e = (element & m) as u128;
    for i in 0..count {
        out |= e << (i * elem_bits);
    }
    out
}

fn exec_vector_modified_immediate(cpu: &mut Cpu, instr: u32) -> Option<bool> {
    if (instr & 0x9FF8_0400) != 0x0F00_0400 {
        return None;
    }
    let q = bit(instr, 30) != 0;
    let op = bit(instr, 29);
    let imm3 = bits(instr, 18, 16);
    let cmode = bits(instr, 15, 12);
    let imm5 = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let imm8 = ((imm3 << 5) | imm5) as u8;
    let width_bits = if q { 128u32 } else { 64u32 };

    let result = match cmode {
        0..=7 => {
            let shift = (cmode >> 1) * 8;
            let base = (imm8 as u32).wrapping_shl(shift);
            let lanes = width_bits / 32;
            let old = cpu.get_v_q(rd);
            let mut out = 0u128;
            for lane in 0..lanes {
                let old_lane = get_lane(old, lane, 32) as u32;
                let new_lane = if cmode & 1 == 0 {
                    if op == 0 { base } else { !base }
                } else if op == 0 {
                    old_lane | base
                } else {
                    old_lane & !base
                };
                set_lane(&mut out, lane, 32, new_lane as u64);
            }
            out
        }
        8..=11 => {
            let shift = ((cmode & 2) >> 1) * 8;
            let base = ((imm8 as u16) << shift) as u32;
            let lanes = width_bits / 16;
            let old = cpu.get_v_q(rd);
            let mut out = 0u128;
            for lane in 0..lanes {
                let old_lane = get_lane(old, lane, 16) as u16;
                let new_lane = if cmode & 1 == 0 {
                    if op == 0 {
                        base as u16
                    } else {
                        !(base as u16)
                    }
                } else if op == 0 {
                    old_lane | base as u16
                } else {
                    old_lane & !(base as u16)
                };
                set_lane(&mut out, lane, 16, new_lane as u64);
            }
            out
        }
        14 => {
            if op == 0 {
                let lanes = width_bits / 8;
                let mut out = 0u128;
                for lane in 0..lanes {
                    set_lane(&mut out, lane, 8, imm8 as u64);
                }
                out
            } else {
                let mut v = 0u64;
                for i in 0..8 {
                    if (imm8 >> i) & 1 != 0 {
                        v |= 0xFFu64 << (i * 8);
                    }
                }
                if q {
                    (v as u128) | ((v as u128) << 64)
                } else {
                    v as u128
                }
            }
        }
        15 => {
            if op == 0 {
                let lane = fp_expand_imm8(imm8, false) as u32;
                let lanes = width_bits / 32;
                let mut out = 0u128;
                for l in 0..lanes {
                    set_lane(&mut out, l, 32, lane as u64);
                }
                out
            } else {
                let lane = fp_expand_imm8(imm8, true);
                let lanes = width_bits / 64;
                let mut out = 0u128;
                for l in 0..lanes {
                    set_lane(&mut out, l, 64, lane);
                }
                out
            }
        }
        12 | 13 => {
            // 32-bit shifting-ones (MSL): imm8 shifted left by 8 (cmode 1100)
            // or 16 (cmode 1101), with all lower bits set to one. op=1 is MVNI.
            if bit(instr, 11) != 0 {
                cpu.set_v_q(rd, cpu.get_v_q(rd));
                return Some(false);
            }
            let shift = if cmode == 12 { 8 } else { 16 };
            let base = ((imm8 as u32) << shift) | ((1u32 << shift) - 1);
            let lane_val = if op == 0 { base } else { !base };
            let lanes = width_bits / 32;
            let mut out = 0u128;
            for lane in 0..lanes {
                set_lane(&mut out, lane, 32, lane_val as u64);
            }
            out
        }
        _ => {
            cpu.set_v_q(rd, cpu.get_v_q(rd));
            return Some(false);
        }
    };
    cpu.set_v_q(rd, result);
    Some(true)
}

fn exec_vector_copy(cpu: &mut Cpu, instr: u32) -> Option<bool> {
    let key = instr & 0xBFE0_FC00;
    if key != 0x0E00_0C00 && key != 0x0E00_0400 {
        return None;
    }
    let q = bit(instr, 30) != 0;
    let imm5 = bits(instr, 20, 16);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let width_bits = if q { 128u32 } else { 64u32 };
    if key == 0x0E00_0C00 {
        // DUP (general)
        if imm5 == 0 || imm5 > 8 {
            return Some(false);
        }
        let size = imm5.trailing_zeros();
        if size > 3 || (1u32 << size) != imm5 {
            return Some(false);
        }
        let elem_bits = 8u32 << size;
        let src = cpu.x(rn);
        let count = width_bits / elem_bits;
        let out = replicate_element(src, elem_bits, count);
        cpu.set_v_q(rd, out);
        Some(true)
    } else {
        // DUP (element)
        if imm5 == 0 {
            return Some(false);
        }
        let size = imm5.trailing_zeros();
        if size > 3 {
            return Some(false);
        }
        let elem_bits = 8u32 << size;
        let index = imm5 >> (size + 1);
        let max_lanes = 128 / elem_bits;
        if index >= max_lanes {
            return Some(false);
        }
        let src = cpu.get_v_q(rn);
        let elem = get_lane(src, index, elem_bits);
        let count = width_bits / elem_bits;
        let out = replicate_element(elem, elem_bits, count);
        cpu.set_v_q(rd, out);
        Some(true)
    }
}

fn exec_vector_multi_structure(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let q = bit(instr, 30) != 0;
    let load = bit(instr, 22) != 0;
    let post_index = bit(instr, 23) != 0;
    let rm = bits(instr, 20, 16);
    let opcode = bits(instr, 15, 12);
    let size = bits(instr, 11, 10);
    let rn = bits(instr, 9, 5);
    let rt = bits(instr, 4, 0);
    // (register count, structure count) by opcode.
    let (count, structures) = match opcode {
        0x0 => (4usize, 4usize),
        0x2 => (4usize, 1usize),
        0x4 => (3usize, 3usize),
        0x6 => (3usize, 1usize),
        0x7 => (1usize, 1usize),
        0x8 => (2usize, 2usize),
        0xA => (2usize, 1usize),
        _ => return Err(Fault::unsupported(pc, instr, format!("unsupported structure opcode {opcode:#x}"))),
    };
    let elem_bits = 8u32 << size;
    let bytes = (elem_bits / 8) as usize;
    let width_bits = if q { 128u32 } else { 64u32 };
    let lanes = width_bits / elem_bits;
    let mut addr = cpu.x_sp(rn);
    let start_addr = addr;
    if load {
        let mut regs = vec![0u128; count];
        if structures == 1 {
            // Single structure, multiple registers: contiguous per register.
            for s in 0..count {
                for lane in 0..lanes {
                    let raw = mem_read_le(mem, pc, instr, addr, bytes)?;
                    addr += bytes as u64;
                    set_lane(&mut regs[s], lane, elem_bits, raw);
                }
            }
        } else {
            for lane in 0..lanes {
                for s in 0..count {
                    let raw = mem_read_le(mem, pc, instr, addr, bytes)?;
                    addr += bytes as u64;
                    set_lane(&mut regs[s], lane, elem_bits, raw);
                }
            }
        }
        for (s, v) in regs.into_iter().enumerate() {
            cpu.set_v_q((rt as usize + s) as u32 & 31, v);
        }
    } else if structures == 1 {
        for s in 0..count {
            let v = cpu.get_v_q((rt as usize + s) as u32 & 31);
            for lane in 0..lanes {
                let raw = get_lane(v, lane, elem_bits);
                mem_write_le(mem, pc, instr, addr, bytes, raw)?;
                addr += bytes as u64;
            }
        }
    } else {
        for lane in 0..lanes {
            for s in 0..count {
                let v = cpu.get_v_q((rt as usize + s) as u32 & 31);
                let raw = get_lane(v, lane, elem_bits);
                mem_write_le(mem, pc, instr, addr, bytes, raw)?;
                addr += bytes as u64;
            }
        }
    }
    if post_index {
        let total = addr.wrapping_sub(start_addr);
        let offset: i64 = if rm == 31 { total as i64 } else { cpu.x(rm) as i64 };
        cpu.set_x_sp(rn, start_addr.wrapping_add(offset as u64));
    }
    Ok(Step::Continue)
}

fn exec_vector_single_lane(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let q = bit(instr, 30) != 0;
    let load = bit(instr, 22) != 0;
    let post_index = bit(instr, 23) != 0;
    let rm = bits(instr, 20, 16);
    let rn = bits(instr, 9, 5);
    let rt = bits(instr, 4, 0);
    let f = bits(instr, 15, 10) as u32;
    let addr = cpu.x_sp(rn);
    // LD1R (replicate): bits15-12 == 1100, element size in bits11-10.
    if load && (f >> 2) == 0xC {
        let elem_bits = 8u32 << (f & 3);
        let bytes = (elem_bits / 8) as usize;
        let raw = mem_read_le(mem, pc, instr, addr, bytes)?;
        let width_bits = if q { 128u32 } else { 64u32 };
        let lanes = width_bits / elem_bits;
        let mut v = 0u128;
        for lane in 0..lanes {
            set_lane(&mut v, lane, elem_bits, raw);
        }
        cpu.set_v_q(rt, v);
        if post_index {
            let offset: i64 = if rm == 31 { bytes as i64 } else { cpu.x(rm) as i64 };
            cpu.set_x_sp(rn, addr.wrapping_add(offset as u64));
        }
        return Ok(Step::Continue);
    }
    let (elem_bits, index) = if f <= 7 {
        let idx = (f & 1) | (((f >> 1) & 1) << 1) | (((f >> 2) & 1) << 2);
        (8u32, idx | if q { 8 } else { 0 })
    } else if (f & !0b000110) == 0b010000 {
        let idx = ((f >> 1) & 1) | (((f >> 2) & 1) << 1);
        (16u32, idx | if q { 4 } else { 0 })
    } else if f == 32 || f == 36 {
        let idx = (f >> 2) & 1;
        (32u32, idx | if q { 2 } else { 0 })
    } else if f == 33 {
        (64u32, if q { 1 } else { 0 })
    } else {
        return Err(Fault::unsupported(pc, instr, "unsupported single-lane vector layout"));
    };
    let bytes = (elem_bits / 8) as usize;
    if load {
        let raw = mem_read_le(mem, pc, instr, addr, bytes)?;
        let mut v = cpu.get_v_q(rt);
        set_lane(&mut v, index, elem_bits, raw);
        cpu.set_v_q(rt, v);
    } else {
        let v = cpu.get_v_q(rt);
        let raw = get_lane(v, index, elem_bits);
        mem_write_le(mem, pc, instr, addr, bytes, raw)?;
    }
    if post_index {
        let offset: i64 = if rm == 31 { bytes as i64 } else { cpu.x(rm) as i64 };
        cpu.set_x_sp(rn, addr.wrapping_add(offset as u64));
    }
    Ok(Step::Continue)
}

fn exec_scalar_by_element_fp(cpu: &mut Cpu, pc: u64, instr: u32) -> Result<Step, Fault> {
    let u = bit(instr, 29);
    let size = bits(instr, 23, 22);
    let l = bit(instr, 21);
    let rm = bits(instr, 20, 16);
    let op4 = bits(instr, 15, 12);
    let h = bit(instr, 11);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let (elem_bits, index) = match size {
        2 => (32u32, (h << 1) | l),
        3 => (64u32, h),
        _ => return Err(Fault::unsupported(pc, instr, format!("unsupported scalar-by-element size {size}"))),
    };
    let elem_vec = cpu.get_v_q(rm);
    let elem = get_lane(elem_vec, index, elem_bits);
    let src_scalar = get_lane(cpu.get_v_q(rn), 0, elem_bits);
    let dst_vec = cpu.get_v_q(rd);
    let dst_scalar = get_lane(dst_vec, 0, elem_bits);
    let res = if elem_bits == 32 {
        let e = f32::from_bits(elem as u32);
        let x = f32::from_bits(src_scalar as u32);
        let acc = f32::from_bits(dst_scalar as u32);
        let r = match (op4, u) {
            (0x1, _) => x.mul_add(e, acc),
            (0x5, _) => (-x).mul_add(e, acc),
            (0x9, _) => x * e,
            _ => return Err(Fault::unsupported(pc, instr, format!("unsupported scalar-by-element op {op4:#x}"))),
        };
        r.to_bits() as u64
    } else {
        let e = f64::from_bits(elem);
        let x = f64::from_bits(src_scalar);
        let acc = f64::from_bits(dst_scalar);
        let r = match (op4, u) {
            (0x1, _) => x.mul_add(e, acc),
            (0x5, _) => (-x).mul_add(e, acc),
            (0x9, _) => x * e,
            _ => return Err(Fault::unsupported(pc, instr, format!("unsupported scalar-by-element op {op4:#x}"))),
        };
        r.to_bits()
    };
    let _ = dst_vec;
    cpu.set_v_q(rd, res as u128);
    Ok(Step::Continue)
}

fn exec_vector_by_element(
    cpu: &mut Cpu,
    pc: u64,
    instr: u32,
) -> Option<Result<Step, Fault>> {
    if (instr & 0x9F00_0400) != 0x0F00_0000 {
        return None;
    }
    let q = bit(instr, 30) != 0;
    let u = bit(instr, 29);
    let size = bits(instr, 23, 22);
    let l = bit(instr, 21);
    let rm = bits(instr, 20, 16);
    let opcode = bits(instr, 15, 12);
    let h = bit(instr, 11);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    if u != 0 {
        // Integer by-element / other forms not implemented yet.
        return Some(Err(Fault::unsupported(pc, instr, format!("unsupported vector-by-element opcode {opcode:#x} U=1"))));
    }
    if u == 0 && matches!(opcode, 0x0 | 0x4 | 0x8) {
        // Integer MLA (0x0), MLS (0x4), MUL (0x8) vector by indexed element.
        let (eb, rmi, idx) = match size {
            1 => (16u32, bits(instr, 19, 16), ((h as u32) << 2) | ((l as u32) << 1) | bit(instr, 20)),
            2 => (32u32, bits(instr, 20, 16), ((h as u32) << 1) | l as u32),
            _ => return Some(Err(Fault::unsupported(pc, instr, format!("unsupported integer vector-by-element size {size}")))),
        };
        let width_bits = if q { 128u32 } else { 64u32 };
        let lanes = width_bits / eb;
        let mask = (1u64 << eb) - 1;
        let a = cpu.get_v_q(rn);
        let d = cpu.get_v_q(rd);
        let e = get_lane(cpu.get_v_q(rmi), idx, eb);
        let mut out = 0u128;
        for lane in 0..lanes {
            let x = get_lane(a, lane, eb);
            let prod = x.wrapping_mul(e);
            let r = match opcode {
                0x8 => prod,
                0x0 => get_lane(d, lane, eb).wrapping_add(prod),
                0x4 => get_lane(d, lane, eb).wrapping_sub(prod),
                _ => unreachable!(),
            };
            set_lane(&mut out, lane, eb, r & mask);
        }
        cpu.set_v_q(rd, out);
        return Some(Ok(Step::Continue));
    }
    let (elem_bits, index) = match size {
        2 => (32u32, ((h as u32) << 1) | l as u32),
        3 => (64u32, h as u32),
        1 => (16u32, ((h as u32) << 2) | ((l as u32) << 1)),
        _ => (8u32, ((h as u32) << 3) | ((l as u32) << 2)),
    };
    let width_bits = if q { 128u32 } else { 64u32 };
    let lanes = width_bits / elem_bits;
    let a = cpu.get_v_q(rn);
    let d = cpu.get_v_q(rd);
    let elem_vec = cpu.get_v_q(rm);
    let elem = get_lane(elem_vec, index, elem_bits);
    let mut out = 0u128;
    if elem_bits == 32 {
        let e = f32::from_bits(elem as u32);
        for lane in 0..lanes {
            let x = f32::from_bits(get_lane(a, lane, 32) as u32);
            let acc = f32::from_bits(get_lane(d, lane, 32) as u32);
            let r = match opcode {
                1 => x.mul_add(e, acc),
                5 => (-x).mul_add(e, acc),
                9 => x * e,
                _ => return Some(Err(Fault::unsupported(pc, instr, format!("unsupported vector-by-element opcode {opcode:#x}")))),
            };
            set_lane(&mut out, lane, 32, r.to_bits() as u64);
        }
    } else if elem_bits == 64 {
        let e = f64::from_bits(elem);
        for lane in 0..lanes {
            let x = f64::from_bits(get_lane(a, lane, 64));
            let acc = f64::from_bits(get_lane(d, lane, 64));
            let r = match opcode {
                1 => x.mul_add(e, acc),
                5 => (-x).mul_add(e, acc),
                9 => x * e,
                _ => return Some(Err(Fault::unsupported(pc, instr, format!("unsupported vector-by-element opcode {opcode:#x}")))),
            };
            set_lane(&mut out, lane, 64, r.to_bits());
        }
    } else {
        return Some(Err(Fault::unsupported(pc, instr, format!("unsupported vector-by-element size {size}"))));
    }
    cpu.set_v_q(rd, out);
    Some(Ok(Step::Continue))
}

fn exec_vector_shift_immediate(
    cpu: &mut Cpu,
    pc: u64,
    instr: u32,
) -> Option<Result<Step, Fault>> {
    if (instr & 0x9F00_0400) != 0x0F00_0400 {
        return None;
    }
    let q = bit(instr, 30) != 0;
    let u = bit(instr, 29);
    let immh = bits(instr, 22, 19);
    let immb = bits(instr, 18, 16);
    if immh == 0 {
        return None;
    }
    let size = 31 - immh.leading_zeros();
    if size > 3 {
        return None;
    }
    let elem_bits = 8u32 << size;
    let shift = ((immh << 3) | immb) - (8u32 << size);
    let opcode = bits(instr, 15, 11);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let a = cpu.get_v_q(rn);
    let width_bits = if q { 128u32 } else { 64u32 };
    let rshift = (2 * elem_bits) - ((immh << 3) | immb);
    let mask = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
    let lanes = width_bits / elem_bits;
    match opcode {
        0x00 | 0x02 => {
            // SSHR/USHR (0x00) and SSRA/USRA (0x02): shift every lane right (signed/unsigned).
            let accumulate = opcode == 0x02;
            let dst_prev = if accumulate { cpu.get_v_q(rd) } else { 0u128 };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let r = if u == 0 {
                    let s = sign_extend_bits(x, elem_bits) as i64;
                    if rshift >= 64 { (s >> 63) as u64 } else { (s >> rshift) as u64 }
                } else {
                    if rshift >= 64 { 0 } else { (x & mask) >> rshift }
                };
                let v = if accumulate { get_lane(dst_prev, lane, elem_bits).wrapping_add(r) } else { r };
                set_lane(&mut out, lane, elem_bits, v & mask);
            }
            cpu.set_v_q(rd, out);
            Some(Ok(Step::Continue))
        }
        0x0A => {
            // SHL (U=0, immediate) / SLI (U=1, shift left and insert into Vd).
            let dst_prev = if u == 1 { cpu.get_v_q(rd) } else { 0u128 };
            let keep_mask = if shift == 0 {
                0u64
            } else if shift >= 64 {
                mask
            } else {
                ((1u64 << shift) - 1) & mask
            };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let shifted = if shift >= elem_bits { 0 } else { (x << shift) & mask };
                let r = if u == 1 {
                    (get_lane(dst_prev, lane, elem_bits) & keep_mask) | shifted
                } else {
                    shifted
                };
                set_lane(&mut out, lane, elem_bits, r);
            }
            cpu.set_v_q(rd, out);
            Some(Ok(Step::Continue))
        }
        0x14 => {
            // SSHLL/USHLL (and aliases SXTL/UXTL): widen lower or upper half.
            let dst_bits = elem_bits * 2;
            let lanes = 128 / dst_bits;
            let src_offset = if q { 64 / elem_bits } else { 0 };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, src_offset + lane, elem_bits);
                let widened = if u == 1 {
                    x & if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 }
                } else {
                    sign_extend_bits(x, elem_bits)
                };
                let shifted = widened.wrapping_shl(shift);
                set_lane(&mut out, lane, dst_bits, shifted);
            }
            cpu.set_v_q(rd, out);
            Some(Ok(Step::Continue))
        }
        0x1C => {
            // SCVTF / UCVTF (vector, fixed-point).
            let scale = (1u128 << rshift) as f64;
            let mut out = 0u128;
            match elem_bits {
                32 => {
                    for lane in 0..lanes {
                        let x = get_lane(a, lane, 32) as u32;
                        let f = if u == 0 {
                            (x as i32 as f64 / scale) as f32
                        } else {
                            (x as f64 / scale) as f32
                        };
                        set_lane(&mut out, lane, 32, f.to_bits() as u64);
                    }
                    cpu.set_v_q(rd, out);
                    Some(Ok(Step::Continue))
                }
                64 => {
                    for lane in 0..lanes {
                        let x = get_lane(a, lane, 64);
                        let f = if u == 0 {
                            x as i64 as f64 / scale
                        } else {
                            x as f64 / scale
                        };
                        set_lane(&mut out, lane, 64, f.to_bits());
                    }
                    cpu.set_v_q(rd, out);
                    Some(Ok(Step::Continue))
                }
                _ => None,
            }
        }
        0x1F => {
            // FCVTZS / FCVTZU (vector, fixed-point, round toward zero, saturating).
            let scale = (1u128 << rshift) as f64;
            let mut out = 0u128;
            match elem_bits {
                32 => {
                    for lane in 0..lanes {
                        let x = f32::from_bits(get_lane(a, lane, 32) as u32) as f64;
                        let scaled = x * scale;
                        let r = if u == 0 {
                            if scaled.is_nan() { 0i32 as u32 }
                            else if scaled >= i32::MAX as f64 { i32::MAX as u32 }
                            else if scaled <= i32::MIN as f64 { i32::MIN as u32 }
                            else { scaled.trunc() as i32 as u32 }
                        } else {
                            if scaled.is_nan() || scaled <= 0.0 { 0u32 }
                            else if scaled >= u32::MAX as f64 { u32::MAX }
                            else { scaled.trunc() as u32 }
                        };
                        set_lane(&mut out, lane, 32, r as u64);
                    }
                    cpu.set_v_q(rd, out);
                    Some(Ok(Step::Continue))
                }
                64 => {
                    for lane in 0..lanes {
                        let x = f64::from_bits(get_lane(a, lane, 64));
                        let scaled = x * scale;
                        let r = if u == 0 {
                            if scaled.is_nan() { 0i64 as u64 }
                            else if scaled >= i64::MAX as f64 { i64::MAX as u64 }
                            else if scaled <= i64::MIN as f64 { i64::MIN as u64 }
                            else { scaled.trunc() as i64 as u64 }
                        } else {
                            if scaled.is_nan() || scaled <= 0.0 { 0u64 }
                            else if scaled >= u64::MAX as f64 { u64::MAX }
                            else { scaled.trunc() as u64 }
                        };
                        set_lane(&mut out, lane, 64, r);
                    }
                    cpu.set_v_q(rd, out);
                    Some(Ok(Step::Continue))
                }
                _ => None,
            }
        }
        _ => {
            let _ = pc;
            None
        }
    }
}

fn exec_vector_permute(cpu: &mut Cpu, pc: u64, instr: u32) -> Result<Step, Fault> {
    let q = bit(instr, 30) != 0;
    let size = bits(instr, 23, 22);
    let elem_bits = 8u32 << size;
    let width_bits = if q { 128u32 } else { 64u32 };
    let lanes = width_bits / elem_bits;
    let rm = bits(instr, 20, 16);
    let opcode = bits(instr, 15, 12);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let a = cpu.get_v_q(rn);
    let b = cpu.get_v_q(rm);
    let half = lanes / 2;
    let mut out = 0u128;
    match opcode {
        1 | 5 => {
            // UZP1 (1) / UZP2 (5)
            let odd = if opcode == 5 { 1u32 } else { 0u32 };
            for i in 0..half {
                let la = get_lane(a, 2 * i + odd, elem_bits);
                let lb = get_lane(b, 2 * i + odd, elem_bits);
                set_lane(&mut out, i, elem_bits, la);
                set_lane(&mut out, half + i, elem_bits, lb);
            }
        }
        2 | 6 => {
            // TRN1 (2) / TRN2 (6)
            let odd = if opcode == 6 { 1u32 } else { 0u32 };
            for i in 0..half {
                let la = get_lane(a, 2 * i + odd, elem_bits);
                let lb = get_lane(b, 2 * i + odd, elem_bits);
                set_lane(&mut out, 2 * i, elem_bits, la);
                set_lane(&mut out, 2 * i + 1, elem_bits, lb);
            }
        }
        3 | 7 => {
            // ZIP1 (3) / ZIP2 (7)
            let second = if opcode == 7 { 1u32 } else { 0u32 };
            for i in 0..half {
                let la = get_lane(a, half * second + i, elem_bits);
                let lb = get_lane(b, half * second + i, elem_bits);
                set_lane(&mut out, 2 * i, elem_bits, la);
                set_lane(&mut out, 2 * i + 1, elem_bits, lb);
            }
        }
        _ => return Err(Fault::unsupported(pc, instr, format!("unsupported SIMD permute opcode {opcode:#x}"))),
    }
    cpu.set_v_q(rd, out);
    Ok(Step::Continue)
}

fn exec_scalar_dup_element(cpu: &mut Cpu, instr: u32) -> Result<Step, Fault> {
    let imm5 = bits(instr, 20, 16);
    if imm5 == 0 {
        return Err(Fault::unsupported(0, instr, "invalid scalar DUP imm5"));
    }
    let size = imm5.trailing_zeros();
    let elem_bits = 8u32 << size;
    let index = imm5 >> (size + 1);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let val = get_lane(cpu.get_v_q(rn), index, elem_bits);
    cpu.set_v_q(rd, val as u128);
    Ok(Step::Continue)
}

fn exec_vector_tbl(cpu: &mut Cpu, instr: u32) -> Result<Step, Fault> {
    // ARMv8 TBL/TBX: Rd = TBL {Vn .. V(n+len-1)}, Vm (Rn is table base, Rm is indices).
    let q = bit(instr, 30) != 0;
    let rm = bits(instr, 20, 16);
    let len = bits(instr, 15, 14) as usize + 1;
    let tbx = bit(instr, 12) != 0;
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let nbytes = if q { 16usize } else { 8usize };
    let total = len * 16;
    let mut tables: Vec<[u8; 16]> = Vec::with_capacity(len);
    for i in 0..len {
        tables.push(cpu.get_v_q((rn as usize + i) as u32 & 31).to_le_bytes());
    }
    let index = cpu.get_v_q(rm).to_le_bytes();
    let old = cpu.get_v_q(rd).to_le_bytes();
    let mut out = [0u8; 16];
    for i in 0..nbytes {
        let idx = index[i] as usize;
        out[i] = if idx < total {
            tables[idx / 16][idx % 16]
        } else if tbx {
            old[i]
        } else {
            0
        };
    }
    cpu.set_v_q(rd, u128::from_le_bytes(out));
    Ok(Step::Continue)
}

fn exec_vector_ins_element(cpu: &mut Cpu, instr: u32) -> Result<Step, Fault> {
    let imm5 = bits(instr, 20, 16);
    if imm5 == 0 {
        return Err(Fault::unsupported(0, instr, "invalid INS element imm5"));
    }
    let size = imm5.trailing_zeros();
    let elem_bits = 8u32 << size;
    let dst_index = imm5 >> (size + 1);
    let imm4 = bits(instr, 14, 11);
    let src_index = imm4 >> size;
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let src = get_lane(cpu.get_v_q(rn), src_index, elem_bits);
    let mut dst = cpu.get_v_q(rd);
    set_lane(&mut dst, dst_index, elem_bits, src);
    cpu.set_v_q(rd, dst);
    Ok(Step::Continue)
}

fn exec_vector_ins_general(cpu: &mut Cpu, instr: u32) -> Result<Step, Fault> {
    let imm5 = bits(instr, 20, 16);
    if imm5 == 0 {
        return Err(Fault::unsupported(0, instr, "invalid INS general imm5"));
    }
    let size = imm5.trailing_zeros();
    let elem_bits = 8u32 << size;
    let index = imm5 >> (size + 1);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let value = cpu.x(rn);
    let mut v = cpu.get_v_q(rd);
    set_lane(&mut v, index, elem_bits, value);
    cpu.set_v_q(rd, v);
    Ok(Step::Continue)
}

fn exec_vector_ext(cpu: &mut Cpu, instr: u32) -> Result<Step, Fault> {
    let q = bit(instr, 30) != 0;
    let rm = bits(instr, 20, 16);
    let imm4 = bits(instr, 14, 11) as u32;
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let vn = cpu.get_v_q(rn).to_le_bytes();
    let vm = cpu.get_v_q(rm).to_le_bytes();
    let mut out = [0u8; 16];
    let len = if q { 16 } else { 8 };
    for i in 0..len {
        let at = imm4 as usize + i;
        out[i] = if at < len { vn[at] } else { vm[at - len] };
    }
    let word = u128::from_le_bytes(out);
    cpu.set_v_q(rd, if q { word } else { word & 0xFFFF_FFFF_FFFF_FFFF });
    Ok(Step::Continue)
}

fn exec_vector_umov(cpu: &mut Cpu, instr: u32) -> Result<Step, Fault> {
    let signed = bit(instr, 29) != 0;
    let imm5 = bits(instr, 20, 16);
    if imm5 == 0 {
        return Err(Fault::unsupported(0, instr, "invalid UMOV imm5"));
    }
    let size = imm5.trailing_zeros();
    let elem_bits = 8u32 << size;
    let index = imm5 >> (size + 1);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let raw = get_lane(cpu.get_v_q(rn), index, elem_bits);
    let value = if signed {
        sign_extend_bits(raw, elem_bits) as u64
    } else if elem_bits < 64 {
        raw & ((1u64 << elem_bits) - 1)
    } else {
        raw
    };
    cpu.set_x(rd, value);
    Ok(Step::Continue)
}

fn round_f32(v: f32, mode: u32) -> f32 {
    match mode {
        0 => v.round_ties_even(),
        1 => v.floor(),
        2 => v.ceil(),
        3 => v.trunc(),
        4 => v.round(),
        _ => v.round_ties_even(),
    }
}
fn round_f64(v: f64, mode: u32) -> f64 {
    match mode {
        0 => v.round_ties_even(),
        1 => v.floor(),
        2 => v.ceil(),
        3 => v.trunc(),
        4 => v.round(),
        _ => v.round_ties_even(),
    }
}

fn exec_scalar_fp_two_reg_misc(
    cpu: &mut Cpu,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let u = bit(instr, 29);
    let b23 = bit(instr, 23);
    let is_double = bit(instr, 22) != 0;
    let b16 = bit(instr, 16);
    let op4 = bits(instr, 15, 12);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    enum Op {
        Fabs,
        Fneg,
        Fsqrt,
        Frint(u32),
        FcvtInt { signed: bool, mode: u32 },
        IntToFp { signed: bool },
        FcmGt0,
        FcmGe0,
        FcmEq0,
        FcmLe0,
        FcmLt0,
    }
    let op = match (op4, b16, u, b23) {
        (0xf, 0, 0, _) => Op::Fabs,
        (0xf, 0, 1, _) => Op::Fneg,
        (0xf, 1, 1, _) => Op::Fsqrt,
        (0xC, 0, 0, _) => Op::FcmGt0,
        (0xC, 0, 1, _) => Op::FcmGe0,
        (0xD, 0, 0, _) => Op::FcmEq0,
        (0xD, 0, 1, _) => Op::FcmLe0,
        (0xE, 0, 0, _) => Op::FcmLt0,
        (8, 1, 0, 0) => Op::Frint(0),
        (9, 1, 0, 0) => Op::Frint(1),
        (8, 1, 0, 1) => Op::Frint(2),
        (9, 1, 0, 1) => Op::Frint(3),
        (8, 1, 1, 0) => Op::Frint(4),
        (9, 1, 1, _) => Op::Frint(0),
        (0xa, 1, _, 0) => Op::FcvtInt { signed: u == 0, mode: 0 },
        (0xa, 1, _, 1) => Op::FcvtInt { signed: u == 0, mode: 2 },
        (0xb, 1, _, 0) => Op::FcvtInt { signed: u == 0, mode: 1 },
        (0xb, 1, _, 1) => Op::FcvtInt { signed: u == 0, mode: 3 },
        (0xc, 1, _, 0) => Op::FcvtInt { signed: u == 0, mode: 4 },
        (0xd, 1, _, _) => Op::IntToFp { signed: u == 0 },
        _ => {
            return Err(Fault::unsupported(
                pc,
                instr,
                format!("unsupported scalar FP unary op4={op4:#x} U={u} b16={b16} b23={b23}"),
            ));
        }
    };
    if is_double {
        let x = cpu.get_v_d_f64(rn);
        let r: u64 = match op {
            Op::Fabs => x.abs().to_bits(),
            Op::Fneg => (-x).to_bits(),
            Op::Fsqrt => x.sqrt().to_bits(),
            Op::Frint(m) => round_f64(x, m).to_bits(),
            Op::FcvtInt { signed, mode } => {
                let r = round_f64(x, mode);
                if signed { (r as i64) as u64 } else { r as u64 }
            }
            Op::IntToFp { signed } => {
                let iv = cpu.get_v_d(rn);
                let f = if signed { (iv as i64) as f64 } else { iv as f64 };
                f.to_bits()
            }
            Op::FcmGt0 => if x > 0.0 { u64::MAX } else { 0 },
            Op::FcmGe0 => if x >= 0.0 { u64::MAX } else { 0 },
            Op::FcmEq0 => if x == 0.0 { u64::MAX } else { 0 },
            Op::FcmLe0 => if x <= 0.0 { u64::MAX } else { 0 },
            Op::FcmLt0 => if x < 0.0 { u64::MAX } else { 0 },
        };
        cpu.set_v_d(rd, r);
    } else {
        let x = cpu.get_v_s_f32(rn);
        let r: u32 = match op {
            Op::Fabs => x.abs().to_bits(),
            Op::Fneg => (-x).to_bits(),
            Op::Fsqrt => x.sqrt().to_bits(),
            Op::Frint(m) => round_f32(x, m).to_bits(),
            Op::FcvtInt { signed, mode } => {
                let r = round_f32(x, mode);
                if signed { r as i32 as u32 } else { r as u32 }
            }
            Op::IntToFp { signed } => {
                let iv = cpu.get_v_s(rn);
                let f = if signed { (iv as i32) as f32 } else { iv as f32 };
                f.to_bits()
            }
            Op::FcmGt0 => if x > 0.0 { u32::MAX } else { 0 },
            Op::FcmGe0 => if x >= 0.0 { u32::MAX } else { 0 },
            Op::FcmEq0 => if x == 0.0 { u32::MAX } else { 0 },
            Op::FcmLe0 => if x <= 0.0 { u32::MAX } else { 0 },
            Op::FcmLt0 => if x < 0.0 { u32::MAX } else { 0 },
        };
        cpu.set_v_s(rd, r);
    }
    Ok(Step::Continue)
}

fn exec_vector_fp_two_reg_misc(
    cpu: &mut Cpu,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let q = bit(instr, 30) != 0;
    let u = bit(instr, 29);
    let b23 = bit(instr, 23);
    let is_double = bit(instr, 22) != 0;
    let b16 = bit(instr, 16);
    let op4 = bits(instr, 15, 12);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let elem_bits = if is_double { 64u32 } else { 32u32 };
    let width_bits = if q { 128u32 } else { 64u32 };
    let lanes = width_bits / elem_bits;
    let a = cpu.get_v_q(rn);
    let mut out = 0u128;

    // Determine operation tag.
    enum Op {
        Fabs,
        Fneg,
        Fsqrt,
        Frint(u32),
        FcvtInt { signed: bool, mode: u32 },
        IntToFp { signed: bool },
        FcmGt0,
        FcmGe0,
        FcmEq0,
        FcmLe0,
        FcmLt0,
    }
    let op = match (op4, b16, u, b23) {
        (0xf, 0, 0, _) => Op::Fabs,
        (0xf, 0, 1, _) => Op::Fneg,
        (0xf, 1, 1, _) => Op::Fsqrt,
        (0xC, 0, 0, _) => Op::FcmGt0,
        (0xC, 0, 1, _) => Op::FcmGe0,
        (0xD, 0, 0, _) => Op::FcmEq0,
        (0xD, 0, 1, _) => Op::FcmLe0,
        (0xE, 0, 0, _) => Op::FcmLt0,
        (8, 1, 0, 0) => Op::Frint(0),
        (9, 1, 0, 0) => Op::Frint(1),
        (8, 1, 0, 1) => Op::Frint(2),
        (9, 1, 0, 1) => Op::Frint(3),
        (8, 1, 1, 0) => Op::Frint(4),
        (9, 1, 1, _) => Op::Frint(0),
        (0xa, 1, _, 0) => Op::FcvtInt { signed: u == 0, mode: 0 },
        (0xa, 1, _, 1) => Op::FcvtInt { signed: u == 0, mode: 2 },
        (0xb, 1, _, 0) => Op::FcvtInt { signed: u == 0, mode: 1 },
        (0xb, 1, _, 1) => Op::FcvtInt { signed: u == 0, mode: 3 },
        (0xc, 1, _, 0) => Op::FcvtInt { signed: u == 0, mode: 4 },
        (0xd, 1, _, _) => Op::IntToFp { signed: u == 0 },
        _ => {
            return Err(Fault::unsupported(
                pc,
                instr,
                format!("unsupported vector FP unary op4={op4:#x} U={u} b16={b16} b23={b23}"),
            ));
        }
    };

    for lane in 0..lanes {
        let res = if is_double {
            let x = f64::from_bits(get_lane(a, lane, 64));
            match op {
                Op::Fabs => x.abs().to_bits(),
                Op::Fneg => (-x).to_bits(),
                Op::Fsqrt => x.sqrt().to_bits(),
                Op::Frint(m) => round_f64(x, m).to_bits(),
                Op::FcvtInt { signed, mode } => {
                    let r = round_f64(x, mode);
                    if signed {
                        (r as i64) as u64
                    } else {
                        r as u64
                    }
                }
                Op::IntToFp { signed } => {
                    let iv = get_lane(a, lane, 64);
                    let f = if signed { (iv as i64) as f64 } else { iv as f64 };
                    f.to_bits()
                }
                Op::FcmGt0 => if x > 0.0 { u64::MAX } else { 0 },
                Op::FcmGe0 => if x >= 0.0 { u64::MAX } else { 0 },
                Op::FcmEq0 => if x == 0.0 { u64::MAX } else { 0 },
                Op::FcmLe0 => if x <= 0.0 { u64::MAX } else { 0 },
                Op::FcmLt0 => if x < 0.0 { u64::MAX } else { 0 },
            }
        } else {
            let x = f32::from_bits(get_lane(a, lane, 32) as u32);
            match op {
                Op::Fabs => x.abs().to_bits() as u64,
                Op::Fneg => (-x).to_bits() as u64,
                Op::Fsqrt => x.sqrt().to_bits() as u64,
                Op::Frint(m) => round_f32(x, m).to_bits() as u64,
                Op::FcvtInt { signed, mode } => {
                    let r = round_f32(x, mode);
                    if signed {
                        ((r as i32) as u32) as u64
                    } else {
                        (r as u32) as u64
                    }
                }
                Op::IntToFp { signed } => {
                    let iv = get_lane(a, lane, 32);
                    let f = if signed { (iv as u32 as i32) as f32 } else { (iv as u32) as f32 };
                    f.to_bits() as u64
                }
                Op::FcmGt0 => if x > 0.0 { 0xFFFF_FFFF } else { 0 },
                Op::FcmGe0 => if x >= 0.0 { 0xFFFF_FFFF } else { 0 },
                Op::FcmEq0 => if x == 0.0 { 0xFFFF_FFFF } else { 0 },
                Op::FcmLe0 => if x <= 0.0 { 0xFFFF_FFFF } else { 0 },
                Op::FcmLt0 => if x < 0.0 { 0xFFFF_FFFF } else { 0 },
            }
        };
        set_lane(&mut out, lane, elem_bits, res);
    }
    cpu.set_v_q(rd, out);
    Ok(Step::Continue)
}

fn exec_vector_two_reg_misc(
    cpu: &mut Cpu,
    pc: u64,
    instr: u32,
) -> Option<Result<Step, Fault>> {
    if (instr & 0x9F20_0C00) != 0x0E20_0800 {
        return None;
    }
    let q = bit(instr, 30) != 0;
    let u = bit(instr, 29);
    let size = bits(instr, 23, 22);
    let opcode = bits(instr, 16, 12);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let width_bits = if q { 128u32 } else { 64u32 };
    
    let a = cpu.get_v_q(rn);
    // Integer vector reductions (SMAXV/UMAXV at opcode 0x0A, SMINV/UMINV at 0x1A).
    if bit(instr, 20) != 0 && (opcode == 0x0A || opcode == 0x1A) {
        let elem_bits = 8u32 << size;
        let lanes = width_bits / elem_bits;
        let mask = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
        let first = get_lane(a, 0, elem_bits);
        let mut acc = first;
        for lane in 1..lanes {
            let v = get_lane(a, lane, elem_bits);
            let take = if opcode == 0x0A {
                // MAXV
                if u == 0 { (sign_extend_bits(v, elem_bits) as i64) > (sign_extend_bits(acc, elem_bits) as i64) }
                else { v > acc }
            } else {
                // MINV
                if u == 0 { (sign_extend_bits(v, elem_bits) as i64) < (sign_extend_bits(acc, elem_bits) as i64) }
                else { v < acc }
            };
            if take { acc = v; }
        }
        cpu.set_v_q(rd, (acc & mask) as u128);
        return Some(Ok(Step::Continue));
    }
    match opcode {
        0x00 => {
            // REV64 (U=0) / REV32 (U=1): reverse elements within each 64/32-bit block.
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let block_bits = if u == 0 { 64 } else { 32 };
            if elem_bits >= block_bits {
                return None;
            }
            let block_lanes = block_bits / elem_bits;
            let mut out = 0u128;
            for lane in 0..lanes {
                let base = (lane / block_lanes) * block_lanes;
                let src = base + (block_lanes - 1 - (lane % block_lanes));
                let v = get_lane(a, src, elem_bits);
                set_lane(&mut out, lane, elem_bits, v);
            }
            cpu.set_v_q(rd, out);
            Some(Ok(Step::Continue))
        }
        0x01 if u == 0 && size == 0 => {
            // REV16 (bytes): swap adjacent bytes.
            let lanes = width_bits / 8;
            let mut out = 0u128;
            for lane in 0..lanes {
                let src = lane ^ 1;
                let v = get_lane(a, src, 8);
                set_lane(&mut out, lane, 8, v);
            }
            cpu.set_v_q(rd, out);
            Some(Ok(Step::Continue))
        }
        0x05 => {
            // CNT (U=0, size=00) / NOT (U=1, size=00) / RBIT (U=1, size=01)
            let width_mask = if q { u128::MAX } else { 0xFFFF_FFFF_FFFF_FFFFu128 };
            let nbytes = width_bits / 8;
            if u == 0 {
                let mut out = 0u128;
                for i in 0..nbytes {
                    let byte = get_lane(a, i, 8) as u8;
                    set_lane(&mut out, i, 8, byte.count_ones() as u64);
                }
                cpu.set_v_q(rd, out);
            } else if size == 1 {
                let mut out = 0u128;
                for i in 0..nbytes {
                    let byte = get_lane(a, i, 8) as u8;
                    set_lane(&mut out, i, 8, byte.reverse_bits() as u64);
                }
                cpu.set_v_q(rd, out);
            } else {
                cpu.set_v_q(rd, (!a) & width_mask);
            }
            Some(Ok(Step::Continue))
        }
        0x1B => {
            // ADDV: sum all lanes into the lowest element.
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
            let mut sum = 0u64;
            for lane in 0..lanes {
                sum = sum.wrapping_add(get_lane(a, lane, elem_bits));
            }
            cpu.set_v_q(rd, (sum & mask) as u128);
            Some(Ok(Step::Continue))
        }
        0x09 => {
            // CMEQ Vd, Vn, #0 (and U form equivalents for zero compare).
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let hit = if u == 0 { x == 0 } else { (sign_extend_bits(x, elem_bits) as i64) <= 0 };
                set_lane(&mut out, lane, elem_bits, if hit { mask } else { 0 });
            }
            cpu.set_v_q(rd, out);
            Some(Ok(Step::Continue))
        }
        0x0A => {
            // CMLT #0 (U=0) / CMGE #0 variants
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let sx = sign_extend_bits(x, elem_bits) as i64;
                let hit = if u == 0 { sx < 0 } else { sx >= 0 };
                set_lane(&mut out, lane, elem_bits, if hit { mask } else { 0 });
            }
            cpu.set_v_q(rd, out);
            Some(Ok(Step::Continue))
        }
        0x12 | 0x14 => {
            // XTN/XTN2 (U=0, 0x12), SQXTUN/SQXTUN2 (U=1, 0x12),
            // SQXTN/SQXTN2 (U=0, 0x14), UQXTN/UQXTN2 (U=1, 0x14).
            if size >= 3 {
                return Some(Err(Fault::unsupported(pc, instr, "XTN/SQXTN size 3 unsupported")));
            }
            let dst_bits = 8u32 << size;
            let src_bits = dst_bits * 2;
            let lanes = 128 / src_bits;
            let mut out = if q { cpu.get_v_q(rd) & u64::MAX as u128 } else { 0u128 };
            let dst_offset = if q { lanes } else { 0 };
            let dst_smax = (1i128 << (dst_bits - 1)) - 1;
            let dst_smin = -(1i128 << (dst_bits - 1));
            let dst_umax = (1u128 << dst_bits) - 1;
            let dst_mask = (1u64 << dst_bits) - 1;
            for lane in 0..lanes {
                let x = get_lane(a, lane, src_bits);
                let r = match (opcode, u) {
                    (0x12, 0) => x & dst_mask, // XTN
                    (0x12, 1) => {
                        // SQXTUN: signed source -> unsigned narrow, saturating
                        let sx = sign_extend_bits(x, src_bits) as i64 as i128;
                        sx.clamp(0, dst_umax as i128) as u64
                    }
                    (0x14, 0) => {
                        // SQXTN: signed source -> signed narrow, saturating
                        let sx = sign_extend_bits(x, src_bits) as i64 as i128;
                        (sx.clamp(dst_smin, dst_smax) as i64 as u64) & dst_mask
                    }
                    (0x14, 1) => {
                        // UQXTN: unsigned source -> unsigned narrow, saturating
                        (x as u128).min(dst_umax) as u64
                    }
                    _ => unreachable!(),
                };
                set_lane(&mut out, dst_offset + lane, dst_bits, r);
            }
            cpu.set_v_q(rd, out);
            Some(Ok(Step::Continue))
        }
        0x0B => {
            // ABS (U=0) / NEG (U=1)
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let r = if opcode == 0x0B && u == 0 {
                    let sx = sign_extend_bits(x, elem_bits) as i64;
                    sx.wrapping_abs() as u64
                } else {
                    (0u64).wrapping_sub(x)
                };
                set_lane(&mut out, lane, elem_bits, r);
            }
            cpu.set_v_q(rd, out);
            Some(Ok(Step::Continue))
        }
        _ => None,
    }
}

fn exec_scalar_three_same_int(
    cpu: &mut Cpu,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let u = bit(instr, 29);
    let size = bits(instr, 23, 22);
    let rm = bits(instr, 20, 16);
    let opcode = bits(instr, 15, 11);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let elem_bits = 8u32 << size;
    let mask: u64 = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
    let x = get_lane(cpu.get_v_q(rn), 0, elem_bits) & mask;
    let y = get_lane(cpu.get_v_q(rm), 0, elem_bits) & mask;
    let acc = get_lane(cpu.get_v_q(rd), 0, elem_bits) & mask;
    let sx = sign_extend_bits(x, elem_bits);
    let sy = sign_extend_bits(y, elem_bits);
    let res: u64 = match opcode {
        6 => {
            let hit = if u == 0 { sx > sy } else { x > y };
            if hit { mask } else { 0 }
        }
        7 => {
            let hit = if u == 0 { sx >= sy } else { x >= y };
            if hit { mask } else { 0 }
        }
        8 => {
            // SSHL (U=0) / USHL (U=1), single lane.
            let count = (y & 0xff) as u8 as i8 as i32;
            if count >= 0 {
                if count as u32 >= elem_bits { 0 } else { (x << count) & mask }
            } else {
                let sh = (-count) as u32;
                if sh >= elem_bits {
                    if u == 0 && (x >> (elem_bits - 1)) & 1 == 1 { mask } else { 0 }
                } else if u == 0 {
                    ((sx) >> sh) as u64 & mask
                } else {
                    x >> sh
                }
            }
        }
        12 => if (u == 0 && sx >= sy) || (u == 1 && x >= y) { x } else { y },
        13 => if (u == 0 && sx <= sy) || (u == 1 && x <= y) { x } else { y },
        14 | 15 => {
            let diff = if u == 0 {
                (sx as i64).wrapping_sub(sy as i64).unsigned_abs()
            } else if x >= y {
                x - y
            } else {
                y - x
            };
            if opcode == 15 { acc.wrapping_add(diff) & mask } else { diff & mask }
        }
        16 => {
            if u == 0 { x.wrapping_add(y) & mask } else { x.wrapping_sub(y) & mask }
        }
        17 => {
            let hit = if u == 0 { (x & y) != 0 } else { x == y };
            if hit { mask } else { 0 }
        }
        18 => {
            if size >= 3 {
                return Err(Fault::unsupported(pc, instr, "scalar MLA/MLS does not support 64-bit elements"));
            }
            let prod = x.wrapping_mul(y) & mask;
            if u == 0 { acc.wrapping_add(prod) & mask } else { acc.wrapping_sub(prod) & mask }
        }
        19 => {
            if u != 0 || size >= 3 {
                return Err(Fault::unsupported(pc, instr, "unsupported scalar MUL encoding"));
            }
            x.wrapping_mul(y) & mask
        }
        _ => return Err(Fault::unsupported(pc, instr, format!("unsupported scalar integer three-same opcode={opcode} U={u} size={size}"))),
    };
    cpu.set_v_q(rd, (res & mask) as u128);
    Ok(Step::Continue)
}

fn exec_scalar_three_same_fp(
    cpu: &mut Cpu,
    pc: u64,
    instr: u32,
) -> Result<Step, Fault> {
    let u = bit(instr, 29);
    let a_sel = bit(instr, 23);
    let is_double = bit(instr, 22) != 0;
    let rm = bits(instr, 20, 16);
    let opcode = bits(instr, 15, 11);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    if is_double {
        let x = cpu.get_v_d_f64(rn);
        let y = cpu.get_v_d_f64(rm);
        let acc = cpu.get_v_d_f64(rd);
        let bits_out: u64 = match (opcode, u, a_sel) {
            (24, 0, 0) => nan_max(x, y).to_bits(),
            (24, 0, 1) => nan_min(x, y).to_bits(),
            (30, 0, 0) => x.max(y).to_bits(),
            (30, 0, 1) => x.min(y).to_bits(),
            (25, 0, 0) => x.mul_add(y, acc).to_bits(),
            (25, 0, 1) => (-x).mul_add(y, acc).to_bits(),
            (26, 0, 0) => (x + y).to_bits(),
            (26, 0, 1) => (x - y).to_bits(),
            (26, 1, 1) => (x - y).abs().to_bits(),
            (27, _, _) => (x * y).to_bits(),
            (28, 0, 0) => if x == y { u64::MAX } else { 0 },
            (28, 1, 0) => if x >= y { u64::MAX } else { 0 },
            (28, 1, 1) => if x > y { u64::MAX } else { 0 },
            (31, 1, _) => (x / y).to_bits(),
            (31, 0, 0) => (2.0 - x * y).to_bits(),
            (31, 0, 1) => ((3.0 - x * y) / 2.0).to_bits(),
            _ => return Err(Fault::unsupported(pc, instr, format!("unsupported scalar FP three-same opcode={opcode} U={u} a={a_sel}"))),
        };
        cpu.set_v_d(rd, bits_out);
    } else {
        let x = cpu.get_v_s_f32(rn);
        let y = cpu.get_v_s_f32(rm);
        let acc = cpu.get_v_s_f32(rd);
        let bits_out: u32 = match (opcode, u, a_sel) {
            (24, 0, 0) => nan_maxf(x, y).to_bits(),
            (24, 0, 1) => nan_minf(x, y).to_bits(),
            (30, 0, 0) => x.max(y).to_bits(),
            (30, 0, 1) => x.min(y).to_bits(),
            (25, 0, 0) => x.mul_add(y, acc).to_bits(),
            (25, 0, 1) => (-x).mul_add(y, acc).to_bits(),
            (26, 0, 0) => (x + y).to_bits(),
            (26, 0, 1) => (x - y).to_bits(),
            (26, 1, 1) => (x - y).abs().to_bits(),
            (27, _, _) => (x * y).to_bits(),
            (28, 0, 0) => if x == y { u32::MAX } else { 0 },
            (28, 1, 0) => if x >= y { u32::MAX } else { 0 },
            (28, 1, 1) => if x > y { u32::MAX } else { 0 },
            (31, 1, _) => (x / y).to_bits(),
            (31, 0, 0) => (2.0 - x * y).to_bits(),
            (31, 0, 1) => ((3.0 - x * y) / 2.0).to_bits(),
            _ => return Err(Fault::unsupported(pc, instr, format!("unsupported scalar FP three-same opcode={opcode} U={u} a={a_sel}"))),
        };
        cpu.set_v_s(rd, bits_out);
    }
    Ok(Step::Continue)
}

fn exec_vector_three_same(
    cpu: &mut Cpu,
    pc: u64,
    instr: u32,
) -> Option<Result<Step, Fault>> {
    if (instr & 0x9F20_0400) != 0x0E20_0400 {
        return None;
    }
    let q = bit(instr, 30) != 0;
    let u = bit(instr, 29);
    let size = bits(instr, 23, 22);
    let rm = bits(instr, 20, 16);
    let opcode = bits(instr, 15, 11);
    let rn = bits(instr, 9, 5);
    let rd = bits(instr, 4, 0);
    let width_bits = if q { 128u32 } else { 64u32 };
    let width_mask = if q {
        u128::MAX
    } else {
        0xFFFF_FFFF_FFFF_FFFFu128
    };
    let a = cpu.get_v_q(rn);
    let b = cpu.get_v_q(rm);
    let d = cpu.get_v_q(rd);

    match opcode {
        3 => {
            // Logical (vector): AND/BIC/ORR/ORN/EOR/BSL/BIT/BIF.
            let res = match (u, size) {
                (0, 0) => a & b,                       // AND
                (0, 1) => a & !b,                      // BIC
                (0, 2) => a | b,                       // ORR
                (0, 3) => a | !b,                      // ORN
                (1, 0) => a ^ b,                       // EOR
                (1, 1) => (a & d) | (b & !d),          // BSL
                (1, 2) => (d & !b) | (a & b),          // BIT
                (1, 3) => (d & b) | (a & !b),          // BIF
                _ => unreachable!(),
            };
            cpu.set_v_q(rd, res & width_mask);
            Some(Ok(Step::Continue))
        }
        16 => {
            // ADD / SUB (integer vector)
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = if elem_bits == 64 {
                u64::MAX
            } else {
                (1u64 << elem_bits) - 1
            };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let y = get_lane(b, lane, elem_bits);
                let r = if u == 0 {
                    x.wrapping_add(y) & mask
                } else {
                    x.wrapping_sub(y) & mask
                };
                set_lane(&mut out, lane, elem_bits, r);
            }
            cpu.set_v_q(rd, out & width_mask);
            Some(Ok(Step::Continue))
        }
        6 | 7 => {
            // CMGT/CMHI (6) and CMGE/CMHS (7), vector compare per lane.
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let y = get_lane(b, lane, elem_bits);
                let true_lane = match (opcode, u) {
                    (6, 0) => (sign_extend_bits(x, elem_bits) as i64) > (sign_extend_bits(y, elem_bits) as i64),
                    (6, 1) => x > y,
                    (7, 0) => (sign_extend_bits(x, elem_bits) as i64) >= (sign_extend_bits(y, elem_bits) as i64),
                    (7, 1) => x >= y,
                    _ => false,
                };
                set_lane(&mut out, lane, elem_bits, if true_lane { mask } else { 0 });
            }
            cpu.set_v_q(rd, out & width_mask);
            Some(Ok(Step::Continue))
        }
        8 => {
            // SSHL (U=0) / USHL (U=1): per-lane variable shift by signed low byte.
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits) & mask;
                let raw_count = (get_lane(b, lane, elem_bits) & 0xff) as u8 as i8;
                let count = raw_count as i32;
                let r = if count >= 0 {
                    if count as u32 >= elem_bits { 0 } else { (x << count) & mask }
                } else {
                    let sh = (-count) as u32;
                    if sh >= elem_bits {
                        if u == 0 && (x >> (elem_bits - 1)) & 1 == 1 { mask } else { 0 }
                    } else if u == 0 {
                        ((sign_extend_bits(x, elem_bits) as i64) >> sh) as u64 & mask
                    } else {
                        x >> sh
                    }
                };
                set_lane(&mut out, lane, elem_bits, r);
            }
            cpu.set_v_q(rd, out & width_mask);
            Some(Ok(Step::Continue))
        }
        12 | 13 => {
            // SMAX/UMAX (12), SMIN/UMIN (13)
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let y = get_lane(b, lane, elem_bits);
                let pick_x = match (opcode, u) {
                    (12, 0) => (sign_extend_bits(x, elem_bits) as i64) >= (sign_extend_bits(y, elem_bits) as i64),
                    (12, 1) => x >= y,
                    (13, 0) => (sign_extend_bits(x, elem_bits) as i64) <= (sign_extend_bits(y, elem_bits) as i64),
                    (13, 1) => x <= y,
                    _ => false,
                };
                set_lane(&mut out, lane, elem_bits, if pick_x { x } else { y });
            }
            cpu.set_v_q(rd, out & width_mask);
            Some(Ok(Step::Continue))
        }
        14 | 15 => {
            // SABD/UABD (14), SABA/UABA (15)
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let y = get_lane(b, lane, elem_bits);
                let diff = if u == 0 {
                    (sign_extend_bits(x, elem_bits) as i64).wrapping_sub(sign_extend_bits(y, elem_bits) as i64).unsigned_abs()
                } else if x >= y { x - y } else { y - x };
                let value = if opcode == 15 {
                    get_lane(d, lane, elem_bits).wrapping_add(diff) & mask
                } else {
                    diff & mask
                };
                set_lane(&mut out, lane, elem_bits, value);
            }
            cpu.set_v_q(rd, out & width_mask);
            Some(Ok(Step::Continue))
        }
        17 => {
            // CMTST (U=0): (a & b) != 0; CMEQ (U=1): a == b, per lane.
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = if elem_bits == 64 { u64::MAX } else { (1u64 << elem_bits) - 1 };
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let y = get_lane(b, lane, elem_bits);
                let hit = if u == 0 { (x & y) != 0 } else { x == y };
                set_lane(&mut out, lane, elem_bits, if hit { mask } else { 0 });
            }
            cpu.set_v_q(rd, out & width_mask);
            Some(Ok(Step::Continue))
        }
        18 => {
            // MLA / MLS
            if size >= 3 {
                return Some(Err(Fault::unsupported(
                    pc,
                    instr,
                    "MLA/MLS does not support 64-bit elements",
                )));
            }
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = (1u64 << elem_bits) - 1;
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let y = get_lane(b, lane, elem_bits);
                let acc = get_lane(d, lane, elem_bits);
                let prod = x.wrapping_mul(y) & mask;
                let r = if u == 0 {
                    acc.wrapping_add(prod) & mask
                } else {
                    acc.wrapping_sub(prod) & mask
                };
                set_lane(&mut out, lane, elem_bits, r);
            }
            cpu.set_v_q(rd, out & width_mask);
            Some(Ok(Step::Continue))
        }
        19 => {
            // MUL (integer vector)
            if u != 0 || size >= 3 {
                return Some(Err(Fault::unsupported(
                    pc,
                    instr,
                    "unsupported vector MUL encoding",
                )));
            }
            let elem_bits = 8u32 << size;
            let lanes = width_bits / elem_bits;
            let mask = (1u64 << elem_bits) - 1;
            let mut out = 0u128;
            for lane in 0..lanes {
                let x = get_lane(a, lane, elem_bits);
                let y = get_lane(b, lane, elem_bits);
                let r = x.wrapping_mul(y) & mask;
                set_lane(&mut out, lane, elem_bits, r);
            }
            cpu.set_v_q(rd, out & width_mask);
            Some(Ok(Step::Continue))
        }
        24 | 25 | 26 | 27 | 28 | 30 | 31 => {
            // Vector FP: FMAXNM/FMINNM (24), FMLA/FMLS (25), FADD/FSUB/FABD (26),
            // FMUL (27), FMAX/FMIN (30). In the FP encoding bit23 is the operation
            // selector `a` and bit22 is the element-size bit (0=S, 1=D).
            let a_sel = bit(instr, 23);
            let sz = bit(instr, 22);
            let is_double = sz == 1;
            let elem_bits = if is_double { 64u32 } else { 32u32 };
            let lanes = width_bits / elem_bits;
            let mut out = 0u128;
            for lane in 0..lanes {
                if opcode == 28 {
                    // FP compare (vector): FCMEQ (U=0,a=0), FCMGE (U=1,a=0), FCMGT (U=1,a=1).
                    let hit = if is_double {
                        let x = f64::from_bits(get_lane(a, lane, 64));
                        let y = f64::from_bits(get_lane(b, lane, 64));
                        match (u, a_sel) {
                            (0, 0) => x == y,
                            (1, 0) => x >= y,
                            (1, 1) => x > y,
                            _ => return Some(Err(Fault::unsupported(pc, instr, format!("unsupported vector FP compare U={u} a={a_sel}")))),
                        }
                    } else {
                        let x = f32::from_bits(get_lane(a, lane, 32) as u32);
                        let y = f32::from_bits(get_lane(b, lane, 32) as u32);
                        match (u, a_sel) {
                            (0, 0) => x == y,
                            (1, 0) => x >= y,
                            (1, 1) => x > y,
                            _ => return Some(Err(Fault::unsupported(pc, instr, format!("unsupported vector FP compare U={u} a={a_sel}")))),
                        }
                    };
                    let mask = if elem_bits == 64 { u64::MAX } else { 0xFFFF_FFFF };
                    set_lane(&mut out, lane, elem_bits, if hit { mask } else { 0 });
                    continue;
                }
                // FADDP (vector): pairwise-add lanes from both sources.
                let src_lane = if opcode == 26 && u == 1 && a_sel == 0 {
                    let half = lanes / 2;
                    if lane < half { 2 * lane } else { 2 * (lane - half) + 1 }
                } else {
                    lane
                };
                let va = get_lane(a, src_lane, elem_bits);
                let vb = get_lane(b, src_lane, elem_bits);
                let vd = get_lane(d, lane, elem_bits);
                let res_bits = if is_double {
                    let x = f64::from_bits(va);
                    let y = f64::from_bits(vb);
                    let acc = f64::from_bits(vd);
                    let r = match (opcode, u, a_sel) {
                        (24, 0, 0) => nan_max(x, y),
                        (24, 0, 1) => nan_min(x, y),
                        (30, 0, 0) => x.max(y),
                        (30, 0, 1) => x.min(y),
                        (25, 0, 0) => x.mul_add(y, acc),
                        (25, 0, 1) => (-x).mul_add(y, acc),
                        (26, 0, 0) => x + y,
                        (26, 0, 1) => x - y,
                        (26, 1, 0) => x + y,
                        (26, 1, 1) => (x - y).abs(),
                        (27, _, _) => x * y,
                        (31, 1, _) => x / y,
                        (31, 0, 0) => 2.0 - x * y,
                        (31, 0, 1) => (3.0 - x * y) / 2.0,
                        _ => return Some(Err(Fault::unsupported(
                            pc, instr,
                            format!("unsupported vector FP encoding opcode={opcode} U={u} a={a_sel}"),
                        ))),
                    };
                    r.to_bits()
                } else {
                    let x = f32::from_bits(va as u32);
                    let y = f32::from_bits(vb as u32);
                    let acc = f32::from_bits(vd as u32);
                    let r = match (opcode, u, a_sel) {
                        (24, 0, 0) => nan_maxf(x, y),
                        (24, 0, 1) => nan_minf(x, y),
                        (30, 0, 0) => x.max(y),
                        (30, 0, 1) => x.min(y),
                        (25, 0, 0) => x.mul_add(y, acc),
                        (25, 0, 1) => (-x).mul_add(y, acc),
                        (26, 0, 0) => x + y,
                        (26, 0, 1) => x - y,
                        (26, 1, 0) => x + y,
                        (26, 1, 1) => (x - y).abs(),
                        (27, _, _) => x * y,
                        (31, 1, _) => x / y,
                        (31, 0, 0) => 2.0 - x * y,
                        (31, 0, 1) => (3.0 - x * y) / 2.0,
                        _ => return Some(Err(Fault::unsupported(
                            pc, instr,
                            format!("unsupported vector FP encoding opcode={opcode} U={u} a={a_sel}"),
                        ))),
                    };
                    r.to_bits() as u64
                };
                set_lane(&mut out, lane, elem_bits, res_bits);
            }
            cpu.set_v_q(rd, out & width_mask);
            Some(Ok(Step::Continue))
        }
        _ => Some(Err(Fault::unsupported(
            pc,
            instr,
            format!("unsupported SIMD three-same opcode {opcode:#x} (U={u}, size={size})"),
        ))),
    }
}

fn exec_fp_simd(
    cpu: &mut Cpu,
    mem: &mut GuestMemory,
    pc: u64,
    instr: u32,
) -> Option<Result<Step, Fault>> {
    if let Some(res) = exec_fp_scalar(cpu, mem, pc, instr) {
        return Some(res);
    }
    // AdvSIMD load/store multiple structures (LD1/ST1 ... LD4/ST4 whole registers).
    if (instr & 0xBF00_0000) == 0x0C00_0000 {
        return Some(exec_vector_multi_structure(cpu, mem, pc, instr));
    }
    // AdvSIMD load/store single structure (ST1/LD1 one lane, LD1R replicate).
    if (instr & 0xBF00_0000) == 0x0D00_0000 {
        return Some(exec_vector_single_lane(cpu, mem, pc, instr));
    }
    // Floating-point scalar by element (FMUL/FMLA/FMLS scalar, by lane).
    if (instr & 0xDF00_0400) == 0x5F00_0000 {
        return Some(exec_scalar_by_element_fp(cpu, pc, instr));
    }
    // AdvSIMD vector by element (FMUL/FMLA/FMLS by lane).
    if (instr & 0x9F00_0400) == 0x0F00_0000 {
        return Some(match exec_vector_by_element(cpu, pc, instr) {
            Some(r) => r,
            None => Err(Fault::unsupported(pc, instr, "invalid SIMD vector-by-element instruction")),
        });
    }
    // AdvSIMD shift by immediate (SHL, SSHLL/USHLL/UXTL, ...).
    if (instr & 0x9F00_0400) == 0x0F00_0400 && ((instr >> 19) & 0xF) != 0 {
        return Some(match exec_vector_shift_immediate(cpu, pc, instr) {
            Some(r) => r,
            None => Err(Fault::unsupported(pc, instr, "unsupported SIMD shift-immediate encoding")),
        });
    }
    // Scalar DUP (element): copy one vector element to a scalar FP register.
    if (instr & 0xFFE0_FC00) == 0x5E00_0400 {
        return Some(exec_scalar_dup_element(cpu, instr));
    }
    // Scalar AdvSIMD pairwise FP (FADDP, FMAXNMP, FMINNMP, FMAXP, FMINP).
    if (instr & 0xFF3F_CC00) == 0x7E30_C800 {
        let sz = (instr >> 22) & 1;
        let op = (instr >> 23) & 1; // 0 = max/add, 1 = min
        let opcode = (instr >> 12) & 0xF; // 0xC = maxnmp/minnmp, 0xD = addp, 0xF = maxp/minp
        let rn = (instr >> 5) & 0x1F;
        let rd = instr & 0x1F;
        let q = cpu.get_v_q(rn);
        if sz == 0 {
            let a = f32::from_bits(q as u32);
            let b = f32::from_bits((q >> 32) as u32);
            let res = match (op, opcode) {
                (0, 0xD) => a + b,
                (0, 0xC) => if a.is_nan() { b } else if b.is_nan() { a } else { a.max(b) },
                (1, 0xC) => if a.is_nan() { b } else if b.is_nan() { a } else { a.min(b) },
                (0, 0xF) => a.max(b),
                (1, 0xF) => a.min(b),
                _ => return Some(Err(Fault::unsupported(pc, instr, "unsupported scalar pairwise FP op"))),
            };
            cpu.set_v_s(rd, res.to_bits());
        } else {
            let a = f64::from_bits(q as u64);
            let b = f64::from_bits((q >> 64) as u64);
            let res = match (op, opcode) {
                (0, 0xD) => a + b,
                (0, 0xC) => if a.is_nan() { b } else if b.is_nan() { a } else { a.max(b) },
                (1, 0xC) => if a.is_nan() { b } else if b.is_nan() { a } else { a.min(b) },
                (0, 0xF) => a.max(b),
                (1, 0xF) => a.min(b),
                _ => return Some(Err(Fault::unsupported(pc, instr, "unsupported scalar pairwise FP op"))),
            };
            cpu.set_v_d(rd, res.to_bits());
        }
        return Some(Ok(Step::Continue));
    }
    // UMOV/SMOV: vector element to general register (bit29 = signed,
    // bit30 = Q, set only for 64-bit D elements).
    if (instr & 0x9FE0_FC00) == 0x0E00_3C00 {
        return Some(exec_vector_umov(cpu, instr));
    }
    // INS (general): move general register into a vector element.
    if (instr & 0xBFE0_FC00) == 0x0E00_1C00 {
        return Some(exec_vector_ins_general(cpu, instr));
    }
    // INS (element): copy one vector element to another.
    if (instr & 0xFFE0_0C00) == 0x6E00_0400 {
        return Some(exec_vector_ins_element(cpu, instr));
    }
    // AdvSIMD permute (ZIP1/ZIP2/UZP1/UZP2/TRN1/TRN2).
    if (instr & 0xBF20_0C00) == 0x0E00_0800 {
        return Some(exec_vector_permute(cpu, pc, instr));
    }
    // AdvSIMD TBL/TBX (table lookup).
    if (instr & 0xBF80_0C00) == 0x0E00_0000 {
        return Some(exec_vector_tbl(cpu, instr));
    }
    // EXT: extract bytes from the concatenation of two vectors.
    // Encoding: 0 Q 101110 000 Rm 0 imm4 0 Rn Rd (bit 11 is part of imm4!).
    if (instr & 0xBFE0_8400) == 0x2E00_0000 {
        return Some(exec_vector_ext(cpu, instr));
    }
    // AdvSIMD modified immediate and copy instructions.
    if (instr & 0x9FF8_0400) == 0x0F00_0400 {
        return Some(match exec_vector_modified_immediate(cpu, instr) {
            Some(true) => Ok(Step::Continue),
            Some(false) => Err(Fault::unsupported(pc, instr, "unsupported vector modified immediate encoding")),
            None => Err(Fault::unsupported(pc, instr, "invalid vector modified immediate")),
        });
    }
    let copy_key = instr & 0xBFE0_FC00;
    if copy_key == 0x0E00_0C00 || copy_key == 0x0E00_0400 {
        return Some(match exec_vector_copy(cpu, instr) {
            Some(true) => Ok(Step::Continue),
            _ => Err(Fault::unsupported(pc, instr, "invalid SIMD DUP encoding")),
        });
    }
    // AdvSIMD scalar floating-point two-register misc (SCVTF/FCVTZ to scalar, etc.).
    if (instr & 0x9F3E_0C00) == 0x1E20_0800
        && bit(instr, 21) != 0
        && bits(instr, 20, 17) == 0
        && bits(instr, 11, 10) == 2
        && ((bit(instr, 16) == 0 && bits(instr, 15, 12) == 0xf)
            || (bit(instr, 16) == 0 && matches!(bits(instr, 15, 12), 0xC | 0xD | 0xE))
            || (bit(instr, 16) == 1 && bits(instr, 15, 12) >= 8))
    {
        return Some(exec_scalar_fp_two_reg_misc(cpu, pc, instr));
    }
    // AdvSIMD floating-point two-register misc (ABS/NEG/SQRT/FRINT/FCVT/SCVTF).
    if (instr & 0x9F3E_0C00) == 0x0E20_0800
        && bit(instr, 21) != 0
        && bits(instr, 20, 17) == 0
        && bits(instr, 11, 10) == 2
        && ((bit(instr, 16) == 0 && bits(instr, 15, 12) == 0xf)
            || (bit(instr, 16) == 0 && matches!(bits(instr, 15, 12), 0xC | 0xD | 0xE))
            || (bit(instr, 16) == 1 && bits(instr, 15, 12) >= 8))
    {
        return Some(exec_vector_fp_two_reg_misc(cpu, pc, instr));
    }
    // AdvSIMD FCVTL/FCVTL2 (f16->f32 / f32->f64) and FCVTN/FCVTN2 (f64->f32).
    if (instr & 0xBFBF_FC00) == 0x0E21_7800 {
        let q = bit(instr, 30) != 0;
        let sz = bit(instr, 22);
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let src = cpu.get_v_q(rn);
        let mut out = 0u128;
        if sz == 1 {
            // f32 -> f64 (2 lanes)
            let base = if q { 2u32 } else { 0u32 };
            for lane in 0..2u32 {
                let s = f32::from_bits(get_lane(src, base + lane, 32) as u32);
                set_lane(&mut out, lane, 64, (s as f64).to_bits());
            }
        } else {
            // f16 -> f32 (4 lanes)
            let base = if q { 4u32 } else { 0u32 };
            for lane in 0..4u32 {
                let h = get_lane(src, base + lane, 16) as u16;
                let sign = ((h >> 15) as u32) << 31;
                let exp = ((h >> 10) & 0x1F) as u32;
                let frac = (h & 0x3FF) as u32;
                let f32_bits = if exp == 0 {
                    if frac == 0 {
                        sign
                    } else {
                        let mut m = frac;
                        let mut e = -14i32;
                        while (m & 0x400) == 0 { m <<= 1; e -= 1; }
                        m &= 0x3FF;
                        sign | (((e + 127) as u32) << 23) | (m << 13)
                    }
                } else if exp == 31 {
                    sign | 0x7F80_0000 | (frac << 13)
                } else {
                    sign | ((exp + 112) << 23) | (frac << 13)
                };
                set_lane(&mut out, lane, 32, f32_bits as u64);
            }
        }
        cpu.set_v_q(rd, out);
        return Some(Ok(Step::Continue));
    }
    if (instr & 0xBFBF_FC00) == 0x0E21_6800 && bit(instr, 22) == 1 {
        let q = bit(instr, 30) != 0;
        let rn = bits(instr, 9, 5);
        let rd = bits(instr, 4, 0);
        let src = cpu.get_v_q(rn);
        let mut out = if q { cpu.get_v_q(rd) } else { 0u128 };
        let base = if q { 2u32 } else { 0u32 };
        for lane in 0..2u32 {
            let d = f64::from_bits(get_lane(src, lane, 64));
            set_lane(&mut out, base + lane, 32, (d as f32).to_bits() as u64);
        }
        cpu.set_v_q(rd, out);
        return Some(Ok(Step::Continue));
    }
    if (instr & 0x9F20_0C00) == 0x0E20_0800 {
        return Some(match exec_vector_two_reg_misc(cpu, pc, instr) {
            Some(r) => r,
            None => Err(Fault::unsupported(pc, instr, "invalid SIMD two-register misc instruction")),
        });
    }
    // AdvSIMD scalar three-same: FP opcodes (>=24) vs integer opcodes (<24).
    if (instr & 0x9F20_0400) == 0x1E20_0400 {
        if bits(instr, 15, 11) >= 24 {
            return Some(exec_scalar_three_same_fp(cpu, pc, instr));
        }
        return Some(exec_scalar_three_same_int(cpu, pc, instr));
    }
    if (instr & 0x9F20_0400) == 0x0E20_0400 {
        return Some(match exec_vector_three_same(cpu, pc, instr) {
            Some(r) => r,
            None => Err(Fault::unsupported(pc, instr, "invalid SIMD three-same instruction")),
        });
    }
    None
}
