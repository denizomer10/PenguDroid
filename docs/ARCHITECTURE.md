# PenguDroid Architecture & Reference

PenguDroid executes Android applications as ordinary Linux processes without an Android system image, ART, framework JARs, Berberis, KVM, or containers.

## Overview

```mermaid
flowchart TB
    APK["APK / XAPK / APKM / APKS"] --> CLI["pengudroid-cli (launcher)"]
    CLI -->|"native x86_64 libmain.so"| NAT["NativeActivity host"]
    CLI -->|"DEX / ARM64 (default: pengu)"| VM["pengudroid-dexvm (DexVM + JNI + stdlib)"]
    VM --> BR["pengudroid-arm64-bridge (own NativeBridgeItf v8)"]
    BR --> CPU["pengudroid-arm64 (ELF64 loader + AArch64 interpreter)"]
    BR --> GL["pengudroid-gleshim / pengudroid-vkshim"]
    NAT --> GL
    GL --> DM["pengudroid-daemon (Wayland / DMA-BUF / input)"]
    VM --> SH["pengudroid-shim (bionic & host ABI shims)"]
    SH --> AUD["pengudroid-audio (ALSA / CoreAudio / WASAPI / AAudio)"]
    SH --> VID["pengudroid-video (FFmpeg / VideoToolbox / MediaCodec)"]
    SH --> CTRL["pengudroid-controller (evdev / GameController / XInput)"]
```

## Workspace Crates

| Crate | Responsibility |
| --- | --- |
| `pengudroid-cli` | Front-end CLI (`launch`, `native`, `extract`, `doctor`, `info`, `deps`, `gpu-test`, `audio-test`, `video-decode-test`). Defaults all DEX/ARM64 apps to `pengu`. |
| `pengudroid-dexvm` | Parses DEX files, interprets Dalvik bytecode, hosts `JNINativeInterface` (using `libffi` + C varargs adapter), reentrant monitors, worker threads, `Looper`/`Handler`, and core Java/Android builtins. |
| `pengudroid-arm64` | Zero-dependency AArch64 ELF64 loader, sparse `GuestMemory` with FxHash page map and split fetch/read/write caches, CPU state, and instruction interpreter with O(1) `op0` top-level dispatch and broad NEON/FP support. |
| `pengudroid-arm64-bridge` | PenguDroid's own `NativeBridgeItf` v8 shared library (`libpengudroid_arm64_bridge.so`). Manages guest module loading, ELF constructors, x86_64 host-callable trampolines, cooperative round-robin guest threads (`pthread_*`, mutex/cond/sem/futex, `SleepUntil`), `AAssetManager` over APK ZIPs, zlib inflate/deflate, `libandroid.so` symbol routing, and guest→host GL/EGL pointer marshalling. |
| `pengudroid-nativebridge` | Thin Rust client ABI wrapper for driving `NativeBridgeItf` v8. |
| `pengudroid-gleshim` | Redirects Android EGL/GLES surfaces to host GPU targets, exports DMA-BUFs to the daemon, and supports frame dumping (`PENGUDROID_DUMP_FRAME*`). |
| `pengudroid-vkshim` | Android Vulkan WSI implementation backed by host Vulkan images and `pengudroid-gpu` present-mode policies. |
| `pengudroid-daemon` | Host broker for Wayland surfaces, DMA-BUF presentation, audio draining, properties, and input forwarding. |
| `pengudroid-shim` | Guest ABI translation shim (bionic libc, logging, rootfs path guards, audio sinks). |
| `pengudroid-audio` | Lock-free SPSC PCM ring and native audio backends (Linux ALSA, macOS CoreAudio, Windows WASAPI, Android AAudio). |
| `pengudroid-video` | Shared NV12 frame types, Annex-B splitter, and decoders (FFmpeg, VideoToolbox, MediaCodec). |
| `pengudroid-controller` | Normalized gamepad state and haptics across Linux, macOS, Windows, and Android. |
| `pengudroid-gpu` | Fast handle maps, block allocator, present-mode and zero-copy policy helpers. |
| `pengudroid-gui` | Optional Slint desktop launcher delegating directly to `pengudroid launch`. |
| `pengudroid-elf` / `proto` / `socket` / `input` / `device` / `hostgpu` / `runtime` | Shared ELF helpers, IPC protocol, sockets, keymaps, device profiles, and host GPU utilities. |

## Execution Model

### DexVM (`pengudroid-dexvm`)
- Loads all `classes*.dex` entries from the APK while preserving first-definition class identity.
- Runs manifest `Application` lifecycle before launching the main `Activity`.
- Uses `libffi` for typed JNI outbound calls and a C adapter (`src/native_abi.c`) for ellipsis/`va_list`/`jvalue` JNI calls.
- Supports `NewByteArray`/`NewShortArray`/`NewIntArray`, `Get/Release*ArrayElements`, `Set*ArrayRegion`, UTF-16/modified UTF-8 strings, and pending exception propagation.
- Implements core Java collections (`HashMap`, `LinkedHashMap`, `Hashtable`, `ArrayList`, `LinkedList`, `HashSet`), `Bundle`, `Window`, `View`, `Display`, `SensorManager`, `AudioManager`, and notification stubs.

### Own ARM64 Interpreter & Bridge (`pengudroid-arm64` + `pengudroid-arm64-bridge`)
- Loads ARM64 `.so` libraries from the app prefix into sparse guest memory and executes `DT_INIT`/`DT_INIT_ARRAY`.
- Intercepts guest imports (`libc`, `libm`, `libpthread`, `libz`, `libdl`, `liblog`, `libandroid`, `libEGL`, `libGLESv2`) and forwards GL/EGL calls with full guest-to-host pointer marshalling (including `glUniformMatrix*` at argument index 3, `glCompressedTexImage2D`, `glInvalidateFramebuffer`, and bounded `glVertexAttribPointer` slot buffers).
- Schedules guest threads cooperatively using a round-robin ring (`[1, ...guest_tids]`) with `SleepUntil(Instant)` deadlines for `nanosleep`/`usleep`/`sleep` and prioritized main-thread slices (`400k` vs `100k` steps).
- Caches trace env flags (`PENGUDROID_ARM64_TRACE_*`, `PENGUDROID_TRACE_GL`, `PENGUDROID_TRACE_EXIT`) via `OnceLock<bool>` and caches the active guest code range in `is_guest_pc`.

## Known Limitations & Roadmap

- **BBR2 post-splash screen:** Splash animation (`VECTOR UNIT`, `1280×720`) renders cleanly and sustains 3,200+ swaps, then stays on white after frame 50; diagnosing the transition to the main menu/race scene is the immediate priority.
- **Interpreter throughput:** Pure-Rust interpretation runs at ~15–20 MIPS (~13 FPS on BBR2 splash). Basic-block / decoded-IR caching and true parallel guest threads are planned next.
- **DexVM GC & completeness:** Heap objects are retained without full GC; 16 Java methods remain unimplemented during BBR2 startup.
- **Host platform:** The daemon and graphics shims currently target Linux/Wayland.
