# Cross-platform infrastructure ported from DivaX Native

This checkpoint brings the native audio, video, controller and GPU policy layers of
`divax-native` into PenguDroid as reusable workspace crates, with per-OS backends for
Linux, macOS, Windows and Android. The DexVM host path and native bridge use them as
reusable infrastructure.

> **Licensing note:** `divax-native` is AGPL-3.0-only while PenguDroid is Apache-2.0.
> The new crates below are adapted ports of that architecture and backend code. Review
> and resolve license compatibility before redistributing combined binaries.

## New workspace crates

| Crate | Role | Backends |
| --- | --- | --- |
| `pengudroid-audio` | Lock-free SPSC PCM ring, clock pacing, fade-out on underrun, realtime thread hints | Linux ALSA (dynamic `libasound`), macOS Core Audio, Windows WASAPI, Android AAudio |
| `pengudroid-video` | Shared NV12 `DecodedFrame`, Annex-B splitter, `VideoDecoder` trait | Linux/Windows FFmpeg 7–8 (runtime-loaded), macOS VideoToolbox, Android MediaCodec |
| `pengudroid-controller` | Normalized `RawGamepad`/`Controller`, layout detection, stick deadzones, haptics tuning | Linux `evdev` + `FF_RUMBLE`, macOS `GameController` + Core Haptics, Windows XInput + WinRT `RawGameController`/UWP `Gamepad`, Android input queue + JNI vibrator |
| `pengudroid-gpu` | Fast hashmaps, 64 MiB `BlockAllocator`, vendor classification, present-mode and zero-copy policy, RAM-scaled texture budget | Portable logic used on every target |
| `pengudroid-arm64` | Zero-dependency AArch64 ELF64 loader, sparse guest memory, CPU state and instruction interpreter | Portable Rust, std only |
| `pengudroid-arm64-bridge` | PenguDroid's own `NativeBridgeItf` v8, in-process guest runtime, JNI bridge and x86_64 trampoline generator | Linux x86_64 host |

### `pengudroid-audio`

- Direct native output first; `pw-cat`/`aplay` subprocess remains only as a fallback.
- Linux picks the analog hardware PCM (`hw:CARD,DEV`) first, then `default`
  (PipeWire/PulseAudio) with low-latency ALSA hints, then HDMI.
- AAudio tries an exclusive fast-track stream first, then shared low-latency, and reopens
  the stream when the output device changes.
- Wired into:
  - `pengudroid-daemon` `AudioBroker` (ring writes drain to native output)
  - `pengudroid-shim` `spawn_sink` (AAudio / AudioTrack / OpenSL ES guest audio)
  - `pengudroid audio-test` (direct native sink with pipe fallback)
- Environment variables: `PENGUDROID_TRACE_AUDIO`, `PENGUDROID_AUDIO_RAW`,
  `PENGUDROID_ALSA_DEVICE`, `PENGUDROID_AUDIO_DEVICE`,
  `PENGUDROID_AUDIO_LATENCY_US`.

### `pengudroid-video`

- `pengudroid video-decode-test <frame.h264> --portable [--verify-gradient]` decodes
  with the platform backend. On Linux the FFmpeg loader was verified against the
  generated 128×128 fixture (first luma = 64).
- macOS uses `VTDecompressionSession` with NV12 output; Android uses `AMediaCodec`;
  Linux/Windows load `libavcodec` 61–63 at runtime without FFmpeg headers.
- The existing Linux hardware bridge (`libpengudroid_video.so`, VA-API / Vulkan Video)
  remains the zero-copy GPU path for the daemon.

### `pengudroid-controller`

- `controllers(GamepadLayout)` returns connected pads with normalized buttons and axes.
- `haptics::play` drives per-model tuned pulses; backend silence is explicit.
- Android exposes `key`/`motion`/`forget`/`set_touch` for events from the activity queue.
- Not yet wired into `pengudroid-cli`'s existing Linux keymapper/uinput path; it is the
  cross-platform controller layer for upcoming apphost/launcher integration.

### `pengudroid-gpu`

- `pengudroid-vkshim` now uses `FastHashMap`/`FastHashSet` for its hot handle tables and
  advertises `VK_PRESENT_MODE_MAILBOX_KHR` through `pengudroid_gpu::advertised_present_modes()`.
- Present policy env: `PENGUDROID_MAILBOX=1` prefers mailbox, `PENGUDROID_DISABLE_MAILBOX=1`
  hides it, `PENGUDROID_VSYNC_ONLY=1` advertises FIFO only.
- Zero-copy policy: `PENGUDROID_VIDEO_ZERO_COPY=0` disables GPU video frames;
  `PENGUDROID_ZERO_COPY=1` opts into direct guest-memory GPU access.
- `PENGUDROID_TEXTURE_MB` overrides the RAM-scaled texture budget.

## Own ARM64 bridge (no external translator dependency)

