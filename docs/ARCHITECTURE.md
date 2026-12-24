# PenguDroid architecture

PenguDroid runs Android applications as ordinary Linux processes through its own
independent runtime: the **Pengu** DEX VM (`pengudroid-dexvm`), a JNI host, core
Java/Android builtins, host ABI shims and the cross-platform native infrastructure
ported from DivaX Native. No Android runtime image, ART, framework JARs, VM, container
or root access is part of the target architecture.

Historical ART-backed screenshots in `docs/` are retained as provenance only; they do
not describe a runtime requirement or the current execution path.

## Execution and host services

```mermaid
flowchart TB
    APK[APK / split bundle] --> CLI[CLI / desktop launcher]
    CLI --> P[Pengu: own DEX interpreter + JNI + builtins]
    CLI --> N[NativeActivity host]
    P --> B[pengudroid-arm64: own ELF loader + interpreter + NativeBridgeItf]
    N --> B
    P --> S[PenguDroid native ABI shims]
    N --> S
    B --> S
    S --> GPU[Host graphics: EGL / Vulkan]
    GPU --> D[Daemon: DMA-BUF / shared memory / input broker]
    D --> W[Wayland compositor]
    S --> AUDIO[pengudroid-audio: ALSA / CoreAudio / WASAPI / AAudio]
    S --> VIDEO[pengudroid-video: FFmpeg / VideoToolbox / MediaCodec]
    S --> CTRL[pengudroid-controller: evdev / GameController / XInput+WinRT / Android]
    S --> GPUPOL[pengudroid-gpu: present-mode, zero-copy, memory pools]
```

Neither a guest Android kernel nor a booted Android VM/container is required. The
host kernel, compositor and graphics driver remain real system requirements.

## Independent DEX and JNI runtime

`pengudroid-dexvm` parses DEX tables, indexes classes and methods, interprets
bytecode and stores objects in its heap. Parsed method code uses shared immutable
storage. First-definition class identity is preserved across DEX loads. The heap
currently retains objects; there is no complete garbage collector.

Java/Android builtins implement a limited subset of core classes, application
paths, messages, strings, collections and synchronization helpers. Unresolved
calls are counted and logged. Strict diagnostic mode rejects missing calls; the
normal experimental mode retains descriptor defaults for compatibility with the
prototype. A successful lifecycle return does not imply successful rendering.

The JNI host provides a function table and object/method/field handles. Native
outbound calls use cached libffi interfaces with typed arguments/returns. JNI
ellipsis, `va_list` and `jvalue` entry points use a C adapter. JNI string APIs handle
UTF-16 and modified UTF-8; pending exceptions are carried back to the interpreter.
Workers own separate interpreters with shared immutable DEX and synchronized
heap/statics. HandlerThread/Looper queues and reentrant DEX/JNI monitors execute real
work. JNI attachment and proxy/reflection metadata support a tested subset;
reference management and general framework coverage remain incomplete. See
[threading contracts](DEXVM_THREADING.md).

ARM64 native libraries use the translator/proxy infrastructure. The translator
needs host C++ support and an ARM64 native support bundle; these are separate from
any Android runtime or framework JARs. The native bundle contains a dependency-checked
native closure in a flat `native/` directory; its descriptor maps native ABI paths
without materializing `system/` or `apex/`.

## Cross-platform native layers

Four workspace crates carry the native backends ported from DivaX Native:

- **`pengudroid-audio`** — lock-free SPSC PCM ring and realtime device backends:
  ALSA (dynamic `libasound`, hardware-first then PipeWire/PulseAudio `default`) on
  Linux, Core Audio on macOS, WASAPI on Windows, AAudio on Android. Used by the
  daemon audio broker, the guest shim sinks (`AAudio`, `AudioTrack`, OpenSL ES) and
  `pengudroid audio-test`.
- **`pengudroid-video`** — shared NV12 picture type and Annex-B splitter with
  FFmpeg (runtime-loaded) on Linux/Windows, VideoToolbox on macOS and MediaCodec on
  Android. On Linux the daemon also retains the zero-copy DMA-BUF hardware bridge
  (VA-API / Vulkan Video).
- **`pengudroid-controller`** — normalized gamepad state, layout detection, stick
  deadzones and haptics over evdev + force feedback (Linux), GameController + Core
  Haptics (macOS), XInput + WinRT (Windows) and the Android input queue.
- **`pengudroid-gpu`** — fast handle maps, 64 MiB memory-block suballocation,
  vendor classification, present-mode policy and zero-copy toggles; consumed by the
  Vulkan WSI shim.
- **`pengudroid-arm64` / `pengudroid-arm64-bridge`** — self-contained AArch64 ELF64
  loader + interpreter and own `NativeBridgeItf` v8 bridge, replacing any external
  ARM64 translator binary.

See [PORTED_INFRASTRUCTURE.md](PORTED_INFRASTRUCTURE.md) for the API surface,
environment variables and verification status.

## Graphics and input

`pengudroid-gleshim` redirects Android EGL surfaces to host GPU targets and presents
exported DMA-BUFs through the daemon. `pengudroid-vkshim` implements Android Vulkan
WSI with host Vulkan images and advertises FIFO, mailbox and immediate present modes.

On RTX 3080, linear SRGB images cannot serve as the requested swapchain color
attachments. Vulkan WSI therefore enumerates and validates exportable single-plane
DRM modifiers, allocates with a validated modifier, and submits its real modifier,
stride and offset. Hosts without the extension retain the linear allocation path.

Vulkan surface creation subscribes to the shared input queue. Physical controller
events use the evdev/hotplug reader; the newer cross-platform controller crate is
available for apphost/launcher integration across Linux, macOS, Windows and Android.

## Packaging and verification

`tools/build-appimage.sh --pengu` creates the independent profile. It refuses
ART/framework runtime/module options, marks the profile, and disables automatic
runtime setup in both launchers. `--portable` packages the host userspace closure,
including libffi. It cannot bundle a compatible host kernel or GPU kernel driver.

See [API documentation](API.md), [ported infrastructure](PORTED_INFRASTRUCTURE.md),
[limitations](LIMITATIONS.md) and [native bridge](NATIVE_BRIDGE.md).
