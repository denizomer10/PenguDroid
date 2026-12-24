//! Minimal ELF64 AArch64 loader.
//!
//! Supports little-endian ELF64 `ET_DYN` and `ET_EXEC` files with
//! `e_machine == EM_AARCH64` (183). Segments are placed into a
//! [`GuestMemory`] sparse page map, dynamic symbols/strings are parsed, and
//! RELA relocations are applied using a caller supplied resolver callback.

use crate::cpu::Cpu;
use crate::interpreter::{Hooks, Step, step};
use crate::memory::GuestMemory;
use std::collections::BTreeMap;
use std::fmt;

pub const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
pub const ELFCLASS64: u8 = 2;
pub const ELFDATA2LSB: u8 = 1;
pub const EV_CURRENT: u8 = 1;
pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;
pub const EM_AARCH64: u16 = 183;

pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;

pub const SHT_DYNSYM: u32 = 11;

pub const PT_LOAD_F_X: u32 = 1;
pub const PT_LOAD_F_W: u32 = 2;
pub const PT_LOAD_F_R: u32 = 4;

pub const SHN_UNDEF: u16 = 0;
pub const SHN_ABS: u16 = 0xFFF1;

pub const DT_NULL: u64 = 0;
pub const DT_PLTRELSZ: u64 = 2;
pub const DT_HASH: u64 = 4;
pub const DT_STRTAB: u64 = 5;
pub const DT_SYMTAB: u64 = 6;
pub const DT_RELA: u64 = 7;
pub const DT_RELASZ: u64 = 8;
pub const DT_RELAENT: u64 = 9;
pub const DT_STRSZ: u64 = 10;
pub const DT_SYMENT: u64 = 11;
pub const DT_INIT: u64 = 12;
pub const DT_FINI: u64 = 13;
pub const DT_SONAME: u64 = 14;
pub const DT_PLTREL: u64 = 20;
pub const DT_JMPREL: u64 = 23;
pub const DT_INIT_ARRAY: u64 = 25;
pub const DT_FINI_ARRAY: u64 = 26;
pub const DT_INIT_ARRAYSZ: u64 = 27;
pub const DT_FINI_ARRAYSZ: u64 = 28;
pub const DT_GNU_HASH: u64 = 0x6FFFFEF5;

pub const R_AARCH64_NONE: u32 = 0;
pub const R_AARCH64_ABS64: u32 = 257;
pub const R_AARCH64_ABS32: u32 = 258;
pub const R_AARCH64_GLOB_DAT: u32 = 1025;
pub const R_AARCH64_JUMP_SLOT: u32 = 1026;
pub const R_AARCH64_RELATIVE: u32 = 1027;
pub const R_AARCH64_IRELATIVE: u32 = 1032;
/// Non-standard/legacy alias accepted as RELATIVE as requested by some
/// callers (the architecturally correct AArch64 value is 1027).
pub const R_AARCH64_RELATIVE_ALT: u32 = 64;

/// Default load bias used for ET_DYN images whose link-time base is zero.
pub const DEFAULT_LOAD_BIAS: u64 = 0x1_0000_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Elf64Error {
    TooShort(String),
    BadMagic,
    NotElf64(u8),
    NotLittleEndian(u8),
    UnsupportedVersion(u8),
    UnsupportedType(u16),
    UnsupportedMachine(u16),
    Malformed(String),
    Memory(String),
    UnresolvedSymbol(String),
    UnsupportedRelocation { r_type: u32, offset: u64 },
    Relocation { offset: u64, message: String },
}

impl fmt::Display for Elf64Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Elf64Error::TooShort(m) => write!(f, "ELF image too short: {m}"),
            Elf64Error::BadMagic => write!(f, "not an ELF file (bad magic)"),
            Elf64Error::NotElf64(c) => write!(f, "unsupported ELF class {c} (expected ELF64)"),
            Elf64Error::NotLittleEndian(d) => {
                write!(f, "unsupported ELF data encoding {d} (expected little endian)")
            }
            Elf64Error::UnsupportedVersion(v) => write!(f, "unsupported ELF version {v}"),
            Elf64Error::UnsupportedType(t) => write!(f, "unsupported ELF type {t}"),
            Elf64Error::UnsupportedMachine(m) => write!(f, "unsupported ELF machine {m}"),
            Elf64Error::Malformed(m) => write!(f, "malformed ELF: {m}"),
            Elf64Error::Memory(m) => write!(f, "ELF memory mapping error: {m}"),
            Elf64Error::UnresolvedSymbol(s) => write!(f, "unresolved ELF symbol: {s}"),
            Elf64Error::UnsupportedRelocation { r_type, offset } => {
                write!(
                    f,
                    "unsupported AArch64 relocation type {r_type} at offset 0x{offset:x}"
                )
            }
            Elf64Error::Relocation { offset, message } => {
                write!(f, "relocation at offset 0x{offset:x} failed: {message}")
            }
        }
    }
}

