mod common;

use common::*;
use pengudroid_arm64::{Cpu, FaultKind, GuestMemory, Hooks, Step, step};

fn step_n(cpu: &mut Cpu, mem: &mut GuestMemory, n: usize) {
    let mut hooks = ();
    for i in 0..n {
        match step(cpu, mem, &mut hooks).unwrap() {
            Step::Continue => {}
            other => panic!("unexpected step result {other:?} at step {i}, pc=0x{:x}", cpu.pc),
        }
    }
}

#[test]
fn movz_movk_add_sub_and_flags() {
    let code = [
        movz(true, 0, 0x1234, 0),
        movk(true, 0, 0x5678, 1),
        movz(true, 1, 10, 0),
        add_imm(true, 2, 1, 5, false), // 15
        subs_imm(true, 3, 2, 15, false), // 0 -> Z=1 C=1
        movn(false, 4, 0, 0), // 0xffffffff
        add_shifted(true, false, false, 5, 1, 1, 0, 3), // 10 + (10 << 3) = 90
        add_extended(true, false, false, 6, 1, 1, 2, 1), // 10 + (uxtw(10) << 1) = 30
        subs_imm(true, 7, 2, 20, false), // 15 - 20 = -5 -> N=1 C=0
    ];
    let base = 0x1000;
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, 5);
    assert!(cpu.flag_z() && cpu.flag_c() && !cpu.flag_n() && !cpu.flag_v());
    step_n(&mut cpu, &mut mem, 4);
    assert_eq!(cpu.x(0), 0x5678_1234);
    assert_eq!(cpu.x(2), 15);
    assert_eq!(cpu.x(3), 0);
    assert_eq!(cpu.x(4), 0xFFFF_FFFF);
    assert_eq!(cpu.x(5), 90);
    assert_eq!(cpu.x(6), 30);
    assert_eq!(cpu.x(7), (-5i64) as u64);
    assert!(cpu.flag_n() && !cpu.flag_c() && !cpu.flag_z());
}

#[test]
fn logical_immediates_and_shifted_register() {
    const MASK_0F: u32 = 0b110011; // imms for repeating 0x0f byte
    let code = [
        movz(true, 1, 0xBEEF, 0),
        // AND x0, x1, #0x0f0f0f0f0f0f0f0f
        logical_imm(true, 0, 0, 1, 0, 0, MASK_0F),
        // ORR x2, x0, #0xf0f0f0f0f0f0f0f0 (same imms, immr=4)
        logical_imm(true, 1, 2, 0, 0, 4, MASK_0F),
        // EOR x3, x2, #1 (N=1, imms=0, immr=0)
        logical_imm(true, 2, 3, 2, 1, 0, 0),
        // ANDS x4, x1, #0x0f0f...
        logical_imm(true, 3, 4, 1, 0, 0, MASK_0F),
        // AND x5, x1, x1, LSL #4
        logical_shifted(true, 0, false, 5, 1, 1, 0, 4),
        // ORN x6, xzr, x1
        logical_shifted(true, 1, true, 6, 31, 1, 0, 0),
        // EOR x7, x1, x1, ROR #8
        logical_shifted(true, 2, false, 7, 1, 1, 3, 8),
        NOP,
    ];
    let base = 0x1000;
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, code.len() - 1);
    assert_eq!(cpu.x(0), 0x0E0F);
    assert_eq!(0xBEEF & 0x0F0F, 0x0E0F);
    let x2 = 0xF0F0_F0F0_F0F0_F0F0u64 | (cpu.x(0) & 0xFFFF);
    assert_eq!(cpu.x(2), 0xF0F0_F0F0_F0F0_FEFF);
    assert_eq!(cpu.x(3), x2 ^ 1);
    assert_eq!(cpu.x(4), 0x0E0F);
    assert!(!cpu.flag_n() && !cpu.flag_z() && !cpu.flag_c() && !cpu.flag_v());
    assert_eq!(cpu.x(5), 0xBEEFu64 & (0xBEEFu64 << 4));
    assert_eq!(cpu.x(6), !0xBEEFu64);
    assert_eq!(cpu.x(7), 0xBEEFu64 ^ 0xBEEFu64.rotate_right(8));
}

