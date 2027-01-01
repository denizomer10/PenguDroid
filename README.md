# PenguDroid

PenguDroid is a lightweight, no-KVM, no-container Android compatibility layer for Linux. It executes Android apps directly as normal Linux processes using its own **DexVM** (`pengudroid-dexvm`), its own **ARM64 interpreter and native bridge** (`pengudroid-arm64` / `pengudroid-arm64-bridge`), and native host graphics/audio/input shims.

No Android system image, ART runtime, framework JARs, or Berberis translator are required or used.

## Current Progress

- **Standalone pure-Rust runtime:** Zero legacy Android ART/sysroot and zero external emulators (`berberis`/`qemu`/`fex`/`box64`).
- **DexVM & JNI (100% opcode/slot audit):**
  - **Dalvik opcodes (`pengudroid-dexvm`):** **224 / 224 (100.0%)** implemented, `0` warnings, `31/31` unit tests passing.
  - **JNI slots (`JNINativeInterface`):** **229 / 229 (100.0%)** (`137` Rust + `92` C ABI).
- **ARM64 JIT + 6-core multicore (`pengudroid-arm64`, `pengudroid-arm64-bridge`):**
  - Custom x86_64 JIT **enabled by default** (`PENGUDROID_ARM64_JIT=0` disables), 256K L1 cache, `MAX_BLOCK_INSNS=96`.
  - **99.90% main-thread JIT hit rate** (`8.2M` misses / `7.87B` JIT insns — down **82.8%** from `47.5M` after adding NEON `ADD.2D`/`CMHS.2D`/`UMOV.B`, `MRS TPIDR_EL0`, `BLR`, `UDIV`, `HINT`/`PAC`, `LDRSW`).
  - **6 real OS cores** (`tid=1` main + 5 FMOD/FMODStudio workers) with clean `SharedSync::request_shutdown()` on `Runtime::drop`.
  - O(1) `FastImport` dispatch table (90.4% of libc/runtime calls).
- **Graphics presentation (`pengudroid-gleshim`):**
  - Confirmed hardware GPU: `Mesa Intel(R) UHD Graphics 630 (CFL GT2)` (`OpenGL ES 3.2 Mesa 25.0.7`).
  - Built-in X11 live window (`PENGUDROID_X11_WINDOW=1`) + packed `u32` RGBA→BGRX flip (`0.9–3.2 ms`), total present overhead `4.1–8.4 ms/frame` (**118+ FPS** capable).
- **Beach Buggy Racing 2 (`2026.12.11`, arm64-v8a XAPK):**
  - Renders full 3D **Main Menu** live at `1280×720` (**20.0–21.0 FPS** loading, **8.8 FPS** 3D menu, `0` unimplemented methods/JNI slots).
  - **Memory optimizations applied:**
    - `VmRSS` at `t=30s` reduced from **`1,375.6 MB → 780.6 MB` (`-595.0 MB` / `-43.3%`)**; `t=2s` **`760.4 MB → 389.0 MB` (`-48.8%`)**.
    - Zero-RAM `AssetBacking::FileSlice` streaming for uncompressed (`method=0`) APK assets (`assets_map`: `215.5 MB → 0.0 MB`).
    - Safe size-class `free()` recycling on both `tid=1` and workers with exact byte-range `GuestMemory::zero_range` (`heap_bump`: `314.6 MB → 104.1 MB`, **98.2% efficiency**).
    - `pengudroid-dexvm` memory overhaul: lazy `CodeItem` parsing, dropped per-class nested `HashMap` tables from `IndexedClass`, and switched `FieldId`/`MethodId` (plus deduplicated proto descriptors) to `Arc<str>` (`[heap]`: **`362.6 MB → 193.9 MB`, `-168.7 MB` / `-46.5%`**).
    - `SharedAlloc` expanded to `1 GiB` virtual window (`0` extra physical RAM until touched).
  - *Known open issues:*
    - Remaining `~781 MB` RSS breakdown: `194 MB` `[heap]` (`dexvm`), `~269 MB` `GuestMemory::pages` (`104 MB` `tid=1` + `~137 MB` FMOD audio banks on `tid=5`), glibc multi-arena overhead, `42 MB` JIT `rwxp`, `62 MB` shared `.so`.
    - Fallback popup strings visible on the 3D menu (`[[MB_HEADING]]` / `[[MB_BODY]]` / `[[MB_BUTTON_A]]` template keys from `libmain.so`).

## Build & Run

Requirements: Rust (1.75+), a C compiler (`gcc`/`clang`), `ar`, and `libffi` development headers (`libffi-dev` on Debian/Ubuntu).

```sh
cargo build --release -p pengudroid-cli -p pengudroid-arm64-bridge -p pengudroid-shim -p pengudroid-gleshim -p pengudroid-daemon
```

Launch an APK or split bundle (`.xapk`/`.apkm`/`.apks`) in a visible X11 window:

```sh
DISPLAY=:0.0 XAUTHORITY=$HOME/.Xauthority PENGUDROID_X11_WINDOW=1 PENGUDROID_FPS_METER=1 \
  ./target/release/pengudroid launch /path/to/app.xapk --backend pengu
```

Useful environment variables:

| Variable | Purpose |
| --- | --- |
| `PENGUDROID_X11_WINDOW=1` | Open a native X11 window for live rendering |
| `PENGUDROID_FPS_METER=1` | Log frame/FPS metrics to stderr |
| `PENGUDROID_ARM64_JIT=0` | Disable the x86_64 JIT (enabled by default) |
| `PENGUDROID_ARM64_JIT_STATS=1` | Periodically print JIT hit/miss/exec counters |
| `PENGUDROID_ARM64_MISS_HIST=1` | Print histogram of un-JITted opcodes |
| `PENGUDROID_MC_TRACE=1` | Trace multicore mutex/cond/sem synchronization |
| `PENGUDROID_TRACE_GLESHIM=1` | Log EGL setup and `eglSwapBuffers` frame counts |
| `PENGUDROID_TRACE_GL=1` | Log forwarded guest GL/EGL calls |
| `PENGUDROID_DUMP_FRAME=path.ppm` | Dump rendered frames to PPM |

## Next-Stage Roadmap

1. **Shrink the remaining `194 MB` `dexvm` `[heap]` (optional):**
   - Share `Arc<str>` across `DexFile::strings`, `DexFile::types`, `ProtoId`, and `ClassDef`, or drop `DexFile::strings` after resolving lookups.
2. **Resolve `[[MB_HEADING]]` / `[[MB_BODY]]` / `[[MB_BUTTON_A]]` dialog:**
   - Trace the lobby/eligibility/network popup flow in `libmain.so` / `Assets.apf` (`FPUV` zlib archive) so BBR2 proceeds cleanly into gameplay.
3. **3D menu & gameplay FPS uplift (`8.4 FPS → 30–60 FPS`):**
   - `gleshim` present is already `4.1–8.4 ms/frame` on Intel UHD 630 and JIT hit rate is `99.90%`; profile guest 3D scene CPU/draw-call overhead between `frame=150 → 240`.
4. **Remaining cleanup:**
   - Clean up legacy dead-code warnings in `pengudroid-cli`.

## Documentation

All technical architecture details, crate layout, and design notes are consolidated in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## License

Apache-2.0. See [LICENSE](LICENSE).
