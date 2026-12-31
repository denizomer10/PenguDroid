//! Clean-room implementations and ABI-accurate fallbacks for remaining
//! Android 17 (`android17-release`) Bionic / C runtime / OpenSL ES symbols.
//!
//! Reference: `/media/pc/0E30-E80F/aosp-ref/{bionic,wilhelm,logging}`.

use pengudroid_arm64::{Cpu, GuestMemory};

#[inline]
fn is_ascii_w(c: u32) -> Option<u8> {
    if c <= 0x7F { Some(c as u8) } else { None }
}

/// Dispatch Bionic/C runtime symbols not already handled directly in `resident.rs`.
pub fn dispatch_bionic_compat(name: &str, cpu: &mut Cpu, mem: &mut GuestMemory, errno_addr: u64) -> bool {
    let a0 = cpu.x(0);
    let a1 = cpu.x(1);
    let a2 = cpu.x(2);

    match name {
        // ---- ctype_l / wctype_l (C/POSIX locale semantics) ------------------
        "isdigit_l" => cpu.set_x(0, u64::from((a0 as u8).is_ascii_digit())),
        "islower_l" => cpu.set_x(0, u64::from((a0 as u8).is_ascii_lowercase())),
        "isupper_l" => cpu.set_x(0, u64::from((a0 as u8).is_ascii_uppercase())),
        "isxdigit_l" => cpu.set_x(0, u64::from((a0 as u8).is_ascii_hexdigit())),
        "tolower_l" => cpu.set_x(0, (a0 as u8).to_ascii_lowercase() as u64),
        "toupper_l" => cpu.set_x(0, (a0 as u8).to_ascii_uppercase() as u64),
        "iswalpha_l" => cpu.set_x(0, u64::from(is_ascii_w(a0 as u32).is_some_and(|b| b.is_ascii_alphabetic()))),
        "iswblank_l" => cpu.set_x(0, u64::from(matches!(a0 as u32, 0x09 | 0x20))),
        "iswcntrl_l" => cpu.set_x(0, u64::from(is_ascii_w(a0 as u32).is_some_and(|b| b.is_ascii_control()))),
        "iswdigit_l" => cpu.set_x(0, u64::from(is_ascii_w(a0 as u32).is_some_and(|b| b.is_ascii_digit()))),
        "iswlower_l" => cpu.set_x(0, u64::from(is_ascii_w(a0 as u32).is_some_and(|b| b.is_ascii_lowercase()))),
        "iswprint_l" => cpu.set_x(0, u64::from((0x20..=0x7E).contains(&(a0 as u32)))),
        "iswpunct_l" => cpu.set_x(0, u64::from(is_ascii_w(a0 as u32).is_some_and(|b| b.is_ascii_punctuation()))),
        "iswspace_l" => cpu.set_x(0, u64::from(is_ascii_w(a0 as u32).is_some_and(|b| b.is_ascii_whitespace()))),
        "iswupper_l" => cpu.set_x(0, u64::from(is_ascii_w(a0 as u32).is_some_and(|b| b.is_ascii_uppercase()))),
        "iswxdigit_l" => cpu.set_x(0, u64::from(is_ascii_w(a0 as u32).is_some_and(|b| b.is_ascii_hexdigit()))),
        "towlower_l" => cpu.set_x(0, is_ascii_w(a0 as u32).map(|b| b.to_ascii_lowercase() as u64).unwrap_or(a0)),
        "towupper_l" => cpu.set_x(0, is_ascii_w(a0 as u32).map(|b| b.to_ascii_uppercase() as u64).unwrap_or(a0)),
        "wctob" => {
            let c = a0 as u32;
            cpu.set_x(0, if c <= 0x7F { c as u64 } else { 0xFFFF_FFFF }); // EOF
        }

        // ---- Wide-char memory & string ops (4-byte wchar_t on Android arm64) -
        "wcslen" => {
            let mut n = 0u64;
            while n < (1 << 20) && mem.read_u32(a0 + n * 4).unwrap_or(0) != 0 {
                n += 1;
            }
            cpu.set_x(0, n);
        }
        "wcschr" => {
            let target = a1 as u32;
            let mut i = 0u64;
            let mut found = 0u64;
            while i < (1 << 20) {
                let c = mem.read_u32(a0 + i * 4).unwrap_or(0);
                if c == target { found = a0 + i * 4; break; }
                if c == 0 { break; }
                i += 1;
            }
            cpu.set_x(0, found);
        }
        "wcscpy" => {
            let mut i = 0u64;
            while i < (1 << 20) {
                let c = mem.read_u32(a1 + i * 4).unwrap_or(0);
                let _ = mem.write_u32(a0 + i * 4, c);
                if c == 0 { break; }
                i += 1;
            }
            cpu.set_x(0, a0);
        }
        "wcsncpy" => {
            let n = a2;
            let mut ended = false;
            for i in 0..n.min(1 << 20) {
                let c = if ended { 0 } else { mem.read_u32(a1 + i * 4).unwrap_or(0) };
                if c == 0 { ended = true; }
                let _ = mem.write_u32(a0 + i * 4, c);
            }
            cpu.set_x(0, a0);
        }
        "wmemchr" => {
            let needle = a1 as u32;
            let mut found = 0u64;
            for i in 0..a2.min(1 << 20) {
                if mem.read_u32(a0 + i * 4).unwrap_or(0) == needle {
                    found = a0 + i * 4;
                    break;
                }
            }
            cpu.set_x(0, found);
        }
        "wmemcmp" => {
            let mut res = 0i64;
            for i in 0..a2.min(1 << 20) {
                let x = mem.read_u32(a0 + i * 4).unwrap_or(0);
                let y = mem.read_u32(a1 + i * 4).unwrap_or(0);
                if x != y { res = if x < y { -1 } else { 1 }; break; }
            }
            cpu.set_x(0, res as u64);
        }
        "wmemcpy" | "wmemmove" => {
            let bytes = (a2 as usize).saturating_mul(4).min(16 * 1024 * 1024);
            let mut buf = vec![0u8; bytes];
            let _ = mem.read_bytes(a1, &mut buf);
            let _ = mem.write_bytes(a0, &buf);
            cpu.set_x(0, a0);
        }
        "wmemset" => {
            let wc = a1 as u32;
            for i in 0..a2.min(1 << 20) {
                let _ = mem.write_u32(a0 + i * 4, wc);
            }
            cpu.set_x(0, a0);
        }
        "memrchr" => {
            let needle = a1 as u8;
            let mut found = 0u64;
            for i in (0..a2.min(1 << 20)).rev() {
                if mem.read_u8(a0 + i).unwrap_or(0) == needle {
                    found = a0 + i;
                    break;
                }
            }
            cpu.set_x(0, found);
        }
        "strlcat" => {
            let dst = a0;
            let src = a1;
            let size = a2 as usize;
            let mut dlen = 0usize;
            while dlen < size && mem.read_u8(dst + dlen as u64).unwrap_or(0) != 0 {
                dlen += 1;
            }
            let mut slen = 0usize;
            while slen < (1 << 20) && mem.read_u8(src + slen as u64).unwrap_or(0) != 0 {
                slen += 1;
            }
            if dlen < size {
                let copy = slen.min(size - dlen - 1);
                let mut buf = vec![0u8; copy];
                let _ = mem.read_bytes(src, &mut buf);
                let _ = mem.write_bytes(dst + dlen as u64, &buf);
                let _ = mem.write_u8(dst + (dlen + copy) as u64, 0);
            }
            cpu.set_x(0, (dlen + slen) as u64);
        }

        // ---- Identity / process / OS / FP env -------------------------------
        "geteuid" => cpu.set_x(0, 10000),
        "getppid" => cpu.set_x(0, 1),
        "getpriority" | "isatty" | "chmod" | "fchmod" | "fchmodat"
        | "flock" | "fsync" | "mlock" | "msync" | "utimensat" | "tzset"
        | "syslog" | "prctl" | "feholdexcept" | "fesetenv" | "getrlimit"
        | "setrlimit" | "alarm" | "srand" | "sysinfo" | "if_nametoindex"
        | "fnmatch" | "getopt_long" | "sigwait" | "signal" | "raise" => {
            cpu.set_x(0, 0);
        }
        "rand" => cpu.set_x(0, 0x1234_5678),

        // ---- OpenSL ES (wilhelm) safe defaults ------------------------------
        "slCreateEngine" => cpu.set_x(0, 12), // SL_RESULT_FEATURE_UNSUPPORTED
        "SL_IID_ANDROIDSIMPLEBUFFERQUEUE" | "SL_IID_ENGINE" | "SL_IID_PLAY"
        | "SL_IID_RECORD" | "SL_IID_VOLUME" => {
            cpu.set_x(0, 0);
        }

        // ---- Remaining Bionic / C runtime / POSIX fallbacks -----------------
        "__cmsg_nxthdr" | "__libc_init" | "__pread64_chk" | "__readlink_chk"
        | "__sF" | "__vsprintf_chk" | "daylight" | "environ" | "gai_strerror"
        | "gethostbyname" | "gethostname" | "getpwuid_r" | "getwc"
        | "localeconv" | "mallinfo" | "mbrlen" | "mbrtowc" | "mbsnrtowcs"
        | "mbsrtowcs" | "optarg" | "optind" | "realpath" | "setlocale"
        | "siglongjmp" | "stderr" | "stdout" | "strcoll_l" | "strsignal"
        | "strtold" | "strtold_l" | "strtoll_l" | "strtoull_l" | "strxfrm_l"
        | "swprintf" | "swscanf" | "sys_signame" | "tzname" | "ungetc"
        | "ungetwc" | "vasprintf" | "wcrtomb" | "wcscoll_l" | "wcsnrtombs"
        | "wcsstr" | "wcstod" | "wcstof" | "wcstol" | "wcstold" | "wcstoll"
        | "wcstoul" | "wcstoull" | "wcsxfrm_l" | "fputwc" | "zError" => {
            cpu.set_x(0, 0);
        }
        "clone" | "epoll_create1" | "epoll_ctl" | "epoll_wait" | "eventfd"
        | "execl" | "execlp" | "execv" | "execve" | "execvp" | "fork"
        | "kill" | "link" | "mremap" | "ptrace" | "symlink" | "waitpid" => {
            let _ = mem.write_u32(errno_addr, 38); // ENOSYS
            cpu.set_x(0, (-1i64) as u64);
        }

        _ => return false,
    }
    true
}