`pengudroid-arm64-bridge` exports the standard `NativeBridgeItf` table (version 8), so
the existing `pengudroid-nativebridge` client and DexVM native loader drive it like any
other bridge. No `libberberis_arm64.so`, Android runtime image or ART/framework payload
is required.

Current verified flow with `Beach+Buggy+Racing+2_2026.12.11_APKPure.xapk` and
`--backend pengu`:

1. All five ARM64 libraries load into the shared sparse guest memory
   (`libc++_shared.so`, `libfmod.so`, `libfmodstudio.so`, `libSDL3.so`, `libmain.so`).
2. `libSDL3.so` `JNI_OnLoad` runs through the interpreter; JNI calls to `FindClass` and
   `RegisterNatives` are serviced and all 67 SDL native methods are registered with
   host-callable trampolines.
3. The DexVM Java lifecycle reaches `SDL: onCreate`, `nativeSetupJNI`, audio/controller
   JNI setup, `surfaceCreated`, `surfaceChanged` (1280×720), `onWindowFocusChanged`,
   and `Running main function SDL_main from library .../libmain.so`.
4. GLES/EGL imports from guest code are forwarded to the host `pengudroid-gleshim`
   with guest-pointer marshalling (config/context/window attribute lists, shader
   sources, buffer/texture data and out-parameter arrays are copied between guest
   and host memory; `eglGetProcAddress`/`dlsym` on `libEGL`/`libGLESv2` return
   interpreter stubs that dispatch through the same marshalling). EGL display,
   config, context and window surface are created, and the engine logs
   `VectorEngine: Drawable size: 1280 x 720`.
5. `libfmod`/`libfmodstudio` `JNI_OnLoad` now runs for preloaded dependencies too
   (the launcher loader calls it for every loaded library, not just the main one),
   so FMOD Studio creation succeeds; `VuAudio`, `VuHttpClient` (OpenSSL init via a
   real `pthread_once` guest-callback implementation) and `VuAssetFactory`
   (APF pack mounted through the AAssetManager-over-APK implementation) all
   initialize. The first GL frame is presented (`eglSwapBuffers` reaches the
   gleshim). ELF constructors (`DT_INIT`/`DT_INIT_ARRAY`) run at load time.
6. Remaining blockers are native breadth/performance, not dependency presence:
   guest threads are cooperative (single host thread, context-switching in the
   interpreter loop) rather than true parallel threads, and the engine still
   spends most steps decompressing APF assets with its statically linked guest
   inflate; the rest of the JNIEnv table/array/reflection calls, further
   GLES/Vulkan coverage and DexVM stdlib gaps remain.

## Verification performed

```sh
# Linux workspace checks (new crates)
cargo test --offline -p pengudroid-audio -p pengudroid-video \
  -p pengudroid-controller -p pengudroid-gpu \
  -p pengudroid-arm64 -p pengudroid-arm64-bridge
cargo test --offline -p pengudroid-shim -p pengudroid-daemon

# Cross-target compile checks
cargo check --offline --target x86_64-apple-darwin \
  -p pengudroid-audio -p pengudroid-video -p pengudroid-controller -p pengudroid-gpu
cargo check --offline --target x86_64-pc-windows-gnu \
  -p pengudroid-audio -p pengudroid-video -p pengudroid-controller -p pengudroid-gpu

# Runtime probes
./target/debug/pengudroid audio-test --seconds 0.1 --tone
./target/debug/pengudroid video-decode-test /tmp/pd-gradient.h264 --portable --verify-gradient
```

All passed on 2026-12-24: native ALSA output opened at 5.3 ms reported latency; the
FFmpeg portable decoder verified the gradient fixture; 175 shim tests, 69 daemon tests,
31 ARM64 interpreter/ELF/bridge tests passed; both cross-target checks succeeded.
(BBR2 `--backend pengu` verified against the release build on 2026-12-24: first
`eglSwapBuffers` frame presented with no guest faults; the shim `signal_abi`
probe test additionally requires prebuilt workspace `.so` artifacts.)

## Beach Buggy Racing 2 test status

The supplied `Beach+Buggy+Racing+2_2026.12.11_APKPure.xapk` is versionCode 506 and
ships only `config.arm64_v8a.apk` (no x86_64 native libraries). With the own bridge in
place, the DexVM path now runs without any Android runtime image or external ARM64
translator:

```sh
./target/debug/pengudroid launch Beach+Buggy+Racing+2_2026.12.11_APKPure.xapk \
  --backend pengu
```

It loads 5 DEX files, enters `com/vectorunit/cobalt/MainActivity`, executes the SDL3
ARM64 native setup/JNI registration, reaches `SDL_main`, initializes VuSys/VuAudio/
VuHttpClient/VuAssetFactory, mounts `Assets.apf` from the asset-pack split and
presents a first GL frame through the host gleshim (`eglSwapBuffers` #0 at
1280×720). Sustained gameplay rendering is not yet achieved; the next work items
are tracked in the block above (guest threads, further JNI/GLES coverage,
DexVM stdlib gaps and interpreter performance during asset decompression).

