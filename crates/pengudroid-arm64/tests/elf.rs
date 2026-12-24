mod common;

use common::{movz, ret};
use pengudroid_arm64::elf::{
    DEFAULT_LOAD_BIAS, DT_FINI, DT_HASH, DT_INIT, DT_INIT_ARRAY, DT_INIT_ARRAYSZ, DT_JMPREL,
    DT_PLTREL, DT_PLTRELSZ, DT_RELA, DT_RELAENT, DT_RELASZ, DT_SONAME, DT_STRSZ, DT_STRTAB,
    DT_SYMENT, DT_SYMTAB, Elf64Error, NullResolver, R_AARCH64_JUMP_SLOT, R_AARCH64_RELATIVE,
    SymbolResolver, load_elf64,
};
use pengudroid_arm64::{Cpu, GuestMemory, Step, step};

fn put_u16(img: &mut [u8], off: usize, v: u16) {
    img[off..off + 2].copy_from_slice(&v.to_le_bytes());
}
fn put_u32(img: &mut [u8], off: usize, v: u32) {
    img[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
fn put_u64(img: &mut [u8], off: usize, v: u64) {
    img[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
fn put_bytes(img: &mut [u8], off: usize, data: &[u8]) {
    img[off..off + data.len()].copy_from_slice(data);
}

struct Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

fn write_phdr(img: &mut [u8], off: usize, ph: &Phdr) {
    put_u32(img, off, ph.p_type);
    put_u32(img, off + 4, ph.p_flags);
    put_u64(img, off + 8, ph.p_offset);
    put_u64(img, off + 16, ph.p_vaddr);
    put_u64(img, off + 24, ph.p_vaddr); // p_paddr
    put_u64(img, off + 32, ph.p_filesz);
    put_u64(img, off + 40, ph.p_memsz);
    put_u64(img, off + 48, ph.p_align);
}

/// Build a synthetic ET_DYN ELF64 AArch64 image.
///
/// Layout (file offsets):
///   0x000 ELF header
///   0x040 program headers (3 x 56 bytes)
///   0x100 RX segment: vaddr 0x0 (entry code: mov w0,#42; ret)
///   0x200 RW segment: vaddr 0x1000 (GOT/init_array/symtab/strtab/hash/rela)
///   0x500 PT_DYNAMIC: vaddr 0x1300
///   0x600 DT_RELA table  (RELATIVE at 0x1000 -> bias+0x2000,
///                         RELATIVE at 0x1010 init_array -> bias+0x0)
///   0x650 DT_JMPREL table (JUMP_SLOT at 0x1008 -> imported_func)
fn build_test_elf() -> Vec<u8> {
    let mut img = vec![0u8; 0x700];

    // ELF64 header
    img[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    img[4] = 2; // ELFCLASS64
    img[5] = 1; // little endian
    img[6] = 1; // version
    put_u16(&mut img, 16, 3); // ET_DYN
    put_u16(&mut img, 18, 183); // EM_AARCH64
    put_u32(&mut img, 20, 1);
    put_u64(&mut img, 24, 0x0); // e_entry (link-time)
    put_u64(&mut img, 32, 0x40); // e_phoff
    put_u64(&mut img, 40, 0); // e_shoff
    put_u16(&mut img, 52, 64);
    put_u16(&mut img, 54, 56); // e_phentsize
    put_u16(&mut img, 56, 3); // e_phnum
    put_u16(&mut img, 60, 0);
    put_u16(&mut img, 62, 0);

    // Program headers
    write_phdr(
        &mut img,
        0x40,
        &Phdr {
            p_type: 1, // PT_LOAD
            p_flags: 5, // R|X
            p_offset: 0x100,
            p_vaddr: 0x0,
            p_filesz: 0x100,
            p_memsz: 0x100,
            p_align: 0x1000,
        },
    );
    write_phdr(
        &mut img,
        0x40 + 56,
        &Phdr {
            p_type: 1,
            p_flags: 6, // R|W
            p_offset: 0x200,
            p_vaddr: 0x1000,
            p_filesz: 0x4A0,
            p_memsz: 0x500,
            p_align: 0x1000,
        },
    );
    write_phdr(
        &mut img,
        0x40 + 112,
        &Phdr {
            p_type: 2, // PT_DYNAMIC
            p_flags: 6,
            p_offset: 0x500,
            p_vaddr: 0x1300,
            p_filesz: 0x110,
            p_memsz: 0x110,
            p_align: 8,
        },
    );

    // Code segment: mov w0, #42 ; ret
    put_u32(&mut img, 0x100, movz(false, 0, 42, 0));
    put_u32(&mut img, 0x104, ret(30));

    // RW segment data (vaddr 0x1000 -> file 0x200):
    // 0x1000 relative_slot, 0x1008 jump_slot, 0x1010 init_array entry

    // Symbol table at vaddr 0x1100, file 0x300: two entries (null + imported_func)
    // st_name for imported_func = 1
    put_u32(&mut img, 0x300 + 24, 1); // st_name
    img[0x300 + 24 + 4] = 0x12; // STB_GLOBAL (1) | STT_FUNC (2)
    put_u16(&mut img, 0x300 + 24 + 6, 0); // SHN_UNDEF

    // String table at vaddr 0x1200, file 0x400
    let strs = b"\0imported_func\0libtest.so\0";
    put_bytes(&mut img, 0x400, strs);
    let soname_off = 1 + b"imported_func".len() + 1; // 15

    // SysV hash at vaddr 0x1240, file 0x440: nbucket=1, nchain=2
    put_u32(&mut img, 0x440, 1);
    put_u32(&mut img, 0x444, 2);
    put_u32(&mut img, 0x448, 1); // bucket[0]
    put_u32(&mut img, 0x44C, 0); // chain[0]
    put_u32(&mut img, 0x450, 0); // chain[1]

    // Dynamic table at vaddr 0x1300, file 0x500
    let dyn_tags: &[(u64, u64)] = &[
        (DT_HASH, 0x1240),
        (DT_STRTAB, 0x1200),
        (DT_SYMTAB, 0x1100),
        (DT_SYMENT, 24),
        (DT_STRSZ, strs.len() as u64),
        (DT_RELA, 0x1420),
        (DT_RELASZ, 2 * 24),
        (DT_RELAENT, 24),
        (DT_JMPREL, 0x1480),
        (DT_PLTRELSZ, 24),
        (DT_PLTREL, 7),
        (DT_SONAME, soname_off as u64),
        (DT_INIT_ARRAY, 0x1010),
        (DT_INIT_ARRAYSZ, 8),
        (DT_INIT, 0x0),
        (DT_FINI, 0x0),
        (0, 0),
    ];
    for (i, (tag, val)) in dyn_tags.iter().enumerate() {
        put_u64(&mut img, 0x500 + i * 16, *tag);
        put_u64(&mut img, 0x500 + i * 16 + 8, *val);
    }
    // Wait: DT_INIT/DT_FINI with value 0 would be interpreted as functions at
    // bias+0; that is actually the entry code here, which is fine, but we
    // only use init_array in this test. Keep them for tag coverage.

    // DT_RELA at vaddr 0x1420, file 0x620
    // Entry 0: RELATIVE at r_offset 0x1000, addend 0x2000
    put_u64(&mut img, 0x620, 0x1000);
    put_u64(&mut img, 0x628, R_AARCH64_RELATIVE as u64); // r_sym=0, r_type=1027
    put_u64(&mut img, 0x630, 0x2000);
    // Entry 1: RELATIVE at r_offset 0x1010, addend 0
    put_u64(&mut img, 0x638, 0x1010);
    put_u64(&mut img, 0x640, R_AARCH64_RELATIVE as u64);
    put_u64(&mut img, 0x648, 0);

    // DT_JMPREL at vaddr 0x1480, file 0x680
    // JUMP_SLOT at r_offset 0x1008, sym=1
    put_u64(&mut img, 0x680, 0x1008);
    put_u64(&mut img, 0x688, (1u64 << 32) | R_AARCH64_JUMP_SLOT as u64);
    put_u64(&mut img, 0x690, 0);

    img
}

struct MapResolver {
    calls: Vec<String>,
    answer: u64,
}

impl SymbolResolver for MapResolver {
    fn resolve(&mut self, symbol: &str) -> Option<u64> {
        self.calls.push(symbol.to_string());
        if symbol == "imported_func" {
            Some(self.answer)
        } else {
            None
        }
    }
}

#[test]
fn load_synthetic_elf_relocations_symbols_init_and_execute() {
    let image = build_test_elf();
    let mut mem = GuestMemory::new();
    let mut resolver = MapResolver {
        calls: Vec::new(),
        answer: 0xDEAD_BEEF_0000_1234,
    };
    let module = load_elf64(&image, &mut mem, None, &mut resolver).unwrap();
    assert_eq!(module.load_bias, DEFAULT_LOAD_BIAS);
    assert_eq!(module.base, DEFAULT_LOAD_BIAS);
    assert_eq!(module.entry, DEFAULT_LOAD_BIAS);
    assert_eq!(module.e_type, 3);
    assert_eq!(module.segments.len(), 2);
    assert_eq!(module.segments[0].vaddr, DEFAULT_LOAD_BIAS);
    assert_eq!(module.segments[1].vaddr, DEFAULT_LOAD_BIAS + 0x1000);
    assert_eq!(module.segments[1].memsz, 0x500);
    assert_eq!(module.soname.as_deref(), Some("libtest.so"));
    assert_eq!(resolver.calls, vec!["imported_func".to_string()]);

    // RELATIVE relocation applied at 0x1000 with addend 0x2000.
    assert_eq!(
        mem.read_u64(DEFAULT_LOAD_BIAS + 0x1000).unwrap(),
        DEFAULT_LOAD_BIAS + 0x2000
    );
    // JUMP_SLOT resolved through the callback.
    assert_eq!(
        mem.read_u64(DEFAULT_LOAD_BIAS + 0x1008).unwrap(),
        0xDEAD_BEEF_0000_1234
    );
    // init_array entry relocated to the code at bias+0.
    let init_array = module.init_array.clone();
    assert_eq!(init_array, vec![DEFAULT_LOAD_BIAS]);
    assert_eq!(module.symbol_address("imported_func"), Some(0xDEAD_BEEF_0000_1234));
    assert_eq!(module.symbol_address("does_not_exist"), None);
    assert_eq!(module.symbols.len(), 2);
    assert_eq!(module.symbols[1].name, "imported_func");
    assert!(!module.symbols[1].is_defined());

    // Execute from entry: mov w0,#42 ; ret
    let mut cpu = Cpu::new();
    cpu.pc = module.entry;
    let mut hooks = ();
    assert_eq!(step(&mut cpu, &mut mem, &mut hooks).unwrap(), Step::Continue);
    assert_eq!(cpu.x(0), 42);
    assert_eq!(step(&mut cpu, &mut mem, &mut hooks).unwrap(), Step::Return);
    assert_eq!(cpu.x(0), 42);

    // Invoke init array through the interpreter API.
    assert_eq!(module.invoke_function(&mut cpu, &mut mem, &mut hooks, module.init_array[0], 10).unwrap(), 42);
    // run_initializers runs DT_INIT and init_array (both point at same code).
    module.run_initializers(&mut cpu, &mut mem, &mut hooks, 10).unwrap();
    assert_eq!(cpu.x(0), 42);
}

#[test]
fn unresolved_symbol_reports_informative_error() {
    let image = build_test_elf();
    let mut mem = GuestMemory::new();
    struct FailResolver;
    impl SymbolResolver for FailResolver {
        fn resolve(&mut self, _symbol: &str) -> Option<u64> {
            None
        }
    }
    let err = load_elf64(&image, &mut mem, None, &mut FailResolver).unwrap_err();
    match &err {
        Elf64Error::UnresolvedSymbol(name) => assert_eq!(name, "imported_func"),
        other => panic!("unexpected error: {other:?}"),
    }
    let msg = err.to_string();
    assert!(msg.contains("imported_func"), "message was {msg}");
}

#[test]
fn explicit_bias_and_null_resolver() {
    let image = build_test_elf();
    let mut mem = GuestMemory::new();
    let mut resolver = |name: &str| {
        if name == "imported_func" {
            Some(0x1234_0000)
        } else {
            None
        }
    };
    let module = load_elf64(&image, &mut mem, Some(0x2_0000_0000), &mut resolver).unwrap();
    assert_eq!(module.load_bias, 0x2_0000_0000);
    assert_eq!(module.entry, 0x2_0000_0000);
    assert_eq!(
        mem.read_u64(0x2_0000_0000 + 0x1000).unwrap(),
        0x2_0000_2000
    );
    assert_eq!(
        mem.read_u64(0x2_0000_0000 + 0x1008).unwrap(),
        0x1234_0000
    );

    // Bad ELF headers / wrong machine / truncated images.
    let mut bad_magic = image.clone();
    bad_magic[0] = 0;
    let mut mem2 = GuestMemory::new();
    assert_eq!(
        load_elf64(&bad_magic, &mut mem2, None, &mut NullResolver).unwrap_err(),
        Elf64Error::BadMagic
    );
    let mut wrong_machine = image.clone();
    put_u16(&mut wrong_machine, 18, 62); // x86-64
    assert_eq!(
        load_elf64(&wrong_machine, &mut mem2, None, &mut NullResolver).unwrap_err(),
        Elf64Error::UnsupportedMachine(62)
    );
    let mut wrong_class = image.clone();
    wrong_class[4] = 1;
    assert_eq!(
        load_elf64(&wrong_class, &mut mem2, None, &mut NullResolver).unwrap_err(),
        Elf64Error::NotElf64(1)
    );
    assert!(matches!(
        load_elf64(&image[..32], &mut mem2, None, &mut NullResolver),
        Err(Elf64Error::TooShort(_))
    ));
}

#[test]
fn et_exec_loader_simple() {
    // ET_EXEC image with one PT_LOAD at 0x400000 containing mov w0,#7; ret.
    let mut img = vec![0u8; 0x200];
    img[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    img[4] = 2;
    img[5] = 1;
    img[6] = 1;
    put_u16(&mut img, 16, 2); // ET_EXEC
    put_u16(&mut img, 18, 183);
    put_u32(&mut img, 20, 1);
    put_u64(&mut img, 24, 0x400000);
    put_u64(&mut img, 32, 0x40);
    put_u16(&mut img, 52, 64);
    put_u16(&mut img, 54, 56);
    put_u16(&mut img, 56, 1);
    write_phdr(
        &mut img,
        0x40,
        &Phdr {
            p_type: 1,
            p_flags: 5,
            p_offset: 0x100,
            p_vaddr: 0x400000,
            p_filesz: 8,
            p_memsz: 8,
            p_align: 0x1000,
        },
    );
    put_u32(&mut img, 0x100, movz(false, 0, 7, 0));
    put_u32(&mut img, 0x104, ret(30));
    let mut mem = GuestMemory::new();
    let module = load_elf64(&img, &mut mem, None, &mut NullResolver).unwrap();
    assert_eq!(module.load_bias, 0);
    assert_eq!(module.entry, 0x400000);
    assert_eq!(module.base, 0x400000);
    let mut cpu = Cpu::new();
    cpu.pc = module.entry;
    let mut hooks = ();
    step(&mut cpu, &mut mem, &mut hooks).unwrap();
    assert_eq!(cpu.x(0), 7);
    assert_eq!(step(&mut cpu, &mut mem, &mut hooks).unwrap(), Step::Return);
}

#[test]
fn irelative_resolver_is_invoked() {
    // Build a small ET_EXEC with an IRELATIVE relocation whose resolver
    // function returns constant 0xCAFE via movz x0,#0xcafe; ret.
    let mut img = vec![0u8; 0x400];
    img[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    img[4] = 2;
    img[5] = 1;
    img[6] = 1;
    put_u16(&mut img, 16, 2);
    put_u16(&mut img, 18, 183);
    put_u32(&mut img, 20, 1);
    put_u64(&mut img, 24, 0x400000);
    put_u64(&mut img, 32, 0x40);
    put_u16(&mut img, 52, 64);
    put_u16(&mut img, 54, 56);
    put_u16(&mut img, 56, 2);
    // PT_LOAD: vaddr 0x400000, file 0x100, filesz 0x200
    write_phdr(
        &mut img,
        0x40,
        &Phdr {
            p_type: 1,
            p_flags: 7,
            p_offset: 0x100,
            p_vaddr: 0x400000,
            p_filesz: 0x220,
            p_memsz: 0x220,
            p_align: 0x1000,
        },
    );
    // PT_DYNAMIC at vaddr 0x400180 (file 0x280)
    write_phdr(
        &mut img,
        0x40 + 56,
        &Phdr {
            p_type: 2,
            p_flags: 6,
            p_offset: 0x280,
            p_vaddr: 0x400180,
            p_filesz: 0x40,
            p_memsz: 0x40,
            p_align: 8,
        },
    );
    // Code at 0x400000: resolver function
    put_u32(&mut img, 0x100, movz(true, 0, 0xCAFE, 0));
    put_u32(&mut img, 0x104, ret(30));
    // Relocation slot at vaddr 0x400020 (file 0x120)
    // DT_RELA at vaddr 0x400200 (file 0x300)
    put_u64(&mut img, 0x300, 0x400020); // r_offset
    put_u64(&mut img, 0x308, 1032); // IRELATIVE
    put_u64(&mut img, 0x310, 0x400000); // addend = resolver address
    put_u64(&mut img, 0x280, DT_RELA);
    put_u64(&mut img, 0x288, 0x400200);
    put_u64(&mut img, 0x290, DT_RELASZ);
    put_u64(&mut img, 0x298, 24);
    put_u64(&mut img, 0x2A0, DT_RELAENT);
    put_u64(&mut img, 0x2A8, 24);
    put_u64(&mut img, 0x2B0, 0);
    put_u64(&mut img, 0x2B8, 0);
    let mut mem = GuestMemory::new();
    let module = load_elf64(&img, &mut mem, Some(0), &mut NullResolver).unwrap();
    assert_eq!(module.load_bias, 0);
    assert_eq!(mem.read_u64(0x400020).unwrap(), 0xCAFE);
}
