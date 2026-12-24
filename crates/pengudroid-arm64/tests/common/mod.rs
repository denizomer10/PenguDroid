#![allow(dead_code)]

use pengudroid_arm64::{Cpu, GuestMemory};

pub const EQ: u32 = 0x0;
pub const NE: u32 = 0x1;
pub const CS: u32 = 0x2;
pub const CC: u32 = 0x3;
pub const MI: u32 = 0x4;
pub const PL: u32 = 0x5;
pub const VS: u32 = 0x6;
pub const VC: u32 = 0x7;
pub const HI: u32 = 0x8;
pub const LS: u32 = 0x9;
pub const GE: u32 = 0xA;
pub const LT: u32 = 0xB;
pub const GT: u32 = 0xC;
pub const LE: u32 = 0xD;
pub const AL: u32 = 0xE;

pub fn movz(sf: bool, rd: u32, imm16: u16, hw: u32) -> u32 {
    ((sf as u32) << 31) | 0x5280_0000 | ((hw & 3) << 21) | ((imm16 as u32) << 5) | (rd & 31)
}

pub fn movk(sf: bool, rd: u32, imm16: u16, hw: u32) -> u32 {
    ((sf as u32) << 31) | 0x7280_0000 | ((hw & 3) << 21) | ((imm16 as u32) << 5) | (rd & 31)
}

pub fn movn(sf: bool, rd: u32, imm16: u16, hw: u32) -> u32 {
    ((sf as u32) << 31) | 0x1280_0000 | ((hw & 3) << 21) | ((imm16 as u32) << 5) | (rd & 31)
}

pub fn add_imm(sf: bool, rd: u32, rn: u32, imm12: u32, sh12: bool) -> u32 {
    ((sf as u32) << 31) | 0x1100_0000 | ((sh12 as u32) << 22) | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31)
}

pub fn adds_imm(sf: bool, rd: u32, rn: u32, imm12: u32, sh12: bool) -> u32 {
    ((sf as u32) << 31) | 0x3100_0000 | ((sh12 as u32) << 22) | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31)
}

pub fn sub_imm(sf: bool, rd: u32, rn: u32, imm12: u32, sh12: bool) -> u32 {
    ((sf as u32) << 31) | 0x5100_0000 | ((sh12 as u32) << 22) | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31)
}

pub fn subs_imm(sf: bool, rd: u32, rn: u32, imm12: u32, sh12: bool) -> u32 {
    ((sf as u32) << 31) | 0x7100_0000 | ((sh12 as u32) << 22) | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31)
}