## BBR2 bring-up log (2026-12-24, continued)

Each entry is a real blocker found by running the XAPK with `--backend pengu`,
in the order encountered; all fixes are in `pengudroid-arm64` /
`pengudroid-arm64-bridge` / `pengudroid-cli` unless noted:

1. ELF constructors (`DT_INIT`/`DT_INIT_ARRAY`) were never run → libmain globals
   stayed zero → crash in `SDL_main`. Loader now runs them (like `dlopen`).
2. Missing AArch64 instructions in the interpreter, added from assembler-verified
   encodings: conditional-compare immediate, `SSHL/USHL`, `EXT`, `INS` element,
   permute `ZIP/UZP/TRN`, vector FP unary/convert/compare (`FMAXNM`, `FDIV`,
   `FRECPS`…), scalar-by-element FP, scalar `DUP`, `FCCMP`, `CNT`, `ADDV`,
   `SMAXV/UMINV` reductions, `CNTVCT_EL0`/`CNTFRQ_EL0`, scalar fixed-point
   `SCVTF/UCVTF/FCVTZ*`, `UMOV/SMOV` including 64-bit `D` elements (Q=1),
   `REV64/REV32/REV16`, `TBL/TBX`, `MOVI/MVNI MSL` shifting-ones, and corrected
   multiple-structure `LD/ST` opcode map (incl. post-index).
3. Guest→host GL/EGL pointer marshalling (see above) — without it,
   `eglChooseConfig` dereferenced guest stack/heap pointers on the host.
4. Preloaded dependencies (`libfmod`) never got `JNI_OnLoad` → FMOD JavaVM cache
   empty → `FMOD_System_Create` returned 28. Loader now calls it for deps too.
5. `pthread_once` stub never ran the init routine (OpenSSL ex_data lock stayed
   null → entropy init failed → `VuHttpClient` failed). Now runs the guest
   callback nested, and `pthread_key_*` uses per-guest-thread storage.
6. `AAssetManager_*` stubs returned null → `VuAssetFactory` failed. Implemented
   over the APK/split ZIPs (central-directory cache, stored/deflate entries).
7. ZIP central-directory reader read 8-byte fields for 4-byte EOCD values →
   every parse failed. Fixed field width.
8. Trampoline step budget (50M) killed the SDL thread while decompressing APF
   assets. Long-running trampolines are now unbounded (process lifetime bounds
   them); module initializers keep explicit budgets.
9. Release-only faults: LTO merged a trivial host stub to a non-4-aligned
   address; the interpreter's branch alignment check now exempts host pointers
   (the bridge intercepts those before fetch).
10. Cooperative guest threads: `pthread_create/join/detach/exit/self/equal`,
    table-driven `pthread_mutex_*`, `pthread_cond_*` and semaphore blocking,
    with context switching inside the interpreter loop (slice + yield points
    in `nanosleep`/`usleep`/`sleep`/`poll` when other guest threads exist).
    Guest TLS is per-thread; `pthread_getspecific` keys by guest tid.
11. Interpreter throughput (measured in fixed 45 s windows inside the guest
    inflate loop, ~222M steps baseline): single-page fast path in
    `GuestMemory` read/write; hash-map page table (Fx-style hasher) instead of
    `BTreeMap`; separate fetch/data/write page caches (a single shared cache
    thrashed between code and data pages — splitting it was the largest single
    win); fast `fetch_u32` and `read_int`/`write_int` paths; load/store and
    DP-register dispatch ordered before branch handling in `step()`;
    progress logging via countdown instead of modulo. Combined: ~704M steps
    per 45 s window (~3.2× baseline).

Verified end state of this log: EGL context + window created, FMOD initialized,
`Assets.apf` mounted, first frame presented (`eglSwapBuffers #0`), guest thread
creation exercised, no guest faults through several hundred million steps.
Frame capture for visual verification: `PENGUDROID_DUMP_FRAME=<file.ppm>`
(+ `PENGUDROID_DUMP_FRAME_AT` / `PENGUDROID_DUMP_FRAME_EVERY`) in the gleshim.

## Remaining cross-platform work

- Host daemon/graphics still depend on Wayland (`pengudroid-daemon/graphics.rs`) and the
  CLI/shim use Linux-specific syscalls; a macOS/Windows host shell needs platform display
  and process backends.
- Wire `pengudroid-controller` into apphost input and expose a controller listing command.
- Connect `pengudroid-video` to the Android Codec2/MediaCodec adapter so portable decode
  reaches apps (today the hardware bridge is Linux-only and the portable decoder is a CLI
  and library path).
- Extend the own ARM64 bridge (threads, JNI arrays/methods, GL import forwarding) and
  run BBR2 with `--backend pengu` through to gameplay, recording frame/input evidence.
