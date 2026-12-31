//! AArch64 architectural CPU state.

/// Four condition flags packed as `N Z C V` in bits 31..28, matching NZCV.
pub const NZCV_N: u32 = 1 << 31;
pub const NZCV_Z: u32 = 1 << 30;
pub const NZCV_C: u32 = 1 << 29;
pub const NZCV_V: u32 = 1 << 28;

/// AArch64 CPU state.
#[repr(C)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cpu {
    /// X0..X30. Register 31 is the zero register / stack pointer depending on
    /// instruction context and is therefore not stored here.
    pub regs: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// Condition flags in bits 31..28 (`N`, `Z`, `C`, `V`).
    pub nzcv: u32,
    /// 32 128-bit SIMD/FP registers.
    pub v: [u128; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    /// Iteration count executed by the most recent JIT block call (for self-loop chaining).
    pub jit_iters: u64,
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Cpu {
    pub fn new() -> Self {
        Self {
            regs: [0; 31],
            sp: 0,
            pc: 0,
            nzcv: 0,
            v: [0; 32],
            fpcr: 0,
            fpsr: 0,
            tpidr_el0: 0,
            tpidrro_el0: 0,
            jit_iters: 1,
        }
    }

    /// Read Xn; register 31 reads as zero.
    pub fn x(&self, n: u32) -> u64 {
        if n == 31 { 0 } else { self.regs[(n & 31) as usize] }
    }

    /// Write Xn; writes to register 31 are discarded (XZR).
    pub fn set_x(&mut self, n: u32, value: u64) {
        if n != 31 {
            self.regs[(n & 31) as usize] = value;
        }
    }

    /// Read Xn/Wn where register 31 is the stack pointer.
    pub fn x_sp(&self, n: u32) -> u64 {
        if n == 31 { self.sp } else { self.regs[n as usize] }
    }

    /// Write Xn/Wn where register 31 is the stack pointer.
    pub fn set_x_sp(&mut self, n: u32, value: u64) {
        if n == 31 {
            self.sp = value;
        } else {
            self.regs[n as usize] = value;
        }
    }

    pub fn w(&self, n: u32) -> u32 {
        self.x(n) as u32
    }

    pub fn set_w(&mut self, n: u32, value: u32) {
        self.set_x(n, value as u64);
    }

    pub fn get_sp(&self) -> u64 {
        self.sp
    }

    pub fn set_sp(&mut self, value: u64) {
        self.sp = value;
    }

    // ---- SIMD/FP lane helpers -------------------------------------------

    /// Read the low 32 bits of Vn.
    pub fn get_v_s(&self, n: u32) -> u32 {
        self.v[(n & 31) as usize] as u32
    }

    /// Write a 32-bit scalar to Vn, clearing the upper 96 bits.
    pub fn set_v_s(&mut self, n: u32, value: u32) {
        self.v[(n & 31) as usize] = value as u128;
    }

    /// Read the low 64 bits of Vn.
    pub fn get_v_d(&self, n: u32) -> u64 {
        self.v[(n & 31) as usize] as u64
    }

    /// Write a 64-bit scalar to Vn, clearing the upper 64 bits.
    pub fn set_v_d(&mut self, n: u32, value: u64) {
        self.v[(n & 31) as usize] = value as u128;
    }

    /// Read the full 128-bit Vn.
    pub fn get_v_q(&self, n: u32) -> u128 {
        self.v[(n & 31) as usize]
    }

    /// Write the full 128-bit Vn.
    pub fn set_v_q(&mut self, n: u32, value: u128) {
        self.v[(n & 31) as usize] = value;
    }

    pub fn get_v_s_f32(&self, n: u32) -> f32 {
        f32::from_bits(self.get_v_s(n))
    }

    pub fn set_v_s_f32(&mut self, n: u32, value: f32) {
        self.set_v_s(n, value.to_bits());
    }

    pub fn get_v_d_f64(&self, n: u32) -> f64 {
        f64::from_bits(self.get_v_d(n))
    }

    pub fn set_v_d_f64(&mut self, n: u32, value: f64) {
        self.set_v_d(n, value.to_bits());
    }

    // ---- Flags / conditions --------------------------------------------

    pub fn flag_n(&self) -> bool {
        (self.nzcv & NZCV_N) != 0
    }

    pub fn flag_z(&self) -> bool {
        (self.nzcv & NZCV_Z) != 0
    }

    pub fn flag_c(&self) -> bool {
        (self.nzcv & NZCV_C) != 0
    }

    pub fn flag_v(&self) -> bool {
        (self.nzcv & NZCV_V) != 0
    }

    pub fn get_nzcv(&self) -> u32 {
        self.nzcv & 0xF000_0000
    }

    pub fn set_nzcv(&mut self, nzcv: u32) {
        self.nzcv = nzcv & 0xF000_0000;
    }

    /// Set flags from `(n, z, c, v)` booleans.
    pub fn set_flags(&mut self, n: bool, z: bool, c: bool, v: bool) {
        let mut f = 0u32;
        if n {
            f |= NZCV_N;
        }
        if z {
            f |= NZCV_Z;
        }
        if c {
            f |= NZCV_C;
        }
        if v {
            f |= NZCV_V;
        }
        self.nzcv = f;
    }

    /// Evaluate an A64 4-bit condition code against NZCV.
    pub fn condition_holds(&self, cond: u8) -> bool {
        let n = self.flag_n();
        let z = self.flag_z();
        let c = self.flag_c();
        let v = self.flag_v();
        match cond & 0xF {
            0x0 => z,                 // EQ
            0x1 => !z,                // NE
            0x2 => c,                 // CS/HS
            0x3 => !c,                // CC/LO
            0x4 => n,                 // MI
            0x5 => !n,                // PL
            0x6 => v,                 // VS
            0x7 => !v,                // VC
            0x8 => c && !z,           // HI
            0x9 => !c || z,           // LS
            0xA => n == v,            // GE
            0xB => n != v,            // LT
            0xC => !z && (n == v),    // GT
            0xD => z || (n != v),     // LE
            0xE => true,              // AL
            0xF => true,              // NV behaves as AL in A64
            _ => unreachable!(),
        }
    }

    // ---- Syscall / return conventions ----------------------------------

    /// Linux AArch64 syscall number is in x8.
    pub fn syscall_number(&self) -> u64 {
        self.x(8)
    }

    /// Linux AArch64 syscall arguments are in x0..x5.
    pub fn syscall_args(&self) -> [u64; 6] {
        [
            self.x(0),
            self.x(1),
            self.x(2),
            self.x(3),
            self.x(4),
            self.x(5),
        ]
    }

    /// Complete a syscall by writing the signed return value into x0.
    pub fn set_syscall_return(&mut self, ret: i64) {
        self.set_x(0, ret as u64);
    }

    /// Complete a syscall with an unsigned/raw x0 return value.
    pub fn set_syscall_return_raw(&mut self, ret: u64) {
        self.set_x(0, ret);
    }

    /// Read the function return value from x0.
    pub fn return_value(&self) -> u64 {
        self.x(0)
    }

    /// Set the function return value (x0).
    pub fn set_return_value(&mut self, value: u64) {
        self.set_x(0, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_and_lanes() {
        let mut cpu = Cpu::new();
        cpu.set_x(0, 0x1234);
        cpu.set_x(31, 0xdead); // XZR write ignored
        assert_eq!(cpu.x(0), 0x1234);
        assert_eq!(cpu.x(31), 0);
        cpu.set_x_sp(31, 0x8000);
        assert_eq!(cpu.x_sp(31), 0x8000);
        assert_eq!(cpu.sp, 0x8000);

        cpu.set_v_q(5, u128::MAX);
        cpu.set_v_s(5, 0x3f80_0000);
        assert_eq!(cpu.get_v_q(5), 0x3f80_0000);
        cpu.set_v_d(6, 0x4000_0000_0000_0000);
        assert_eq!(cpu.get_v_d_f64(6), 2.0);
        cpu.set_v_d_f64(6, 0.5);
        assert_eq!(cpu.get_v_d(6), 0.5f64.to_bits());
    }

    #[test]
    fn conditions_all_codes() {
        let mut cpu = Cpu::new();
        // N=1, Z=0, C=1, V=0
        cpu.set_flags(true, false, true, false);
        assert!(!cpu.condition_holds(0x0)); // EQ
        assert!(cpu.condition_holds(0x1));  // NE
        assert!(cpu.condition_holds(0x2));  // CS
        assert!(!cpu.condition_holds(0x3)); // CC
        assert!(cpu.condition_holds(0x4));  // MI
        assert!(!cpu.condition_holds(0x5)); // PL
        assert!(!cpu.condition_holds(0x6)); // VS
        assert!(cpu.condition_holds(0x7));  // VC
        assert!(cpu.condition_holds(0x8));  // HI
        assert!(!cpu.condition_holds(0x9)); // LS
        assert!(!cpu.condition_holds(0xA)); // GE
        assert!(cpu.condition_holds(0xB));  // LT
        assert!(!cpu.condition_holds(0xC)); // GT
        assert!(cpu.condition_holds(0xD));  // LE
        assert!(cpu.condition_holds(0xE));  // AL
        assert!(cpu.condition_holds(0xF));  // NV
    }

    #[test]
    fn syscall_state() {
        let mut cpu = Cpu::new();
        cpu.set_x(8, 64);
        cpu.set_x(0, 1);
        cpu.set_x(1, 0x1000);
        assert_eq!(cpu.syscall_number(), 64);
        assert_eq!(cpu.syscall_args()[0], 1);
        assert_eq!(cpu.syscall_args()[1], 0x1000);
        cpu.set_syscall_return(-38);
        assert_eq!(cpu.x(0), (-38i64) as u64);
        cpu.set_return_value(42);
        assert_eq!(cpu.return_value(), 42);
    }
}