impl std::error::Error for Elf64Error {}

/// Resolver callback for imported symbols.
pub trait SymbolResolver {
    fn resolve(&mut self, symbol: &str) -> Option<u64>;
}

impl<F> SymbolResolver for F
where
    F: FnMut(&str) -> Option<u64>,
{
    fn resolve(&mut self, symbol: &str) -> Option<u64> {
        self(symbol)
    }
}

/// Resolver that never resolves anything.
pub struct NullResolver;

impl SymbolResolver for NullResolver {
    fn resolve(&mut self, _symbol: &str) -> Option<u64> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSegment {
    /// Link-time virtual address from the program header.
    pub link_vaddr: u64,
    /// Biased virtual address where the segment was mapped.
    pub vaddr: u64,
    pub memsz: u64,
    pub filesz: u64,
    pub offset: u64,
    pub flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elf64Symbol {
    pub name: String,
    pub info: u8,
    pub other: u8,
    pub shndx: u16,
    pub raw_value: u64,
    /// Biased symbol address for defined symbols, zero for undefined imports.
    pub value: u64,
    pub size: u64,
}

impl Elf64Symbol {
    pub fn bind(&self) -> u8 {
        self.info >> 4
    }

    pub fn sym_type(&self) -> u8 {
        self.info & 0xF
    }

    pub fn is_defined(&self) -> bool {
        self.shndx != SHN_UNDEF
    }
}

/// Result of loading an ELF64 AArch64 image.
#[derive(Debug, Clone)]
pub struct LoadedModule {
    pub e_type: u16,
    /// Link-time base address (minimum `p_vaddr` of PT_LOAD segments).
    pub link_base: u64,
    /// Biased base address (minimum loaded address).
    pub base: u64,
    /// Bias added to link-time virtual addresses.
    pub load_bias: u64,
    /// Biased entry point.
    pub entry: u64,
    pub segments: Vec<LoadedSegment>,
    pub symbols: Vec<Elf64Symbol>,
    pub soname: Option<String>,
    pub init: Option<u64>,
    pub fini: Option<u64>,
    pub init_array: Vec<u64>,
    pub fini_array: Vec<u64>,
    pub dynamic: BTreeMap<u64, u64>,
    pub resolved_imports: BTreeMap<String, u64>,
}

impl LoadedModule {
    /// Look up a defined symbol by name. Undefined symbols that were resolved
    /// through the loader callback are also returned.
    pub fn symbol_address(&self, name: &str) -> Option<u64> {
        for sym in &self.symbols {
            if sym.name == name && sym.is_defined() {
                return Some(sym.value);
            }
        }
        self.resolved_imports.get(name).copied()
    }

    /// Return all initialisation functions in execution order (DT_INIT first,
    /// then DT_INIT_ARRAY entries).
    pub fn init_functions(&self) -> Vec<u64> {
        let mut out = Vec::new();
        if let Some(init) = self.init {
            out.push(init);
        }
        out.extend(self.init_array.iter().copied().filter(|&a| a != 0));
        out
    }

    /// Invoke `func` using the interpreter and return its x0 result when it
    /// executes RET. `max_steps` guards against infinite loops.
    pub fn invoke_function<H: Hooks + ?Sized>(
        &self,
        cpu: &mut Cpu,
        memory: &mut GuestMemory,
        hooks: &mut H,
        func: u64,
        max_steps: usize,
    ) -> Result<u64, crate::interpreter::Fault> {
        // A real call sets LR to a return address. We use a synthetic,
        // 4-byte-aligned sentinel so nested RETs inside the callee can be
        // distinguished from the final return to the caller.
        let old_lr = cpu.x(30);
        cpu.set_x(30, CALL_RETURN_SENTINEL);
        cpu.pc = func;
        let result = (|| {
            for _ in 0..max_steps {
                match step(cpu, memory, hooks) {
                    Ok(Step::Return) if cpu.pc == CALL_RETURN_SENTINEL => {
                        return Ok(cpu.x(0));
                    }
                    Ok(Step::Return) | Ok(Step::Continue) | Ok(Step::Syscall { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
            Err(crate::interpreter::Fault::other(
                cpu.pc,
                memory.read_u32(cpu.pc).unwrap_or(0),
                format!("step limit ({max_steps}) exceeded invoking function at 0x{func:x}"),
            ))
        })();
        cpu.set_x(30, old_lr);
        result
    }

    /// Run DT_INIT and all DT_INIT_ARRAY functions via the interpreter.
    pub fn run_initializers<H: Hooks + ?Sized>(
        &self,
        cpu: &mut Cpu,
        memory: &mut GuestMemory,
        hooks: &mut H,
        max_steps_each: usize,
    ) -> Result<(), crate::interpreter::Fault> {
        for f in self.init_functions() {
            self.invoke_function(cpu, memory, hooks, f, max_steps_each)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ELF parsing helpers
// ---------------------------------------------------------------------------

fn rd_u16(img: &[u8], off: usize) -> Result<u16, Elf64Error> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| Elf64Error::TooShort("offset overflow".into()))?;
    let b = img
        .get(off..end)
        .ok_or_else(|| Elf64Error::TooShort(format!("missing u16 at 0x{off:x}")))?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn rd_u32(img: &[u8], off: usize) -> Result<u32, Elf64Error> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| Elf64Error::TooShort("offset overflow".into()))?;
    let b = img
        .get(off..end)
        .ok_or_else(|| Elf64Error::TooShort(format!("missing u32 at 0x{off:x}")))?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn rd_u64(img: &[u8], off: usize) -> Result<u64, Elf64Error> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| Elf64Error::TooShort("offset overflow".into()))?;
    let b = img
        .get(off..end)
        .ok_or_else(|| Elf64Error::TooShort(format!("missing u64 at 0x{off:x}")))?;
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn checked_slice(img: &[u8], off: u64, size: u64) -> Result<&[u8], Elf64Error> {
    let start = usize::try_from(off)
        .map_err(|_| Elf64Error::Malformed(format!("offset 0x{off:x} out of range")))?;
    let len = usize::try_from(size)
        .map_err(|_| Elf64Error::Malformed(format!("size {size} out of range")))?;
    let end = start
        .checked_add(len)
        .ok_or_else(|| Elf64Error::Malformed("file range overflow".into()))?;
    img.get(start..end)
        .ok_or_else(|| Elf64Error::Malformed(format!("file range 0x{start:x}..0x{end:x} out of bounds")))
}

fn vaddr_add_bias(vaddr: u64, bias: u64) -> Result<u64, Elf64Error> {
    vaddr
        .checked_add(bias)
        .ok_or_else(|| Elf64Error::Malformed(format!("address overflow 0x{vaddr:x} + 0x{bias:x}")))
}

fn read_c_string(mem: &GuestMemory, addr: u64, max_len: usize) -> Result<String, Elf64Error> {
    let mut bytes = Vec::new();
    for i in 0..max_len {
        let a = addr
            .checked_add(i as u64)
            .ok_or_else(|| Elf64Error::Malformed("string address overflow".into()))?;
        let b = mem
            .read_u8(a)
            .map_err(|e| Elf64Error::Memory(format!("reading string at 0x{a:x}: {e}")))?;
        if b == 0 {
            return String::from_utf8(bytes)
                .map_err(|_| Elf64Error::Malformed("non-UTF8 symbol/string table entry".into()));
        }
        bytes.push(b);
    }
    Err(Elf64Error::Malformed(format!(
        "unterminated string at 0x{addr:x}"
    )))
}

struct ProgramHeader {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
    p_memsz: u64,
}

fn parse_program_headers(img: &[u8]) -> Result<Vec<ProgramHeader>, Elf64Error> {
    let phoff = rd_u64(img, 32)?;
    let phentsize = rd_u16(img, 54)? as usize;
    let phnum = rd_u16(img, 56)? as usize;
    if phnum == 0 {
        return Ok(Vec::new());
    }
    if phentsize < 56 {
        return Err(Elf64Error::Malformed(format!(
            "e_phentsize {phentsize} is smaller than 56"
        )));
    }
    let mut out = Vec::with_capacity(phnum);
    for i in 0..phnum {
        let off64 = phoff
            .checked_add((i as u64).checked_mul(phentsize as u64).ok_or_else(|| {
                Elf64Error::Malformed("program header offset overflow".into())
            })?)
            .ok_or_else(|| Elf64Error::Malformed("program header offset overflow".into()))?;
        let off = usize::try_from(off64)
            .map_err(|_| Elf64Error::Malformed("program header offset out of range".into()))?;
        checked_slice(img, off64, 56)?;
        out.push(ProgramHeader {
            p_type: rd_u32(img, off)?,
            p_flags: rd_u32(img, off + 4)?,
            p_offset: rd_u64(img, off + 8)?,
            p_vaddr: rd_u64(img, off + 16)?,
            p_filesz: rd_u64(img, off + 32)?,
            p_memsz: rd_u64(img, off + 40)?,
        });
    }
    Ok(out)
}

fn parse_dynamic(img: &[u8], phdr: &ProgramHeader) -> Result<BTreeMap<u64, u64>, Elf64Error> {
    let bytes = checked_slice(img, phdr.p_offset, phdr.p_filesz)?;
    let mut map = BTreeMap::new();
    let mut off = 0usize;
    while off + 16 <= bytes.len() {
        let tag = u64::from_le_bytes([
            bytes[off],
            bytes[off + 1],
            bytes[off + 2],
            bytes[off + 3],
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ]);
        let val = u64::from_le_bytes([
            bytes[off + 8],
            bytes[off + 9],
            bytes[off + 10],
            bytes[off + 11],
            bytes[off + 12],
            bytes[off + 13],
            bytes[off + 14],
            bytes[off + 15],
        ]);
        off += 16;
        if tag == DT_NULL {
            break;
        }
        map.insert(tag, val);
    }
    Ok(map)
}

fn dynsym_count_from_sections(img: &[u8]) -> Option<u64> {
    let shoff = rd_u64(img, 40).ok()?;
    let shentsize = rd_u16(img, 58).ok()? as usize;
    let shnum = rd_u16(img, 60).ok()? as usize;
    if shoff == 0 || shnum == 0 || shentsize < 64 {
        return None;
    }
    for i in 0..shnum {
        let off64 = shoff.checked_add((i as u64).checked_mul(shentsize as u64)?)?;
        let off = usize::try_from(off64).ok()?;
        let bytes = img.get(off..off.checked_add(64)?)?;
        let sh_type = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if sh_type == SHT_DYNSYM {
            let sh_size = u64::from_le_bytes([
                bytes[32], bytes[33], bytes[34], bytes[35], bytes[36], bytes[37], bytes[38],
                bytes[39],
            ]);
            return Some(sh_size / 24);
        }
    }
    None
}

fn dynsym_count_from_hash(mem: &GuestMemory, addr: u64) -> Result<u64, Elf64Error> {
    let _nbucket = mem
        .read_u32(addr)
        .map_err(|e| Elf64Error::Memory(format!("reading SysV hash: {e}")))?;
    let nchain = mem
        .read_u32(addr + 4)
        .map_err(|e| Elf64Error::Memory(format!("reading SysV hash: {e}")))?;
    Ok(nchain as u64)
}

fn dynsym_count_from_gnu_hash(mem: &GuestMemory, addr: u64) -> Result<u64, Elf64Error> {
    let rd32 = |a: u64| -> Result<u32, Elf64Error> {
        mem.read_u32(a)
            .map_err(|e| Elf64Error::Memory(format!("reading GNU hash: {e}")))
    };
    let nbuckets = rd32(addr)? as u64;
    let symoffset = rd32(addr + 4)? as u64;
    let bloom_size = rd32(addr + 8)? as u64;
    if bloom_size > 1_000_000 || nbuckets > 1_000_000 {
        return Err(Elf64Error::Malformed("GNU hash table too large".into()));
    }
    let buckets_addr = addr
        .checked_add(16)
        .and_then(|a| a.checked_add(bloom_size.checked_mul(8)?))
        .ok_or_else(|| Elf64Error::Malformed("GNU hash address overflow".into()))?;
    let chains_addr = buckets_addr
        .checked_add(nbuckets.checked_mul(4).ok_or_else(|| {
            Elf64Error::Malformed("GNU hash bucket table overflow".into())
        })?)
        .ok_or_else(|| Elf64Error::Malformed("GNU hash address overflow".into()))?;
    let mut max_sym = symoffset;
    for i in 0..nbuckets {
        let bucket = rd32(buckets_addr + i * 4)? as u64;
        if bucket == 0 {
            continue;
        }
        if bucket < symoffset {
            continue;
        }
        let mut idx = bucket;
        let mut guard = 0u64;
        loop {
            guard += 1;
            if guard > 1_000_000 {
                return Err(Elf64Error::Malformed("GNU hash chain loop".into()));
            }
            let chain_off = (idx - symoffset)
                .checked_mul(4)
                .and_then(|d| chains_addr.checked_add(d))
                .ok_or_else(|| Elf64Error::Malformed("GNU hash chain overflow".into()))?;
            let hash = rd32(chain_off)?;
            if hash & 1 != 0 {
                if idx + 1 > max_sym {
                    max_sym = idx + 1;
                }
                break;
            }
            idx += 1;
        }
    }
    if nbuckets == 0 {
        Ok(0)
    } else {
        Ok(max_sym)
    }
}

fn parse_symbols(
    image: &[u8],
    mem: &GuestMemory,
    dynamic: &BTreeMap<u64, u64>,
    bias: u64,
) -> Result<Vec<Elf64Symbol>, Elf64Error> {
    let symtab = dynamic.get(&DT_SYMTAB).copied();
    let strtab = dynamic.get(&DT_STRTAB).copied();
    let (symtab_vaddr, strtab_vaddr) = match (symtab, strtab) {
        (None, None) => return Ok(Vec::new()),
        (Some(s), Some(t)) => (s, t),
        _ => {
            return Err(Elf64Error::Malformed(
                "DT_SYMTAB and DT_STRTAB must both be present".into(),
            ));
        }
    };
    let symtab_addr = vaddr_add_bias(symtab_vaddr, bias)?;
    let strtab_addr = vaddr_add_bias(strtab_vaddr, bias)?;

    let mut count: Option<u64> = dynsym_count_from_sections(image);
    if count.is_none() {
        if let Some(hash_vaddr) = dynamic.get(&DT_HASH).copied() {
            let hash_addr = vaddr_add_bias(hash_vaddr, bias)?;
            count = Some(dynsym_count_from_hash(mem, hash_addr)?);
        }
    }
    if count.is_none() {
        if let Some(gnu_vaddr) = dynamic.get(&DT_GNU_HASH).copied() {
            let gnu_addr = vaddr_add_bias(gnu_vaddr, bias)?;
            count = Some(dynsym_count_from_gnu_hash(mem, gnu_addr)?);
        }
    }
    let count = count.unwrap_or_else(|| {
        if strtab_vaddr > symtab_vaddr {
            (strtab_vaddr - symtab_vaddr) / 24
        } else {
            0
        }
    });
    if count > 1_000_000 {
        return Err(Elf64Error::Malformed(format!(
            "dynamic symbol table too large ({count} entries)"
        )));
    }

    let mut symbols = Vec::with_capacity(count as usize);
    for i in 0..count {
        let entry_addr = symtab_addr
            .checked_add(i.checked_mul(24).ok_or_else(|| {
                Elf64Error::Malformed("symbol table address overflow".into())
            })?)
            .ok_or_else(|| Elf64Error::Malformed("symbol table address overflow".into()))?;
        let b = mem
            .read_slice(entry_addr, 24)
            .map_err(|e| Elf64Error::Memory(format!("reading dynamic symbol {i}: {e}")))?;
        let st_name = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64;
        let st_info = b[4];
        let st_other = b[5];
        let st_shndx = u16::from_le_bytes([b[6], b[7]]);
        let st_value = u64::from_le_bytes([
            b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
        ]);
        let st_size = u64::from_le_bytes([
            b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23],
        ]);
        let name = if st_name == 0 {
            String::new()
        } else {
            let name_addr = strtab_addr
                .checked_add(st_name)
                .ok_or_else(|| Elf64Error::Malformed("symbol name address overflow".into()))?;
            read_c_string(mem, name_addr, 4096)?
        };
        let value = if st_shndx == SHN_UNDEF {
            0
        } else if st_shndx == SHN_ABS {
            st_value
        } else {
            st_value.wrapping_add(bias)
        };
        symbols.push(Elf64Symbol {
            name,
            info: st_info,
            other: st_other,
            shndx: st_shndx,
            raw_value: st_value,
            value,
            size: st_size,
        });
    }
    Ok(symbols)
}

fn resolve_symbol(
    symbols: &[Elf64Symbol],
    resolver: &mut dyn SymbolResolver,
    resolved_imports: &mut BTreeMap<String, u64>,
    sym_index: u32,
) -> Result<u64, Elf64Error> {
    if sym_index == 0 {
        return Ok(0);
    }
    let sym = symbols.get(sym_index as usize).ok_or_else(|| {
        Elf64Error::Malformed(format!(
            "relocation references out-of-range symbol index {sym_index}"
        ))
    })?;
    if sym.is_defined() {
        return Ok(sym.value);
    }
    let name = sym.name.clone();
    if let Some(addr) = resolved_imports.get(&name).copied() {
        return Ok(addr);
    }
    match resolver.resolve(&name) {
        Some(addr) => {
            resolved_imports.insert(name, addr);
            Ok(addr)
        }
        None => Err(Elf64Error::UnresolvedSymbol(name)),
    }
}

const CALL_RETURN_SENTINEL: u64 = 0xFFFF_FFFF_FFFF_FFF0;

fn invoke_irelative(
    resolver_addr: u64,
    mem: &mut GuestMemory,
) -> Result<u64, Elf64Error> {
    // Allocate a small temporary stack well above typical ELF load addresses.
    const STACK_TOP: u64 = 0x0000_7FFF_0000_0000;
    const STACK_SIZE: u64 = 0x1_0000;
    let stack_base = STACK_TOP - STACK_SIZE;
    mem.allocate_range(stack_base, STACK_SIZE)
        .map_err(|e| Elf64Error::Relocation {
            offset: resolver_addr,
            message: format!("cannot map IRELATIVE stack: {e}"),
        })?;
    let mut cpu = Cpu::new();
    cpu.sp = STACK_TOP - 16;
    cpu.set_x(30, CALL_RETURN_SENTINEL);
    cpu.pc = resolver_addr;
    let mut hooks = ();
    for _ in 0..1_000_000 {
        match step(&mut cpu, mem, &mut hooks) {
            Ok(Step::Return) if cpu.pc == CALL_RETURN_SENTINEL => return Ok(cpu.x(0)),
            Ok(Step::Return) | Ok(Step::Continue) | Ok(Step::Syscall { .. }) => {}
            Err(fault) => {
                return Err(Elf64Error::Relocation {
                    offset: resolver_addr,
                    message: format!("IRELATIVE resolver faulted: {fault}"),
                });
            }
        }
    }
    Err(Elf64Error::Relocation {
        offset: resolver_addr,
        message: "IRELATIVE resolver exceeded step limit".into(),
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_rela_table(
    mem: &mut GuestMemory,
    resolver: &mut dyn SymbolResolver,
    symbols: &[Elf64Symbol],
    resolved_imports: &mut BTreeMap<String, u64>,
    table_vaddr: u64,
    table_size: u64,
    table_ent: u64,
    bias: u64,
) -> Result<(), Elf64Error> {
    if table_size == 0 {
        return Ok(());
    }
    let ent = if table_ent == 0 { 24 } else { table_ent };
    if ent < 24 {
        return Err(Elf64Error::Malformed(format!(
            "DT_RELAENT {ent} is smaller than 24"
        )));
    }
    let table_addr = vaddr_add_bias(table_vaddr, bias)?;
    let count = table_size / ent;
    for i in 0..count {
        let off = i * ent;
        let entry_addr = table_addr
            .checked_add(off)
            .ok_or_else(|| Elf64Error::Malformed("relocation table address overflow".into()))?;
        let b = mem
            .read_slice(entry_addr, 24)
            .map_err(|e| Elf64Error::Memory(format!("reading relocation {i}: {e}")))?;
        let r_offset = u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]);
        let r_info = u64::from_le_bytes([
            b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
        ]);
        let addend = i64::from_le_bytes([
            b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23],
        ]);
        let r_type = (r_info & 0xFFFF_FFFF) as u32;
        let r_sym = (r_info >> 32) as u32;
        let target = vaddr_add_bias(r_offset, bias)?;
        match r_type {
            R_AARCH64_NONE => {}
            R_AARCH64_RELATIVE | R_AARCH64_RELATIVE_ALT => {
                let value = bias.wrapping_add(addend as u64);
                mem_write_u64(mem, target, value).map_err(|e| Elf64Error::Memory(format!(
                    "writing RELATIVE relocation at 0x{target:x}: {e}"
                )))?;
            }
            R_AARCH64_ABS64 | R_AARCH64_GLOB_DAT | R_AARCH64_JUMP_SLOT => {
                let s = resolve_symbol(symbols, resolver, resolved_imports, r_sym)?;
                let value = s.wrapping_add(addend as u64);
                mem_write_u64(mem, target, value).map_err(|e| Elf64Error::Memory(format!(
                    "writing relocation type {r_type} at 0x{target:x}: {e}"
                )))?;
            }
            R_AARCH64_ABS32 => {
                let s = resolve_symbol(symbols, resolver, resolved_imports, r_sym)?;
                let value = s.wrapping_add(addend as u64) as u32;
                mem.write_u32(target, value).map_err(|e| Elf64Error::Memory(format!(
                    "writing ABS32 relocation at 0x{target:x}: {e}"
                )))?;
            }
            R_AARCH64_IRELATIVE => {
                let resolver_addr = bias.wrapping_add(addend as u64);
                let value = invoke_irelative(resolver_addr, mem).map_err(|e| {
                    Elf64Error::Relocation {
                        offset: r_offset,
                        message: format!("IRELATIVE: {e}"),
                    }
                })?;
                mem_write_u64(mem, target, value).map_err(|e| Elf64Error::Memory(format!(
                    "writing IRELATIVE result at 0x{target:x}: {e}"
                )))?;
            }
            other => {
                return Err(Elf64Error::UnsupportedRelocation {
                    r_type: other,
                    offset: r_offset,
                });
            }
        }
    }
    Ok(())
}

fn mem_write_u64(mem: &mut GuestMemory, addr: u64, value: u64) -> Result<(), crate::memory::MemoryError> {
    mem.write_u64(addr, value)
}

fn parse_pointer_array(
    mem: &GuestMemory,
    vaddr: u64,
    size: u64,
    bias: u64,
) -> Result<Vec<u64>, Elf64Error> {
    if size == 0 {
        return Ok(Vec::new());
    }
    let addr = vaddr_add_bias(vaddr, bias)?;
    let count = size / 8;
    if count > 1_000_000 {
        return Err(Elf64Error::Malformed(format!(
            "init/fini array too large ({count} entries)"
        )));
    }
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let entry_addr = addr
            .checked_add(i * 8)
            .ok_or_else(|| Elf64Error::Malformed("array address overflow".into()))?;
        let v = mem.read_u64(entry_addr).map_err(|e| {
            Elf64Error::Memory(format!("reading pointer array entry at 0x{entry_addr:x}: {e}"))
        })?;
        out.push(v);
    }
    Ok(out)
}

/// Load an ELF64 AArch64 image into `memory`.
///
/// `load_bias`:
/// * `Some(b)` adds `b` to every link-time virtual address (and entry).
/// * `None` uses bias `0` for `ET_EXEC`, and for `ET_DYN` uses
///   [`DEFAULT_LOAD_BIAS`] when the image's link-time base is zero.
/// * `Some(0)` behaves like `None` only when it would otherwise map page zero
///   (`ET_DYN` with `min_vaddr == 0`); otherwise it maps strictly at `p_vaddr`.
pub fn load_elf64(
    image: &[u8],
    memory: &mut GuestMemory,
    load_bias: Option<u64>,
    resolver: &mut dyn SymbolResolver,
) -> Result<LoadedModule, Elf64Error> {
    if image.len() < 64 {
        return Err(Elf64Error::TooShort(format!(
            "image length {} is smaller than ELF64 header",
            image.len()
        )));
    }
    if image[0..4] != ELF_MAGIC {
        return Err(Elf64Error::BadMagic);
    }
    if image[4] != ELFCLASS64 {
        return Err(Elf64Error::NotElf64(image[4]));
    }
    if image[5] != ELFDATA2LSB {
        return Err(Elf64Error::NotLittleEndian(image[5]));
    }
    if image[6] != EV_CURRENT {
        return Err(Elf64Error::UnsupportedVersion(image[6]));
    }
    let e_type = rd_u16(image, 16)?;
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(Elf64Error::UnsupportedType(e_type));
    }
    let e_machine = rd_u16(image, 18)?;
    if e_machine != EM_AARCH64 {
        return Err(Elf64Error::UnsupportedMachine(e_machine));
    }
    let e_entry = rd_u64(image, 24)?;

    let phdrs = parse_program_headers(image)?;
    let load_phdrs: Vec<&ProgramHeader> = phdrs.iter().filter(|p| p.p_type == PT_LOAD).collect();
    if load_phdrs.is_empty() {
        return Err(Elf64Error::Malformed("no PT_LOAD segments".into()));
    }
    for p in &load_phdrs {
        if p.p_filesz > p.p_memsz {
            return Err(Elf64Error::Malformed(
                "PT_LOAD p_filesz is larger than p_memsz".into(),
            ));
        }
        checked_slice(image, p.p_offset, p.p_filesz)?;
    }
    let min_vaddr = load_phdrs
        .iter()
        .map(|p| p.p_vaddr)
        .min()
        .ok_or_else(|| Elf64Error::Malformed("no PT_LOAD segments".into()))?;

    let requested_bias = load_bias.unwrap_or(0);
    let bias = if requested_bias == 0 && e_type == ET_DYN && min_vaddr == 0 {
        DEFAULT_LOAD_BIAS
    } else {
        requested_bias
    };

    let mut segments = Vec::with_capacity(load_phdrs.len());
    for p in &load_phdrs {
        let loaded_vaddr = vaddr_add_bias(p.p_vaddr, bias)?;
        if p.p_memsz > 0 {
            memory.allocate_range(loaded_vaddr, p.p_memsz).map_err(|e| {
                Elf64Error::Memory(format!(
                    "mapping segment at 0x{loaded_vaddr:x} (size 0x{:x}): {e}",
                    p.p_memsz
                ))
            })?;
            if p.p_filesz > 0 {
                let bytes = checked_slice(image, p.p_offset, p.p_filesz)?;
                memory.write_bytes(loaded_vaddr, bytes).map_err(|e| {
                    Elf64Error::Memory(format!(
                        "copying segment data to 0x{loaded_vaddr:x}: {e}"
                    ))
                })?;
            }
            // Explicitly zero the BSS tail for pages that may have been
            // partially populated by an overlapping segment.
            if p.p_memsz > p.p_filesz {
                let mut pos = p.p_filesz;
                let zeros = [0u8; 4096];
                while pos < p.p_memsz {
                    let chunk = ((p.p_memsz - pos) as usize).min(zeros.len());
                    let addr = loaded_vaddr + pos;
                    memory.write_bytes(addr, &zeros[..chunk]).map_err(|e| {
                        Elf64Error::Memory(format!(
                            "zeroing BSS at 0x{addr:x}: {e}"
                        ))
                    })?;
                    pos += chunk as u64;
                }
            }
        }
        segments.push(LoadedSegment {
            link_vaddr: p.p_vaddr,
            vaddr: loaded_vaddr,
            memsz: p.p_memsz,
            filesz: p.p_filesz,
            offset: p.p_offset,
            flags: p.p_flags,
        });
    }

    let entry = vaddr_add_bias(e_entry, bias)?;
    let link_base = min_vaddr;
    let base = vaddr_add_bias(link_base, bias)?;

    let dynamic = if let Some(dyn_phdr) = phdrs.iter().find(|p| p.p_type == PT_DYNAMIC) {
        parse_dynamic(image, dyn_phdr)?
    } else {
        BTreeMap::new()
    };

    let symbols = parse_symbols(image, memory, &dynamic, bias)?;
    let mut resolved_imports = BTreeMap::new();

    // Apply DT_RELA relocations.
    if let Some(rela_vaddr) = dynamic.get(&DT_RELA).copied() {
        let rela_sz = dynamic.get(&DT_RELASZ).copied().unwrap_or(0);
        let rela_ent = dynamic.get(&DT_RELAENT).copied().unwrap_or(24);
        apply_rela_table(
            memory,
            resolver,
            &symbols,
            &mut resolved_imports,
            rela_vaddr,
            rela_sz,
            rela_ent,
            bias,
        )?;
    }

    // Apply DT_JMPREL (PLT) relocations.
    if let Some(jmprel_vaddr) = dynamic.get(&DT_JMPREL).copied() {
        let jmprel_sz = dynamic.get(&DT_PLTRELSZ).copied().unwrap_or(0);
        apply_rela_table(
            memory,
            resolver,
            &symbols,
            &mut resolved_imports,
            jmprel_vaddr,
            jmprel_sz,
            24,
            bias,
        )?;
    }

    let soname = if let Some(so_off) = dynamic.get(&DT_SONAME).copied() {
        if let Some(strtab_vaddr) = dynamic.get(&DT_STRTAB).copied() {
            let strtab_addr = vaddr_add_bias(strtab_vaddr, bias)?;
            let name_addr = strtab_addr
                .checked_add(so_off)
                .ok_or_else(|| Elf64Error::Malformed("DT_SONAME offset overflow".into()))?;
            Some(read_c_string(memory, name_addr, 4096)?)
        } else {
            return Err(Elf64Error::Malformed(
                "DT_SONAME present without DT_STRTAB".into(),
            ));
        }
    } else {
        None
    };

    let init = match dynamic.get(&DT_INIT).copied() {
        Some(v) => Some(vaddr_add_bias(v, bias)?),
        None => None,
    };
    let fini = match dynamic.get(&DT_FINI).copied() {
        Some(v) => Some(vaddr_add_bias(v, bias)?),
        None => None,
    };
    let init_array = match (
        dynamic.get(&DT_INIT_ARRAY).copied(),
        dynamic.get(&DT_INIT_ARRAYSZ).copied(),
    ) {
        (Some(v), Some(sz)) => parse_pointer_array(memory, v, sz, bias)?,
        _ => Vec::new(),
    };
    let fini_array = match (
        dynamic.get(&DT_FINI_ARRAY).copied(),
        dynamic.get(&DT_FINI_ARRAYSZ).copied(),
    ) {
        (Some(v), Some(sz)) => parse_pointer_array(memory, v, sz, bias)?,
        _ => Vec::new(),
    };

    Ok(LoadedModule {
        e_type,
        link_base,
        base,
        load_bias: bias,
        entry,
        segments,
        symbols,
        soname,
        init,
        fini,
        init_array,
        fini_array,
        dynamic,
        resolved_imports,
    })
}

/// Convenience wrapper using automatic load bias selection.
pub fn load_elf64_auto(
    image: &[u8],
    memory: &mut GuestMemory,
    resolver: &mut dyn SymbolResolver,
) -> Result<LoadedModule, Elf64Error> {
    load_elf64(image, memory, None, resolver)
}
