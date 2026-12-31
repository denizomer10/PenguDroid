# PenguDroid

PenguDroid is a lightweight, no-KVM, no-container Android compatibility layer for Linux. It executes Android apps directly as normal Linux processes using its own **DexVM** (`pengudroid-dexvm`), its own **ARM64 interpreter and native bridge** (`pengudroid-arm64` / `pengudroid-arm64-bridge`), and native host graphics/audio/input shims.

No Android system image, ART runtime, framework JARs, or Berberis translator are required or used.

## Current Progress

- **Standalone runtime:** Legacy ART/sysroot provisioning (`Backend::Art`, `sysroot`, `runtime`, `art-test`) and external Berberis support have been removed from the codebase.
- **Own ARM64 translation layer:** Zero-dependency AArch64 ELF64 loader + interpreter with NEON/FP support, O(1) top-level instruction dispatch, cooperative guest threads with real sleep deadlines, JNI forwarding, GL/EGL pointer marshalling (`glUniformMatrix*`, `glCompressedTexImage2D`, `glVertexAttribPointer` ring buffers), `AAssetManager` over APK ZIPs, zlib inflate/deflate, and `libandroid.so` symbol routing.
- **Beach Buggy Racing 2 (`2026.12.11`, arm64-v8a XAPK):**
  - Loads all 5 DEX files and 5 ARM64 native libraries (`libc++_shared.so`, `libfmod.so`, `libfmodstudio.so`, `libSDL3.so`, `libmain.so`).
  - Completes SDL3, EGL, FMOD, and `VuAssetFactory` initialization with **0 unimplemented JNI slots** and **0 guest faults**.
  - Renders the animated `1280×720` **Vector Unit** splash screen and sustains **3,200+ continuous `eglSwapBuffers` frames** (~13 FPS on the pure interpreter with no memory leaks).
  - *Next blocker:* After the splash fades to white (~frame 50), no new shaders/textures are uploaded yet.
- **Tests:** 38/38 library unit tests passing across `pengudroid-arm64` (6), `pengudroid-arm64-bridge` (1), and `pengudroid-dexvm` (31).

## Build & Run

Requirements: Rust (1.75+), a C compiler (`gcc`/`clang`), `ar`, and `libffi` development headers (`libffi-dev` on Debian/Ubuntu).

```sh
cargo build --release -p pengudroid-cli -p pengudroid-arm64-bridge -p pengudroid-shim -p pengudroid-gleshim -p pengudroid-daemon
```

Launch an APK or split bundle (`.xapk`/`.apkm`/`.apks`):

```sh
./target/release/pengudroid launch /path/to/app.xapk --prefix /path/to/prefix
```

Useful environment variables:

| Variable | Purpose |
| --- | --- |
| `PENGUDROID_PENGU_WAIT_SECS=N` | Run main queue for `N` seconds and exit cleanly |
| `PENGUDROID_TRACE_GLESHIM=1` | Log EGL setup and `eglSwapBuffers` frame counts |
| `PENGUDROID_TRACE_GL=1` | Log forwarded guest GL/EGL calls |
| `PENGUDROID_DUMP_FRAME=path.ppm` | Dump rendered frames to PPM |
| `PENGUDROID_DUMP_FRAME_AT=N` | Dump a specific frame index (e.g. `0`) |
| `PENGUDROID_DUMP_FRAME_EVERY=N` | Dump every `N`-th frame |
| `PENGUDROID_ARM64_TRACE_PROGRESS=1` | Periodically log ARM64 interpreter PC/step count |

## Roadmap

1. **BBR2 past splash screen:** Diagnose why frames stay white after frame 50 (background thread, timer, Java callback, or network state) and reach the interactive main menu and race gameplay.
2. **Interpreter performance:** Accelerate hot guest loops (basic-block/decoded-IR caching) and improve background-thread scheduling so startup and frame rates increase dramatically.
3. **DEX / Android API coverage:** Continue closing the remaining missing Java stdlib and Android View/Lifecycle/Network methods reported by real apps.
4. **Audio, input & video plumbing:** Connect `pengudroid-controller` and `pengudroid-video` end-to-end into the DexVM launcher.
5. **Memory & lifecycle:** Add proper GC/reference reclamation in `pengudroid-dexvm` and cleaner shutdown of native guest threads.

## Documentation

All technical architecture details, crate layout, and design notes are consolidated in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## License

Apache-2.0. See [LICENSE](LICENSE).
