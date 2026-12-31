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
  - **99.3% main-thread JIT hit rate**, **16.28B insns/45s (362M insns/s)** on 6 real OS cores (`tid=1` main + 5 FMOD/FMODStudio workers).
  - O(1) `FastImport` dispatch table (90.4% of libc/runtime calls).
- **Graphics presentation (`pengudroid-gleshim`):**
  - Built-in X11 live window (`PENGUDROID_X11_WINDOW=1`) + packed `u32` RGBA→BGRX flip (`0.81–0.97 ms`), total present overhead `3.73–6.67 ms/frame` (**150+ FPS** capable).
- **Beach Buggy Racing 2 (`2026.12.11`, arm64-v8a XAPK):**
  - Renders full 3D **Main Menu** live at `1280×720` (**20.2–21.6 FPS** loading, **~12 FPS** 3D menu, `4,920+` continuous frames in live X11 sessions, `0` unimplemented methods/JNI slots).
  - *Known open issues:*
    - High memory usage (**`VmRSS` `95 MB → 931 MB` between `t=10s–20s`, peaking at `1.40–1.48 GB`**). `/proc/$PID/smaps` shows `alloc_guest` is only `72 MB` (`live=41 MB`) and JIT `rwxp` is only `28 MB`; the bulk is host `rw-p` (`400 MB` `[heap]` + `~350 MB` anon `mmap`, with `libLLVM.so.19.1` at `35 MB`).
    - Fallback popup strings visible on the 3D menu (`[[MB_HEADING]]` / `[[MB_BODY]]` / `[[MB_BUTTON_A]]`).
    - `PENGUDROID_PREFIX` is currently overridden by the default `$HOME/.local/share/pengudroid/prefixes/...` path in `pengudroid-cli`.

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

1. **Pinpoint & cut the `+821 MB` host `rw-p` memory spike (`t=10s → 20s`):**
   - Measure `GuestMemory::pages` count + byte total, `AAsset` / `assets_map` live bytes, and `pengudroid-gleshim` / `Mesa` (`EGL_PLATFORM_SURFACELESS_MESA` — check hardware DRI `renderD128` vs `llvmpipe` LLVM shader/texture memory).
   - Inspect why `free()` recycling caused a `frame=2` stall (WIP saved locally in `.work/freelist-wip.patch`), then re-introduce safe guest reclamation for both small (`<= 64 KiB`) and large (`> 64 KiB`) allocations with `SharedAlloc::size_of` and exact byte-range zeroing in worker `calloc`.
2. **Respect `PENGUDROID_PREFIX` in `pengudroid-cli`:**
   - Ensure all runtime prefixes/bundles stay on the user-specified external disk path instead of writing under `$HOME/.local/share/pengudroid/prefixes/`.
3. **Resolve `[[MB_HEADING]]` / `[[MB_BODY]]` / `[[MB_BUTTON_A]]` dialog:**
   - Trace the localization/asset or network/billing dialog flow so BBR2 proceeds cleanly into gameplay.
4. **Menu & gameplay FPS uplift (12 FPS → 30–60 FPS):**
   - Profile the `frame=153 → 240` transition drop (`20.2 → 8.8 FPS`), reduce remaining JIT misses (`PENGUDROID_ARM64_MISS_HIST=1`), and verify hardware GPU selection over CPU `llvmpipe`.
5. **Cleanup & stability:**
   - Clean up compiler warnings in `pengudroid-arm64-bridge` and `pengudroid-cli`.
   - Ensure clean shutdown of background OS worker threads on exit.

## Documentation

All technical architecture details, crate layout, and design notes are consolidated in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## License

Apache-2.0. See [LICENSE](LICENSE).