#[test]
fn loop_with_subs_and_b_ne() {
    let base = 0x1000;
    let code = [
        movz(true, 0, 5, 0),
        add_imm(true, 1, 1, 1, false),
        subs_imm(true, 0, 0, 1, false),
        b_cond(NE, -8),
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    let mut hooks = ();
    let mut steps = 0;
    while cpu.pc != base + 16 {
        assert_eq!(step(&mut cpu, &mut mem, &mut hooks).unwrap(), Step::Continue);
        steps += 1;
        assert!(steps < 100);
    }
    assert_eq!(cpu.x(0), 0);
    assert_eq!(cpu.x(1), 5);
    assert!(cpu.flag_z());
}

#[test]
fn bl_ret_call_and_return_step() {
    let base = 0x1000;
    let code = [bl(8), NOP, movz(false, 0, 42, 0), ret(30)];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    let mut hooks = ();
    assert_eq!(step(&mut cpu, &mut mem, &mut hooks).unwrap(), Step::Continue);
    assert_eq!(cpu.pc, base + 8);
    assert_eq!(cpu.x(30), base + 4);
    assert_eq!(step(&mut cpu, &mut mem, &mut hooks).unwrap(), Step::Continue);
    assert_eq!(cpu.x(0), 42);
    assert_eq!(cpu.pc, base + 12);
    assert_eq!(step(&mut cpu, &mut mem, &mut hooks).unwrap(), Step::Return);
    assert_eq!(cpu.pc, base + 4);
}

#[test]
fn branch_cond_cbz_tbz_and_indirect() {
    let base = 0x1000;
    let code = [
        movz(false, 0, 0, 0),
        cbz(false, 0, false, 8), // taken -> base + 12
        movz(false, 1, 99, 0),   // skipped
        movz(false, 2, 7, 0),
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    let mut hooks = ();
    step(&mut cpu, &mut mem, &mut hooks).unwrap();
    step(&mut cpu, &mut mem, &mut hooks).unwrap();
    assert_eq!(cpu.pc, base + 12);
    assert_eq!(cpu.x(1), 0);
    step(&mut cpu, &mut mem, &mut hooks).unwrap();
    assert_eq!(cpu.x(2), 7);

    // TBNZ taken
    let mut mem2 = GuestMemory::new();
    map_code(&mut mem2, base, &[movz(true, 0, 8, 0), tbz(0, 3, true, 8), NOP, NOP]);
    let mut cpu2 = cpu_at(base);
    step(&mut cpu2, &mut mem2, &mut hooks).unwrap();
    step(&mut cpu2, &mut mem2, &mut hooks).unwrap();
    assert_eq!(cpu2.pc, base + 12);
    // TBZ not taken because bit is set
    let mut mem3 = GuestMemory::new();
    map_code(&mut mem3, base, &[movz(true, 0, 8, 0), tbz(0, 3, false, 8), NOP, NOP]);
    let mut cpu3 = cpu_at(base);
    step(&mut cpu3, &mut mem3, &mut hooks).unwrap();
    step(&mut cpu3, &mut mem3, &mut hooks).unwrap();
    assert_eq!(cpu3.pc, base + 8);

    // Indirect BLR and RET
    let base2 = 0x2000;
    let code2 = [movz(true, 0, 0x3000, 0), blr(0), NOP];
    map_code(&mut mem, base2, &code2);
    map_code(&mut mem, 0x3000, &[movz(false, 0, 7, 0), ret(30)]);
    let mut cpu4 = cpu_at(base2);
    step(&mut cpu4, &mut mem, &mut hooks).unwrap();
    step(&mut cpu4, &mut mem, &mut hooks).unwrap();
    assert_eq!(cpu4.pc, 0x3000);
    assert_eq!(cpu4.x(30), base2 + 8);
    step(&mut cpu4, &mut mem, &mut hooks).unwrap();
    assert_eq!(cpu4.x(0), 7);
    assert_eq!(step(&mut cpu4, &mut mem, &mut hooks).unwrap(), Step::Return);
    assert_eq!(cpu4.pc, base2 + 8);
}

#[test]
fn stack_ldp_stp_and_pre_post_index() {
    let base = 0x1000;
    let code = [
        sub_imm(true, 31, 31, 16, false), // sub sp,sp,#16
        movz(true, 0, 0x1234, 0),
        movk(true, 0, 0x5678, 1),
        movz(true, 1, 0xBEEF, 0),
        pair_op(true, false, false, 2, 0, 1, 31, 0), // stp [sp,#0]
        pair_op(true, true, false, 2, 2, 3, 31, 0),  // ldp [sp]
        add_imm(true, 31, 31, 16, false), // add sp,sp,#16
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    mem.map_zero(0x8000, 0x1000).unwrap();
    let mut cpu = cpu_at(base);
    cpu.sp = 0x8800;
    step_n(&mut cpu, &mut mem, code.len() - 1);
    assert_eq!(cpu.sp, 0x8800);
    assert_eq!(cpu.x(2), 0x5678_1234);
    assert_eq!(cpu.x(3), 0xBEEF);
    assert_eq!(mem.read_u64(0x87F0).unwrap(), 0x5678_1234);
    assert_eq!(mem.read_u64(0x87F8).unwrap(), 0xBEEF);

    // Pre/post-index scalar STR/LDR
    let code2 = [
        movz(true, 4, 0x6000, 0),
        movz(true, 5, 0xAA, 0),
        ldst_unscaled(3, false, 0, 5, 4, 8, 3), // str x5,[x4,#8]!
        ldst_unscaled(3, false, 1, 6, 4, 8, 1), // ldr x6,[x4],#8
        NOP,
    ];
    map_code(&mut mem, base, &code2);
    mem.map_zero(0x6000, 0x1000).unwrap();
    let mut cpu2 = cpu_at(base);
    step_n(&mut cpu2, &mut mem, code2.len() - 1);
    assert_eq!(cpu2.x(4), 0x6010);
    assert_eq!(cpu2.x(6), 0xAA);
    assert_eq!(mem.read_u64(0x6008).unwrap(), 0xAA);

    // LDP/STP pre/post-index stack idiom
    let code3 = [
        pair_op(true, false, false, 3, 0, 1, 31, -2), // stp x0,x1,[sp,#-16]!
        pair_op(true, true, false, 1, 2, 3, 31, 2),   // ldp x2,x3,[sp],#16
        NOP,
    ];
    map_code(&mut mem, base, &code3);
    let mut cpu3 = cpu_at(base);
    cpu3.sp = 0x8800;
    cpu3.set_x(0, 0x1111);
    cpu3.set_x(1, 0x2222);
    step_n(&mut cpu3, &mut mem, 2);
    assert_eq!(cpu3.sp, 0x8800);
    assert_eq!(cpu3.x(2), 0x1111);
    assert_eq!(cpu3.x(3), 0x2222);
    assert_eq!(mem.read_u64(0x87F0).unwrap(), 0x1111);
    assert_eq!(mem.read_u64(0x87F8).unwrap(), 0x2222);
}

#[test]
fn load_store_unsigned_literal_register_and_widths() {
    let base = 0x4000;
    let code = [
        movz(true, 1, 0x7000, 0),
        movz(true, 0, 0x1234, 0),
        ldst_imm(3, false, 0, 0, 1, 2), // str x0,[x1,#16]
        ldst_imm(3, false, 0, 0, 1, 4), // str x0,[x1,#32]
        ldst_imm(3, false, 1, 2, 1, 4), // ldr x2,[x1,#32]
        ldst_unscaled(3, false, 0, 0, 1, -8, 0), // stur x0,[x1,#-8]
        ldst_unscaled(3, false, 1, 3, 1, -8, 0), // ldur x3,[x1,#-8]
        movz(true, 4, 2, 0),
        ldst_reg(3, false, 1, 5, 1, 4, 3, true), // ldr x5,[x1,x4,lsl #3] => [x1+16]
        ldr_literal(false, 1, 6, 12), // ldr x6, literal at base+48
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    mem.map_zero(0x6000, 0x4000).unwrap();
    mem.write_u64(base + 48, 0xCAFEBABE_12345678).unwrap();
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, code.len());
    assert_eq!(cpu.x(2), 0x1234);
    assert_eq!(cpu.x(3), 0x1234);
    assert_eq!(cpu.x(5), 0x1234);
    assert_eq!(cpu.x(6), 0xCAFEBABE_12345678);
    assert_eq!(mem.read_u64(0x7010).unwrap(), 0x1234);
    assert_eq!(mem.read_u64(0x7020).unwrap(), 0x1234);
    assert_eq!(mem.read_u64(0x6FF8).unwrap(), 0x1234);

    // Byte/half/word/sign-extending loads and stores.
    let code2 = [
        movz(true, 1, 0x8000, 0),
        movz(true, 0, 0xFF, 0),
        ldst_imm(0, false, 0, 0, 1, 0), // strb w0,[x1]
        ldst_imm(0, false, 1, 2, 1, 0), // ldrb w2,[x1]
        ldst_imm(0, false, 2, 3, 1, 0), // ldrsb x3,[x1]
        ldst_imm(0, false, 3, 4, 1, 0), // ldrsb w4,[x1]
        movz(true, 0, 0x8000, 0),
        ldst_imm(1, false, 0, 0, 1, 1), // strh w0,[x1,#2]
        ldst_imm(1, false, 1, 5, 1, 1), // ldrh w5,[x1,#2]
        ldst_imm(1, false, 2, 6, 1, 1), // ldrsh x6,[x1,#2]
        movz(true, 0, 0x8000, 1), // x0 = 0x8000_0000
        ldst_imm(2, false, 0, 0, 1, 2), // str w0,[x1,#8]
        ldst_imm(2, false, 2, 7, 1, 2), // ldrsw x7,[x1,#8]
        ldst_imm(2, false, 1, 8, 1, 2), // ldr w8,[x1,#8]
        NOP,
    ];
    map_code(&mut mem, base, &code2);
    let mut cpu2 = cpu_at(base);
    step_n(&mut cpu2, &mut mem, code2.len() - 1);
    assert_eq!(cpu2.x(2), 0xFF);
    assert_eq!(cpu2.x(3), (-1i64) as u64);
    assert_eq!(cpu2.x(4), 0xFFFF_FFFF);
    assert_eq!(cpu2.x(5), 0x8000);
    assert_eq!(cpu2.x(6), 0xFFFF_FFFF_FFFF_8000);
    assert_eq!(cpu2.x(7), 0xFFFF_FFFF_8000_0000);
    assert_eq!(cpu2.x(8), 0x8000_0000);
}

#[test]
fn exclusive_and_ordered_load_store() {
    let base = 0x1000;
    let data = 0x7000;
    let code = [
        movz(true, 1, 0x7000, 0),
        movz(true, 0, 0x77, 0),
        exclusive(3, false, 0, 1, 2, false), // stxr w2,x0,[x1]
        exclusive(3, true, 3, 1, 31, true),  // ldaxr x3,[x1]
        ldar_stlr(3, false, 0, 1),           // stlr x0,[x1]
        ldar_stlr(3, true, 4, 1),            // ldar x4,[x1]
        exclusive(2, true, 5, 1, 31, false), // ldxr w5,[x1]
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    mem.map_zero(data, 0x1000).unwrap();
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, code.len() - 1);
    assert_eq!(cpu.x(2), 0);
    assert_eq!(mem.read_u64(data).unwrap(), 0x77);
    assert_eq!(cpu.x(3), 0x77);
    assert_eq!(cpu.x(4), 0x77);
    assert_eq!(cpu.x(5), 0x77);
}

#[test]
fn bitfield_extract_insert_and_extr() {
    let base = 0x1000;
    let code = [
        movz(true, 1, 0xABCD, 0),
        movk(true, 1, 0x1234, 1), // x1 = 0x1234_ABCD
        bitfield(true, 2, 0, 1, 4, 11),   // ubfx x0,x1,#4,#8 -> 0xBC
        bitfield(true, 0, 2, 1, 4, 11),   // sbfx x2,x1,#4,#8 -> -0x44
        bitfield(true, 2, 3, 1, 60, 59),  // lsl x3,x1,#4
        bitfield(true, 2, 4, 1, 4, 63),   // lsr x4,x1,#4
        movz(true, 5, 0xFFFF, 0),
        bitfield(true, 1, 5, 1, 56, 7),   // bfi x5,x1,#8,#8 -> 0xFFCD
        movz(true, 6, 0x100, 0),
        bitfield(true, 1, 6, 1, 4, 11),   // bfxil x6,x1,#4,#8 -> 0x1BC
        extr(true, 7, 1, 2, 4),           // extr x7,x1,x2,#4
        extr(true, 8, 1, 1, 8),           // ror x8,x1,#8
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, code.len() - 1);
    let x1 = 0x1234_ABCDu64;
    assert_eq!(cpu.x(0), 0xBC);
    assert_eq!(cpu.x(2), (-0x44i64) as u64);
    assert_eq!(cpu.x(3), x1 << 4);
    assert_eq!(cpu.x(4), x1 >> 4);
    assert_eq!(cpu.x(5), 0xCDFF);
    assert_eq!(cpu.x(6), 0x1BC);
    let x2 = (-0x44i64) as u64;
    // EXTR x7, x1, x2, #4: concat = x1:x2, extract bits [67:4] = (x2 >> 4) | (x1 << 60).
    assert_eq!(cpu.x(7), (x2 >> 4) | (x1 << 60));
    assert_eq!(cpu.x(8), x1.rotate_right(8));
}

#[test]
fn csel_ccmp_adc_sbc() {
    let base = 0x1000;
    let code = [
        movz(true, 0, 10, 0),
        movz(true, 1, 20, 0),
        movz(true, 2, 30, 0),
        subs_imm(true, 31, 0, 10, false), // 10-10=0 -> Z=1,C=1
        csel(true, false, false, 3, 1, 2, EQ), // CSEL eq -> 20
        csel(true, false, false, 4, 1, 2, NE), // CSEL ne -> 30
        csel(true, false, true, 5, 1, 2, NE),  // CSINC ne -> 31
        csel(true, true, false, 6, 1, 2, NE),  // CSINV ne -> ~30
        csel(true, true, true, 7, 1, 2, NE),   // CSNEG ne -> -30
        ccmp(true, true, 0, 1, EQ, 0xA),       // cond true: 10-20 -> N=1,C=0
        ccmp(true, true, 0, 1, EQ, 0xA),       // cond false: nzcv=0xA -> C=1
        adc(true, false, false, 8, 0, 1),      // 10+20+C(1)=31
        adc(true, false, true, 9, 0, 1),       // 10-20-C(1)= -11
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, 9);
    assert_eq!(cpu.x(3), 20);
    assert_eq!(cpu.x(4), 30);
    assert_eq!(cpu.x(5), 31);
    assert_eq!(cpu.x(6), !30u64);
    assert_eq!(cpu.x(7), (-30i64) as u64);
    step(&mut cpu, &mut mem, &mut ()).unwrap();
    assert!(cpu.flag_n() && !cpu.flag_z() && !cpu.flag_c() && !cpu.flag_v());
    step(&mut cpu, &mut mem, &mut ()).unwrap();
    assert!(cpu.flag_n() && !cpu.flag_z() && cpu.flag_c() && !cpu.flag_v());
    step_n(&mut cpu, &mut mem, 2);
    assert_eq!(cpu.x(8), 31);
    assert_eq!(cpu.x(9), (-10i64) as u64);
}

#[test]
fn divides_multiplies_and_unary_bitops() {
    let base = 0x1000;
    let code = [
        movz(true, 0, 20, 0),
        movz(true, 1, 6, 0),
        dp2(true, 3, 2, 0, 1), // sdiv x2 = 3
        movz(true, 3, 0, 0),
        dp2(true, 2, 4, 0, 3), // udiv x4 by zero = 0
        movn(true, 5, 19, 0),  // x5 = -20
        movz(true, 6, 3, 0),
        dp2(true, 3, 7, 5, 6), // sdiv x7 = -6
        dp2(true, 8, 8, 0, 1), // lslv x8 = 20 << 6
        dp2(true, 9, 9, 0, 1), // lsrv x9 = 20 >> 6 = 0
        madd(true, 10, 0, 1, 31, false), // mul x10 = 120
        madd(true, 11, 0, 1, 0, true),   // msub x11 = 20 - 120 = -100
        dp3(true, 5, 12, 0, 1, 31, false), // umaddl x12 = 120
        dp3(true, 6, 13, 5, 5, 31, false), // umulh: (u64)(-20)^2 high
        dp3(true, 2, 14, 5, 5, 31, false), // smulh: (-20 * -20 = 400) high = 0
        dp1(true, 0, 15, 0), // rbit
        dp1(true, 4, 16, 0), // clz x16 = 59
        dp1(true, 5, 17, 0), // cls x17 = 58
        dp1(false, 5, 18, 0), // cls w18 = 26
        dp1(true, 3, 19, 0), // rev x19 = bswap64
        dp1(true, 2, 20, 0), // rev32 x20
        dp1(true, 1, 21, 0), // rev16 x21
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, code.len() - 1);
    assert_eq!(cpu.x(2), 3);
    assert_eq!(cpu.x(4), 0);
    assert_eq!(cpu.x(7), (-6i64) as u64);
    assert_eq!(cpu.x(8), 20u64 << 6);
    assert_eq!(cpu.x(9), 0);
    assert_eq!(cpu.x(10), 120);
    assert_eq!(cpu.x(11), (-100i64) as u64);
    assert_eq!(cpu.x(12), 120);
    let prod = (-20i128) * (-20i128);
    assert_eq!(cpu.x(13), (((-20i64 as u64 as u128) * (-20i64 as u64 as u128)) >> 64) as u64);
    assert_eq!(cpu.x(14), ((prod >> 64) as u64));
    assert_eq!(cpu.x(15), 20u64.reverse_bits());
    assert_eq!(cpu.x(16), 59);
    assert_eq!(cpu.x(17), 58);
    assert_eq!(cpu.x(18), 26);
    assert_eq!(cpu.x(19), 20u64.swap_bytes());
    let lo = 20u32.swap_bytes() as u64;
    assert_eq!(cpu.x(20), lo); // high 32-bit half is zero
    let rev16 = ((20u64 & 0x00FF_00FF_00FF_00FF) << 8) | ((20u64 & 0xFF00_FF00_FF00_FF00) >> 8);
    assert_eq!(cpu.x(21), rev16);
}

#[test]
fn adrp_add_and_literal_load() {
    let base = 0x1000;
    let code = [
        adrp(0, 1),          // pc page 0x1000 + 0x1000 => 0x2000
        add_imm(true, 0, 0, 0x40, false),
        adr(1, -8),          // at pc=base+8 -> base
        ldr_literal(false, 1, 2, 8), // at pc=base+12 -> base+20
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    mem.write_u64(base + 20, 0x1122_3344_5566_7788).unwrap();
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, code.len());
    assert_eq!(cpu.x(0), 0x2040);
    assert_eq!(cpu.x(1), base);
    assert_eq!(cpu.x(2), 0x1122_3344_5566_7788);
}

#[test]
fn fp_scalar_load_store_arithmetic() {
    let base = 0x1000;
    let code = [
        movz(true, 1, 0x6000, 0),
        fmov_imm(0, 0x70, true), // d0 = 1.0
        ldst_imm(3, true, 0, 0, 1, 1), // str d0,[x1,#8]
        ldst_imm(3, true, 1, 1, 1, 1), // ldr d1,[x1,#8]
        fadd_s(2, 1, 1, true), // 2.0
        fmul_s(3, 2, 1, true), // 2.0
        fdiv_s(4, 3, 1, true), // 2.0
        fsqrt_s(5, 4, true),   // sqrt(2)
        fmov_imm(6, 0x00, true), // 2.0
        fmov_imm(7, 0x60, true), // 0.5
        fmadd(8, 6, 7, 0, true, false, false), // 1 + 2*0.5 = 2
        fmadd(9, 6, 7, 0, true, true, false),  // FNMADD -(1 + 1) = -2
        fmadd(10, 6, 7, 0, true, false, true), // FMSUB 1 - 1 = 0
        fmadd(11, 6, 7, 0, true, true, true),  // FNMSUB -(1 - 1) = 0
        fmov_imm(12, 0x00, false), // s12 = 2.0
        fneg_s(13, 1, true),  // -1.0
        fabs_s(14, 13, true), // 1.0
        fcmp(1, 1, true, false, false), // EQ -> Z=1,C=1
        fcsel(15, 1, 13, EQ, true), // 1.0
        fcvt_d_s(16, 12), // s12 -> d16 = 2.0
        fcvt_s_d(17, 16), // d16 -> s17 = 2.0
        fcvt_d_s(18, 17), // s17 -> d18 = 2.0
        fp_int_conv(20, 13, true, true, 3, 0), // fcvtzs x20, d13 = -1
        fp_int_conv(21, 20, true, true, 0, 2), // scvtf d21, x20 = -1.0
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    mem.map_zero(0x6000, 0x1000).unwrap();
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, code.len() - 1);
    assert_eq!(cpu.get_v_d_f64(1), 1.0);
    assert_eq!(mem.read_u64(0x6008).unwrap(), 1.0f64.to_bits());
    assert_eq!(cpu.get_v_d_f64(2), 2.0);
    assert_eq!(cpu.get_v_d_f64(3), 2.0);
    assert_eq!(cpu.get_v_d_f64(4), 2.0);
    assert!((cpu.get_v_d_f64(5) - std::f64::consts::SQRT_2).abs() < 1e-12);
    assert_eq!(cpu.get_v_d_f64(6), 2.0);
    assert_eq!(cpu.get_v_d_f64(7), 0.5);
    assert_eq!(cpu.get_v_d_f64(8), 2.0);
    assert_eq!(cpu.get_v_d_f64(9), -2.0);
    assert_eq!(cpu.get_v_d_f64(10), 0.0);
    assert_eq!(cpu.get_v_d_f64(11), 0.0);
    assert_eq!(cpu.get_v_s_f32(12), 2.0);
    assert_eq!(cpu.get_v_d_f64(13), -1.0);
    assert_eq!(cpu.get_v_d_f64(14), 1.0);
    assert!(cpu.flag_z() && cpu.flag_c());
    assert_eq!(cpu.get_v_d_f64(15), 1.0);
    assert_eq!(cpu.get_v_d_f64(16), 2.0);
    assert_eq!(cpu.get_v_s_f32(17), 2.0);
    assert_eq!(cpu.get_v_d_f64(18), 2.0);
    assert_eq!(cpu.x(20), (-1i64) as u64);
    assert_eq!(cpu.get_v_d_f64(21), -1.0);
}

#[test]
fn fp_conversions_rounding_and_compare_zero() {
    let base = 0x1000;
    let code = [
        fmov_imm(0, 0x70, true), // d0 = 1.0
        fmov_imm(1, 0x00, true), // d1 = 2.0
        fcmp(1, 0, true, false, false), // 2>1 => C=1,N=0,Z=0
        fcmp(0, 0, true, false, false), // 1==1 => Z=1,C=1
        fcmp(0, 0, true, true, false),  // 1>0 => C=1,Z=0
        movn(true, 2, 14, 0), // -15
        fp_int_conv(2, 2, true, true, 0, 2), // scvtf d2,x2 = -15.0
        movz(true, 4, 4, 0),
        fp_int_conv(4, 4, true, true, 0, 2), // 4.0
        fdiv_s(2, 2, 4, true), // -3.75
        fp_int_conv(5, 2, true, true, 3, 0), // fcvtzs x5 = -3
        fp_int_conv(6, 2, true, true, 3, 1), // fcvtzu x6 = 0
        fp_int_conv(7, 2, true, true, 1, 0), // fcvtms floor = -4
        fp_int_conv(8, 2, true, true, 2, 0), // fcvtps ceil = -3
        fp_int_conv(9, 2, true, true, 0, 0), // fcvtns nearest even = -4
        frint(10, 2, true, 8),  // frintn = -4
        frint(11, 2, true, 9),  // frintp = -3
        frint(12, 2, true, 10), // frintm = -4
        frint(13, 2, true, 11), // frintz = -3
        frint(14, 2, true, 12), // frinta round ties away = -4
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    let mut hooks = ();
    // check flags after each fcmp
    step(&mut cpu, &mut mem, &mut hooks).unwrap();
    step(&mut cpu, &mut mem, &mut hooks).unwrap();
    step(&mut cpu, &mut mem, &mut hooks).unwrap();
    assert!(cpu.flag_c() && !cpu.flag_z() && !cpu.flag_n());
    step(&mut cpu, &mut mem, &mut hooks).unwrap();
    assert!(cpu.flag_z() && cpu.flag_c());
    step(&mut cpu, &mut mem, &mut hooks).unwrap();
    assert!(cpu.flag_c() && !cpu.flag_z());
    step_n(&mut cpu, &mut mem, code.len() - 6);
    assert_eq!(cpu.x(5), (-3i64) as u64);
    assert_eq!(cpu.x(6), 0);
    assert_eq!(cpu.x(7), (-4i64) as u64);
    assert_eq!(cpu.x(8), (-3i64) as u64);
    assert_eq!(cpu.x(9), (-4i64) as u64);
    assert_eq!(cpu.get_v_d_f64(10), -4.0);
    assert_eq!(cpu.get_v_d_f64(11), -3.0);
    assert_eq!(cpu.get_v_d_f64(12), -4.0);
    assert_eq!(cpu.get_v_d_f64(13), -3.0);
    assert_eq!(cpu.get_v_d_f64(14), -4.0);
}

#[test]
fn vector_integer_ops_and_movi_dup() {
    let base = 0x1000;
    let code = [
        vec_movi(true, false, 0, 5, 1),           // v1.4s = 5
        vec_movi(true, false, 0, 7, 2),           // v2.4s = 7
        vec_three_same(true, false, 2, 16, 3, 1, 2), // add v3 = 12
        vec_three_same(true, true, 2, 16, 4, 2, 1),  // sub v4 = 2
        vec_three_same(true, false, 2, 19, 5, 1, 2), // mul v5 = 35
        vec_three_same(true, false, 2, 18, 1, 1, 2), // mla v1 = 5 + 35 = 40
        vec_logical(true, true, 0, 6, 1, 2),      // eor v6 = 40 ^ 7
        vec_dup_element(true, 7, 1, 2, 1),        // dup v7.4s, v1.s[1] = 40
        vec_logical(true, false, 2, 8, 1, 2),     // orr v8 = 40 | 7
        vec_logical(true, false, 0, 9, 1, 1),     // and v9 = 40
        vec_logical(true, false, 1, 10, 1, 2),    // bic v10 = 40 & ~7
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, code.len() - 1);
    let lane = |v: u128, i: u32| ((v >> (i * 32)) & 0xFFFF_FFFF) as u32;
    for i in 0..4u32 {
        assert_eq!(lane(cpu.get_v_q(3), i), 12);
        assert_eq!(lane(cpu.get_v_q(4), i), 2);
        assert_eq!(lane(cpu.get_v_q(5), i), 35);
        assert_eq!(lane(cpu.get_v_q(1), i), 40);
        assert_eq!(lane(cpu.get_v_q(6), i), 40 ^ 7);
        assert_eq!(lane(cpu.get_v_q(7), i), 40);
        assert_eq!(lane(cpu.get_v_q(8), i), 40 | 7);
        assert_eq!(lane(cpu.get_v_q(9), i), 40);
        assert_eq!(lane(cpu.get_v_q(10), i), 40 & !7);
    }

    // MOVI .16B, DUP general, Q load/store, 2D bitmask.
    let base2 = 0x2000;
    let code2 = [
        movz(true, 1, 0x6000, 0),
        movz(true, 0, 0xAB, 0),
        vec_movi(true, false, 14, 0x5A, 1), // v1.16b = 0x5a
        vec_dup_general(true, 2, 0, 0),     // v2.16b = 0xab
        ldst_imm(0, true, 2, 1, 1, 0),      // str q1,[x1]
        ldst_imm(0, true, 3, 4, 1, 0),      // ldr q4,[x1]
        vec_logical(true, true, 0, 5, 1, 1), // eor v5 = 0
        vec_movi(true, true, 14, 0x0F, 6),  // movi v6.2d,#0x...ff bytes0..3
        NOP,
    ];
    let mut mem2 = GuestMemory::new();
    map_code(&mut mem2, base2, &code2);
    mem2.map_zero(0x6000, 0x1000).unwrap();
    let mut cpu2 = cpu_at(base2);
    step_n(&mut cpu2, &mut mem2, code2.len() - 1);
    assert_eq!(cpu2.get_v_q(1), u128::from_le_bytes([0x5A; 16]));
    assert_eq!(cpu2.get_v_q(2), u128::from_le_bytes([0xAB; 16]));
    assert_eq!(cpu2.get_v_q(4), u128::from_le_bytes([0x5A; 16]));
    assert_eq!(cpu2.get_v_q(5), 0);
    let expected64: u64 = 0x0000_0000_FFFF_FFFF;
    assert_eq!(cpu2.get_v_q(6), (expected64 as u128) | ((expected64 as u128) << 64));
    assert_eq!(mem2.read_slice(0x6000, 16).unwrap(), vec![0x5A; 16]);
}

#[test]
fn fp_vector_lanes() {
    let base = 0x1000;
    let code = [
        vec_three_same(true, false, 0, 26, 3, 1, 2), // fadd v3.4s = a+b
        vec_three_same(true, false, 0, 27, 4, 1, 2), // fmul v4.4s = a*b
        vec_three_same(true, false, 0, 25, 3, 1, 2), // fmla v3 += a*b
        vec_three_same(true, false, 2, 26, 8, 1, 2),  // fsub v8.4s = a-b (size field 10: a=1,S)
        vec_three_same(true, false, 1, 26, 5, 6, 7), // fadd v5.2d
        vec_three_same(true, false, 1, 27, 9, 6, 7), // fmul v9.2d
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    let mut v1 = 0u128;
    let mut v2 = 0u128;
    for i in 0..4u32 {
        let a = i as f32 + 1.0;
        let b = 2.0 * a;
        v1 |= (a.to_bits() as u128) << (i * 32);
        v2 |= (b.to_bits() as u128) << (i * 32);
    }
    cpu.set_v_q(1, v1);
    cpu.set_v_q(2, v2);
    cpu.set_v_q(
        6,
        (3.5f64.to_bits() as u128) << 64 | (1.25f64.to_bits() as u128),
    );
    cpu.set_v_q(
        7,
        (4.5f64.to_bits() as u128) << 64 | (2.5f64.to_bits() as u128),
    );
    step_n(&mut cpu, &mut mem, code.len() - 1);
    let lane32 = |v: u128, i: u32| f32::from_bits(((v >> (i * 32)) & 0xFFFF_FFFF) as u32);
    let lane64 = |v: u128, i: u32| f64::from_bits(((v >> (i * 64)) & u64::MAX as u128) as u64);
    for i in 0..4u32 {
        let a = i as f32 + 1.0;
        let b = 2.0 * a;
        assert_eq!(lane32(cpu.get_v_q(4), i), a * b);
        assert_eq!(lane32(cpu.get_v_q(3), i), a + b + a * b);
        assert_eq!(lane32(cpu.get_v_q(8), i), a - b);
    }
    assert_eq!(lane64(cpu.get_v_q(5), 0), 3.75);
    assert_eq!(lane64(cpu.get_v_q(5), 1), 8.0);
    assert_eq!(lane64(cpu.get_v_q(9), 0), 1.25 * 2.5);
    assert_eq!(lane64(cpu.get_v_q(9), 1), 3.5 * 4.5);
}

#[test]
fn svc_hook_and_syscall_return_convention() {
    struct TestHooks {
        svc_count: usize,
        last_num: u64,
        last_args: [u64; 6],
        instr_count: usize,
    }
    impl Hooks for TestHooks {
        fn on_svc(&mut self, _cpu: &mut Cpu, number: u64, args: [u64; 6]) {
            self.svc_count += 1;
            self.last_num = number;
            self.last_args = args;
        }
        fn on_instruction(&mut self, _cpu: &mut Cpu, _pc: u64, _instr: u32) {
            self.instr_count += 1;
        }
    }
    let base = 0x1000;
    let code = [
        movz(true, 8, 64, 0),
        movz(true, 0, 1, 0),
        movz(true, 1, 0x2000, 0),
        movz(true, 2, 5, 0),
        svc(0),
        movz(true, 3, 99, 0),
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    let mut hooks = TestHooks {
        svc_count: 0,
        last_num: 0,
        last_args: [0; 6],
        instr_count: 0,
    };
    for _ in 0..4 {
        assert_eq!(step(&mut cpu, &mut mem, &mut hooks).unwrap(), Step::Continue);
    }
    let svc_pc = cpu.pc;
    let step_res = step(&mut cpu, &mut mem, &mut hooks).unwrap();
    assert_eq!(
        step_res,
        Step::Syscall {
            number: 64,
            args: [1, 0x2000, 5, 0, 0, 0]
        }
    );
    assert_eq!(cpu.pc, svc_pc + 4);
    assert_eq!(hooks.svc_count, 1);
    assert_eq!(hooks.last_num, 64);
    assert_eq!(hooks.last_args[2], 5);
    assert_eq!(hooks.instr_count, 5);
    cpu.set_syscall_return(5);
    assert_eq!(cpu.x(0), 5);
    assert_eq!(cpu.return_value(), 5);

    // All x0..x5 argument slots and x8 number.
    let mut cpu2 = cpu_at(base + 16);
    for i in 0..6u32 {
        cpu2.set_x(i, 0x1111 * (i + 1) as u64);
    }
    cpu2.set_x(8, 214);
    let mut hooks2 = ();
    match step(&mut cpu2, &mut mem, &mut hooks2).unwrap() {
        Step::Syscall { number, args } => {
            assert_eq!(number, 214);
            assert_eq!(args, [0x1111, 0x2222, 0x3333, 0x4444, 0x5555, 0x6666]);
        }
        other => panic!("expected syscall, got {other:?}"),
    }
    cpu2.set_syscall_return(-2);
    assert_eq!(cpu2.x(0), (-2i64) as u64);
}

#[test]
fn system_registers_hints_and_barriers() {
    let base = 0x1000;
    let code = [
        movz(true, 0, 0x1234, 0),
        msr_tpidr(0),
        mrs_tpidr(1),
        msr_nzcv(0),
        mrs_nzcv(2),
        movz(true, 3, 0x4000, 0),
        msr_fpcr(3),
        mrs_fpcr(4),
        NOP,
        YIELD,
        WFE,
        WFI,
        DMB_SY,
        DSB_SY,
        ISB,
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    step_n(&mut cpu, &mut mem, code.len());
    assert_eq!(cpu.x(1), 0x1234);
    assert_eq!(cpu.x(2), 0);
    assert_eq!(cpu.x(4), 0x4000);
    assert_eq!(cpu.fpcr, 0x4000);
}

#[test]
fn unsupported_instruction_and_alignment_faults() {
    let base = 0x1000;
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &[0x0000_0000, NOP]);
    let mut cpu = cpu_at(base);
    let mut hooks = ();
    let fault = step(&mut cpu, &mut mem, &mut hooks).unwrap_err();
    assert_eq!(fault.pc, base);
    assert_eq!(fault.opcode, 0);
    assert_eq!(fault.kind, FaultKind::Unsupported);
    assert!(!fault.message.is_empty());

    cpu.pc = base + 2;
    let fault = step(&mut cpu, &mut mem, &mut hooks).unwrap_err();
    assert_eq!(fault.pc, base + 2);
    assert_eq!(fault.kind, FaultKind::PcAlignment(base + 2));

    let mut mem2 = GuestMemory::new();
    map_code(&mut mem2, base, &[adr(10, 2), br(10)]);
    let mut cpu2 = cpu_at(base);
    step(&mut cpu2, &mut mem2, &mut hooks).unwrap();
    let fault = step(&mut cpu2, &mut mem2, &mut hooks).unwrap_err();
    assert_eq!(fault.kind, FaultKind::PcAlignment(base + 2));

    let mut mem3 = GuestMemory::new();
    let mut cpu3 = cpu_at(0x50000);
    let fault = step(&mut cpu3, &mut mem3, &mut hooks).unwrap_err();
    assert_eq!(fault.pc, 0x50000);
    assert_eq!(fault.opcode, 0);
    assert!(matches!(fault.kind, FaultKind::Memory { .. }));

    let mut mem4 = GuestMemory::new();
    map_code(&mut mem4, base, &[0xD53B_0000]);
    let mut cpu4 = cpu_at(base);
    let fault = step(&mut cpu4, &mut mem4, &mut hooks).unwrap_err();
    assert_eq!(fault.pc, base);
    assert_eq!(fault.opcode, 0xD53B_0000);
    assert!(matches!(fault.kind, FaultKind::Unsupported));
}

#[test]
fn simd_crypto_regression_ext_tbl_sli_and_sp_logic() {
    let base = 0x1000;
    // 1) SLI v6.4s, v4.4s, #25 (0x6f395486) preserving low 25 bits of v6
    // 2) USHR v6.4s, v4.4s, #7 (0x6f390486)
    // 3) EXT v2.16b, v0.16b, v1.16b, #3 (odd imm4 -> bit 11 set)
    // 4) TBL v3.16b, {v0.16b}, v1.16b (Rn=0 table, Rm=1 indices)
    // 5) AND sp, x0, #0xfffffffffffffff0 (sf=1, opc=0, N=1, immr=4, imms=59, rn=0, rd=31)
    let ext_v2_v0_v1_3 = 0x6E01_0000u32 | (3 << 11) | (0 << 5) | 2;
    let tbl_v3_v0_v1 = 0x4E01_0000u32 | (0 << 5) | 3; // len=0 (1 reg), tbx=0
    let ushr_v6_v4_7 = 0x6F39_0486u32;
    let sli_v6_v4_25 = 0x6F39_5486u32;
    let and_sp_align16 = 0x927C_EC00u32 | 31; // AND sp, x0, #~0xf
    // 6) RBIT v5.16b, v4.16b (Q=1, U=1, size=01, opcode=00101, rn=4, rd=5)
    let rbit_v5_v4 = 0x6E60_5885u32;
    // 7) CMLE v7.4s, v4.4s, #0 (Q=1, U=1, size=10, opcode=01001, rn=4, rd=7)
    let cmle_v7_v4 = 0x6EA0_9887u32;
    let code = [
        ushr_v6_v4_7,
        sli_v6_v4_25,
        ext_v2_v0_v1_3,
        tbl_v3_v0_v1,
        and_sp_align16,
        rbit_v5_v4,
        cmle_v7_v4,
        NOP,
    ];
    let mut mem = GuestMemory::new();
    map_code(&mut mem, base, &code);
    let mut cpu = cpu_at(base);
    cpu.set_x(0, 0x1234_5678_9ABC_DEF9);
    cpu.set_sp(0x2000_0000);
    let v0_bytes: [u8; 16] = [0x10,0x11,0x12,0x13,0x14,0x15,0x16,0x17,0x18,0x19,0x1A,0x1B,0x1C,0x1D,0x1E,0x1F];
    let v1_bytes: [u8; 16] = [15,14,13,12,11,10,9,8,7,6,5,4,3,2,1,0];
    cpu.set_v_q(0, u128::from_le_bytes(v0_bytes));
    cpu.set_v_q(1, u128::from_le_bytes(v1_bytes));
    let w0: u32 = 0x8765_4321;
    let w1: u32 = 0x0000_0000;
    let w2: u32 = 0xFFFF_FFFF; // -1 <= 0
    let w3: u32 = 0x7FFF_FFFF; // +max > 0
    let mut v4_bytes = [0u8; 16];
    v4_bytes[0..4].copy_from_slice(&w0.to_le_bytes());
    v4_bytes[4..8].copy_from_slice(&w1.to_le_bytes());
    v4_bytes[8..12].copy_from_slice(&w2.to_le_bytes());
    v4_bytes[12..16].copy_from_slice(&w3.to_le_bytes());
    cpu.set_v_q(4, u128::from_le_bytes(v4_bytes));
    cpu.set_v_q(6, u128::MAX); // ensure SLI preserves low 25 bits of USHR output, not old v6

    step_n(&mut cpu, &mut mem, code.len() - 1);

    // USHR #7 + SLI #25 == ROR(w, 7)
    let v6 = cpu.get_v_q(6).to_le_bytes();
    assert_eq!(u32::from_le_bytes(v6[0..4].try_into().unwrap()), w0.rotate_right(7));
    assert_eq!(u32::from_le_bytes(v6[8..12].try_into().unwrap()), w2.rotate_right(7));
    assert_eq!(u32::from_le_bytes(v6[12..16].try_into().unwrap()), w3.rotate_right(7));

    // EXT #3
    let v2 = cpu.get_v_q(2).to_le_bytes();
    assert_eq!(&v2[..13], &v0_bytes[3..16]);
    assert_eq!(&v2[13..16], &v1_bytes[0..3]);

    // TBL {v0}, v1 (reverses v0)
    let v3 = cpu.get_v_q(3).to_le_bytes();
    let mut exp_tbl = v0_bytes;
    exp_tbl.reverse();
    assert_eq!(v3, exp_tbl);

    // AND sp, x0, #~0xf
    assert_eq!(cpu.sp, 0x1234_5678_9ABC_DEF0);

    // RBIT bytewise
    let v5 = cpu.get_v_q(5).to_le_bytes();
    assert_eq!(v5[0], v4_bytes[0].reverse_bits());
    assert_eq!(v5[15], v4_bytes[15].reverse_bits());

    // CMLE #0 signed 32-bit
    let v7 = cpu.get_v_q(7).to_le_bytes();
    assert_eq!(u32::from_le_bytes(v7[0..4].try_into().unwrap()), 0xFFFF_FFFF); // -...
    assert_eq!(u32::from_le_bytes(v7[4..8].try_into().unwrap()), 0xFFFF_FFFF); // 0
    assert_eq!(u32::from_le_bytes(v7[8..12].try_into().unwrap()), 0xFFFF_FFFF); // -1
    assert_eq!(u32::from_le_bytes(v7[12..16].try_into().unwrap()), 0x0000_0000); // +max
}
