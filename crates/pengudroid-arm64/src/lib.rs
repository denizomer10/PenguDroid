//! Self-contained AArch64 (ARM64) user-mode ELF loader and interpreter
//! foundation.
//!
//! This crate intentionally has zero external dependencies and only uses
//! `std`. It provides:
//!
//! * [`cpu::Cpu`] — architectural CPU state (GPRs, SP, PC, NZCV, SIMD/FP).
//! * [`memory::GuestMemory`] — sparse 4 KiB page guest memory.
//! * [`interpreter::step`] — an AArch64 interpreter producing [`interpreter::Step`]
//!   events and descriptive [`interpreter::Fault`] diagnostics.
//! * [`elf`] — an ELF64 AArch64 loader with dynamic RELA relocation support.

pub mod cpu;
pub mod elf;
pub mod jit;
pub mod memory;
pub mod interpreter;

pub use cpu::Cpu;
pub use elf::{Elf64Error, LoadedModule, SymbolResolver, load_elf64};
pub use interpreter::{
    Fault, FaultKind, Hooks, InstCache, Step, step,
};
pub use jit::{BlockFn, JitCache};
pub use memory::{GuestMemory, Memory, MemoryError, PAGE_SIZE};