/// Logical immediate instruction: opc 0=AND, 1=ORR, 2=EOR, 3=ANDS.
pub fn logical_imm(sf: bool, opc: u32, rd: u32, rn: u32, n: u32, immr: u32, imms: u32) -> u32 {
    ((sf as u32) << 31)
        | ((opc & 3) << 29)
        | 0x1200_0000
        | ((n & 1) << 22)
        | ((immr & 0x3F) << 16)
        | ((imms & 0x3F) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn adr(rd: u32, offset_bytes: i64) -> u32 {
    let imm = (offset_bytes as u64 & 0x1F_FFFF) as u32;
    let immlo = imm & 3;
    let immhi = (imm >> 2) & 0x7FFFF;
    0x1000_0000 | (immlo << 29) | (immhi << 5) | (rd & 31)
}

pub fn adrp(rd: u32, page_delta: i64) -> u32 {
    let imm = (page_delta as u64 & 0x1F_FFFF) as u32;
    let immlo = imm & 3;
    let immhi = (imm >> 2) & 0x7FFFF;
    0x9000_0000 | (immlo << 29) | (immhi << 5) | (rd & 31)
}

pub fn b(offset_bytes: i32) -> u32 {
    let imm = ((offset_bytes >> 2) as u32) & 0x03FF_FFFF;
    0x1400_0000 | imm
}

pub fn bl(offset_bytes: i32) -> u32 {
    let imm = ((offset_bytes >> 2) as u32) & 0x03FF_FFFF;
    0x9400_0000 | imm
}

pub fn b_cond(cond: u32, offset_bytes: i32) -> u32 {
    let imm = ((offset_bytes >> 2) as u32) & 0x7FFFF;
    0x5400_0000 | (imm << 5) | (cond & 0xF)
}

pub fn cbz(sf: bool, rt: u32, is_nz: bool, offset_bytes: i32) -> u32 {
    let imm = ((offset_bytes >> 2) as u32) & 0x7FFFF;
    ((sf as u32) << 31) | 0x3400_0000 | ((is_nz as u32) << 24) | (imm << 5) | (rt & 31)
}

pub fn tbz(rt: u32, bit: u32, is_nz: bool, offset_bytes: i32) -> u32 {
    let imm = ((offset_bytes >> 2) as u32) & 0x3FFF;
    0x3600_0000
        | ((bit >> 5) << 31)
        | ((is_nz as u32) << 24)
        | ((bit & 31) << 19)
        | (imm << 5)
        | (rt & 31)
}

pub fn br(rn: u32) -> u32 {
    0xD61F_0000 | ((rn & 31) << 5)
}

pub fn blr(rn: u32) -> u32 {
    0xD63F_0000 | ((rn & 31) << 5)
}

pub fn ret(rn: u32) -> u32 {
    0xD65F_0000 | ((rn & 31) << 5)
}

pub fn svc(imm16: u16) -> u32 {
    0xD400_0001 | ((imm16 as u32) << 5)
}

pub const NOP: u32 = 0xD503_201F;
pub const YIELD: u32 = 0xD503_203F;
pub const WFE: u32 = 0xD503_205F;
pub const WFI: u32 = 0xD503_207F;
pub const DMB_SY: u32 = 0xD503_3FBF;
pub const DSB_SY: u32 = 0xD503_3F9F;
pub const ISB: u32 = 0xD503_3FDF;

// Logical shifted register opc 0=AND/BIC,1=ORR/ORN,2=EOR/EON,3=ANDS/BICS.
pub fn logical_shifted(sf: bool, opc: u32, n: bool, rd: u32, rn: u32, rm: u32, shift: u32, imm6: u32) -> u32 {
    ((sf as u32) << 31)
        | ((opc & 3) << 29)
        | 0x0A00_0000
        | ((shift & 3) << 22)
        | ((n as u32) << 21)
        | ((rm & 31) << 16)
        | ((imm6 & 0x3F) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn add_shifted(sf: bool, sub: bool, set_flags: bool, rd: u32, rn: u32, rm: u32, shift: u32, imm6: u32) -> u32 {
    ((sf as u32) << 31)
        | ((sub as u32) << 30)
        | ((set_flags as u32) << 29)
        | 0x0B00_0000
        | ((shift & 3) << 22)
        | ((rm & 31) << 16)
        | ((imm6 & 0x3F) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn add_extended(sf: bool, sub: bool, set_flags: bool, rd: u32, rn: u32, rm: u32, option: u32, imm3: u32) -> u32 {
    ((sf as u32) << 31)
        | ((sub as u32) << 30)
        | ((set_flags as u32) << 29)
        | 0x0B20_0000
        | ((rm & 31) << 16)
        | ((option & 7) << 13)
        | ((imm3 & 7) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn adc(sf: bool, set_flags: bool, sub: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    ((sf as u32) << 31) | ((sub as u32) << 30) | ((set_flags as u32) << 29) | 0x1A00_0000
        | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31)
}

pub fn ccmp(sf: bool, is_cmp: bool, rn: u32, rm: u32, cond: u32, nzcv: u32) -> u32 {
    ((sf as u32) << 31)
        | ((is_cmp as u32) << 30)
        | 0x3A40_0000
        | ((rm & 31) << 16)
        | ((cond & 0xF) << 12)
        | ((rn & 31) << 5)
        | (nzcv & 0xF)
}

/// Conditional select: op=false -> CSEL/CSINC (op2 false/true);
/// op=true -> CSINV/CSNEG (op2 false/true).
pub fn csel(sf: bool, op: bool, op2: bool, rd: u32, rn: u32, rm: u32, cond: u32) -> u32 {
    ((sf as u32) << 31)
        | ((op as u32) << 30)
        | 0x1A80_0000
        | ((rm & 31) << 16)
        | ((cond & 0xF) << 12)
        | ((op2 as u32) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn dp2(sf: bool, opcode: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    ((sf as u32) << 31) | 0x1AC0_0000 | ((rm & 31) << 16) | ((opcode & 0x3F) << 10) | ((rn & 31) << 5) | (rd & 31)
}

pub fn dp1(sf: bool, opcode: u32, rd: u32, rn: u32) -> u32 {
    ((sf as u32) << 31) | 0x5AC0_0000 | ((opcode & 0x3F) << 10) | ((rn & 31) << 5) | (rd & 31)
}

pub fn madd(sf: bool, rd: u32, rn: u32, rm: u32, ra: u32, sub: bool) -> u32 {
    ((sf as u32) << 31)
        | 0x1B00_0000
        | ((rm & 31) << 16)
        | ((sub as u32) << 15)
        | ((ra & 31) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn dp3(sf: bool, op31: u32, rd: u32, rn: u32, rm: u32, ra: u32, o0: bool) -> u32 {
    ((sf as u32) << 31)
        | 0x1B00_0000
        | ((op31 & 7) << 21)
        | ((rm & 31) << 16)
        | ((o0 as u32) << 15)
        | ((ra & 31) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn bitfield(sf: bool, opc: u32, rd: u32, rn: u32, immr: u32, imms: u32) -> u32 {
    let n = sf as u32;
    ((sf as u32) << 31)
        | ((opc & 3) << 29)
        | 0x1300_0000
        | (n << 22)
        | ((immr & 0x3F) << 16)
        | ((imms & 0x3F) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn extr(sf: bool, rd: u32, rn: u32, rm: u32, imms: u32) -> u32 {
    let n = sf as u32;
    ((sf as u32) << 31)
        | 0x1380_0000
        | (n << 22)
        | ((rm & 31) << 16)
        | ((imms & 0x3F) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn pair_op(
    sf64: bool,
    load: bool,
    simd: bool,
    mode: u32,
    rt: u32,
    rt2: u32,
    rn: u32,
    imm7: i32,
) -> u32 {
    let opc = if sf64 { 2u32 } else { 0u32 };
    ((opc & 3) << 30)
        | 0x2800_0000
        | ((simd as u32) << 26)
        | ((mode & 7) << 23)
        | ((load as u32) << 22)
        | (((imm7 as u32) & 0x7F) << 15)
        | ((rt2 & 31) << 10)
        | ((rn & 31) << 5)
        | (rt & 31)
}

pub fn ldr_literal(v: bool, opc: u32, rt: u32, offset_bytes: i32) -> u32 {
    let imm19 = ((offset_bytes >> 2) as u32) & 0x7FFFF;
    ((opc & 3) << 30) | 0x1800_0000 | ((v as u32) << 26) | (imm19 << 5) | (rt & 31)
}

pub fn ldst_imm(
    size: u32,
    v: bool,
    opc: u32,
    rt: u32,
    rn: u32,
    imm12: u32,
) -> u32 {
    ((size & 3) << 30)
        | 0x3900_0000
        | ((v as u32) << 26)
        | ((opc & 3) << 22)
        | ((imm12 & 0xFFF) << 10)
        | ((rn & 31) << 5)
        | (rt & 31)
}

pub fn ldst_unscaled(
    size: u32,
    v: bool,
    opc: u32,
    rt: u32,
    rn: u32,
    imm9: i32,
    mode: u32,
) -> u32 {
    ((size & 3) << 30)
        | 0x3800_0000
        | ((v as u32) << 26)
        | ((opc & 3) << 22)
        | (((imm9 as u32) & 0x1FF) << 12)
        | ((mode & 3) << 10)
        | ((rn & 31) << 5)
        | (rt & 31)
}

pub fn ldst_reg(
    size: u32,
    v: bool,
    opc: u32,
    rt: u32,
    rn: u32,
    rm: u32,
    option: u32,
    s: bool,
) -> u32 {
    ((size & 3) << 30)
        | 0x3820_0800
        | ((v as u32) << 26)
        | ((opc & 3) << 22)
        | ((rm & 31) << 16)
        | ((option & 7) << 13)
        | ((s as u32) << 12)
        | ((rn & 31) << 5)
        | (rt & 31)
}

pub fn exclusive(size: u32, load: bool, rt: u32, rn: u32, rs: u32, acquire: bool) -> u32 {
    ((size & 3) << 30)
        | 0x0800_0000
        | ((load as u32) << 22)
        | ((rs & 31) << 16)
        | ((acquire as u32) << 15)
        | (31u32 << 10)
        | ((rn & 31) << 5)
        | (rt & 31)
}

pub fn ldar_stlr(size: u32, load: bool, rt: u32, rn: u32) -> u32 {
    ((size & 3) << 30)
        | 0x0800_0000
        | (1u32 << 23)
        | ((load as u32) << 22)
        | (31u32 << 16)
        | (1u32 << 15)
        | (31u32 << 10)
        | ((rn & 31) << 5)
        | (rt & 31)
}

pub fn mrs_tpidr(rt: u32) -> u32 {
    0xD53B_D040 | (rt & 31)
}

pub fn msr_tpidr(rt: u32) -> u32 {
    0xD51B_D040 | (rt & 31)
}

pub fn mrs_nzcv(rt: u32) -> u32 {
    0xD53B_4200 | (rt & 31)
}

pub fn msr_nzcv(rt: u32) -> u32 {
    0xD51B_4200 | (rt & 31)
}

pub fn mrs_fpcr(rt: u32) -> u32 {
    0xD53B_4400 | (rt & 31)
}

pub fn msr_fpcr(rt: u32) -> u32 {
    0xD51B_4400 | (rt & 31)
}

pub fn fadd_s(rd: u32, rn: u32, rm: u32, is_double: bool) -> u32 {
    (if is_double { 0x1E60_2800 } else { 0x1E20_2800 }) | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31)
}

pub fn fsub_s(rd: u32, rn: u32, rm: u32, is_double: bool) -> u32 {
    (if is_double { 0x1E60_3800 } else { 0x1E20_3800 }) | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31)
}

pub fn fmul_s(rd: u32, rn: u32, rm: u32, is_double: bool) -> u32 {
    (if is_double { 0x1E60_0800 } else { 0x1E20_0800 }) | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31)
}

pub fn fdiv_s(rd: u32, rn: u32, rm: u32, is_double: bool) -> u32 {
    (if is_double { 0x1E60_1800 } else { 0x1E20_1800 }) | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31)
}

pub fn fsqrt_s(rd: u32, rn: u32, is_double: bool) -> u32 {
    (if is_double { 0x1E61_C000 } else { 0x1E21_C000 }) | ((rn & 31) << 5) | (rd & 31)
}

pub fn fabs_s(rd: u32, rn: u32, is_double: bool) -> u32 {
    (if is_double { 0x1E60_C000 } else { 0x1E20_C000 }) | ((rn & 31) << 5) | (rd & 31)
}

pub fn fneg_s(rd: u32, rn: u32, is_double: bool) -> u32 {
    (if is_double { 0x1E61_4000 } else { 0x1E21_4000 }) | ((rn & 31) << 5) | (rd & 31)
}

pub fn fmov_reg(rd: u32, rn: u32, is_double: bool) -> u32 {
    (if is_double { 0x1E60_4000 } else { 0x1E20_4000 }) | ((rn & 31) << 5) | (rd & 31)
}

pub fn fmadd(rd: u32, rn: u32, rm: u32, ra: u32, is_double: bool, o1: bool, o0: bool) -> u32 {
    0x1F00_0000
        | ((is_double as u32) << 22)
        | ((o1 as u32) << 21)
        | ((rm & 31) << 16)
        | ((o0 as u32) << 15)
        | ((ra & 31) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn fcmp(rn: u32, rm: u32, is_double: bool, zero: bool, signal: bool) -> u32 {
    0x1E20_2000
        | ((is_double as u32) << 22)
        | ((rm & 31) << 16)
        | ((rn & 31) << 5)
        | ((signal as u32) << 4)
        | ((zero as u32) << 3)
}

pub fn fcsel(rd: u32, rn: u32, rm: u32, cond: u32, is_double: bool) -> u32 {
    0x1E20_0C00
        | ((is_double as u32) << 22)
        | ((rm & 31) << 16)
        | ((cond & 0xF) << 12)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn fmov_imm(rd: u32, imm8: u8, is_double: bool) -> u32 {
    0x1E20_1000 | ((is_double as u32) << 22) | ((imm8 as u32) << 13) | (rd & 31)
}

pub fn fcvt_d_s(rd: u32, rn: u32) -> u32 {
    0x1E22_C000 | ((rn & 31) << 5) | (rd & 31)
}

pub fn fcvt_s_d(rd: u32, rn: u32) -> u32 {
    0x1E62_4000 | ((rn & 31) << 5) | (rd & 31)
}

/// Conversion between FP and integer. opcode 2=SCVTF,3=UCVTF,0=FCVTZ/NS/etc,1=UCVT.
pub fn fp_int_conv(rd: u32, rn: u32, sf_dest: bool, is_double: bool, rmode: u32, opcode: u32) -> u32 {
    ((sf_dest as u32) << 31)
        | 0x1E20_0000
        | ((is_double as u32) << 22)
        | ((rmode & 3) << 19)
        | ((opcode & 7) << 16)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn frint(rd: u32, rn: u32, is_double: bool, opcode: u32) -> u32 {
    let typebit = if is_double { 0x1E60_0000 } else { 0x1E20_0000 };
    typebit | ((opcode & 0x3F) << 15) | (1 << 14) | ((rn & 31) << 5) | (rd & 31)
}

// Vector/SIMD helpers.
pub fn vec_three_same(
    q: bool,
    u: bool,
    size: u32,
    opcode: u32,
    rd: u32,
    rn: u32,
    rm: u32,
) -> u32 {
    ((q as u32) << 30)
        | ((u as u32) << 29)
        | 0x0E20_0400
        | ((size & 3) << 22)
        | ((rm & 31) << 16)
        | ((opcode & 0x1F) << 11)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn vec_logical(q: bool, u: bool, size: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    vec_three_same(q, u, size, 3, rd, rn, rm)
}

pub fn vec_dup_general(q: bool, rd: u32, rn: u32, elem_size: u32) -> u32 {
    (if q { 0x4E00_0C00 } else { 0x0E00_0C00 })
        | (((1u32 << elem_size) & 0x1F) << 16)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn vec_dup_element(q: bool, rd: u32, rn: u32, elem_size: u32, index: u32) -> u32 {
    let imm5 = (index << (elem_size + 1)) | (1 << elem_size);
    (if q { 0x4E00_0400 } else { 0x0E00_0400 })
        | ((imm5 & 0x1F) << 16)
        | ((rn & 31) << 5)
        | (rd & 31)
}

pub fn vec_movi(q: bool, op: bool, cmode: u32, imm8: u8, rd: u32) -> u32 {
    let imm3 = ((imm8 as u32) >> 5) & 7;
    let imm5 = (imm8 as u32) & 0x1F;
    ((q as u32) << 30)
        | ((op as u32) << 29)
        | 0x0F00_0400
        | (imm3 << 16)
        | ((cmode & 0xF) << 12)
        | (imm5 << 5)
        | (rd & 31)
}

pub fn map_code(mem: &mut GuestMemory, base: u64, words: &[u32]) {
    let page = base & !0xFFF;
    let size = ((base - page) + (words.len() * 4) as u64 + 4095) & !4095;
    mem.map_zero(page, size.max(4096)).unwrap();
    for (i, w) in words.iter().enumerate() {
        mem.write_u32(base + (i * 4) as u64, *w).unwrap();
    }
}

pub fn cpu_at(pc: u64) -> Cpu {
    let mut cpu = Cpu::new();
    cpu.pc = pc;
    cpu
}
