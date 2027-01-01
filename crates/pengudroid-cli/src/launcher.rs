//! `pengudroid launch` — a Proton-style front end.
//!
//! A "prefix" is a per-application directory that holds the app's writable
//! state and its environment overrides, exactly like Proton's `compatdata`.
//! Launching picks the best backend for the APK:
//!
//! * **native** — an x86_64 `NativeActivity` app. Its own `libmain.so` runs on
//!   the host GPU through the shim, no Java runtime involved.
//! * **pengu** — a Java/DEX application executed directly by PenguDroid's own
//!   DexVM (`pengudroid-dexvm`) and in-process ARM64 bridge, with no Android
//!   system image or ART required.
//!
//! The choice does not depend on the graphics vendor: everything goes through
//! the host's EGL/Vulkan, so NVIDIA, AMD and Intel drivers are handled the same.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::apk::{self, ApkInfo};

/// Which runtime to use.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Backend {
    Native,
    Pengu,
}

impl Backend {
    fn name(self) -> &'static str {
        match self {
            Backend::Native => "native",
            Backend::Pengu => "pengu",
        }
    }
}

/// Why a backend was chosen, for the launch banner.
pub struct Plan {
    pub backend: Backend,
    pub reason: String,
}

/// Decide which backend can actually run `apk`.
///
/// `native` wins whenever the APK ships an x86_64 `NativeActivity` payload,
/// because that path needs no Java runtime at all. Otherwise `pengu` runs the
/// APK's DEX bytecode through `pengudroid-dexvm` without any Android system image.
pub fn plan(apk_path: &str) -> Result<(ApkInfo, Plan), String> {
    let path = std::path::Path::new(apk_path);
    if crate::bundle::is_bundle(path) {
        return plan_bundle(path);
    }
    let info = apk::read_apk(apk_path)?;
    let entries = apk::apk_entries(apk_path).unwrap_or_default();
    let has_x86_64_lib = entries
        .iter()
        .any(|e| e.starts_with("lib/x86_64/") && e.ends_with(".so"));
    let has_dex = entries
        .iter()
        .any(|e| e.ends_with(".dex") || e == "classes.dex");
    let has_native_activity = entries
        .iter()
        .any(|e| e.starts_with("lib/x86_64/") && e.ends_with("libmain.so"));

    if has_native_activity {
        Ok((
            info,
            Plan {
                backend: Backend::Native,
                reason: "x86_64 NativeActivity payload (libmain.so)".into(),
            },
        ))
    } else if has_dex {
        Ok((
            info,
            Plan {
                backend: Backend::Pengu,
                reason: if has_x86_64_lib {
                    "x86_64 libraries via DexVM (pengudroid-dexvm)".into()
                } else {
                    "DEX runtime via DexVM (pengudroid-dexvm); no Android system image".into()
                },
            },
        ))
    } else {
        Err(format!(
            "{apk_path} has neither an x86_64 native payload nor classes.dex"
        ))
    }
}

/// Decide a backend for a bundle, whose libraries live in an ABI split.
fn plan_bundle(path: &std::path::Path) -> Result<(ApkInfo, Plan), String> {
    let b = crate::bundle::Bundle::open(path)?;
    let info = b.info()?;
    let host = crate::nativelib::host_abi();
    let libs = b.native_libs()?;
    let host_lib = libs.iter().any(|(_, l)| l.abi == host);
    let host_native_activity = libs
        .iter()
        .any(|(_, l)| l.abi == host && l.file == "libmain.so");
    let has_dex = b
        .base_bytes()
        .ok()
        .and_then(|d| apk::extract_named_bytes(&d, "classes.dex").ok())
        .is_some();

    if host_native_activity {
        Ok((
            info,
            Plan {
                backend: Backend::Native,
                reason: format!("bundle ships a {host} NativeActivity payload"),
            },
        ))
    } else if !b.abis.is_empty() && !host_lib {
        Ok((
            info,
            Plan {
                backend: Backend::Pengu,
                reason: format!(
                    "bundle is {}-only; DexVM + built-in ARM64 bridge",
                    b.abis.join("/")
                ),
            },
        ))
    } else if has_dex {
        Ok((
            info,
            Plan {
                backend: Backend::Pengu,
                reason: if host_lib {
                    format!("bundle has {host} libraries via DexVM (pengudroid-dexvm)")
                } else {
                    "DEX runtime via DexVM (pengudroid-dexvm); no Android system image".into()
                },
            },
        ))
    } else {
        Err(format!(
            "{}: bundle has neither native libraries nor classes.dex",
            path.display()
        ))
    }
}

/// Where an app's private data lives (`/data/data/<pkg>`, its external files,
/// downloaded game resources): `$PENGUDROID_DATA_ROOT/<pkg>`, by default
/// `$XDG_DATA_HOME/pengudroid/data/<pkg>`. It must survive a reboot and must
/// not live in RAM: `/tmp` is a tmpfs on most desktops, and a game that
/// downloads 20+ GB of resources would fill memory and lose them on reboot.
///
/// Data an earlier version left in `/tmp/pengudroid-data/<pkg>` is moved here
/// the first time, so an existing login survives the change.
pub fn app_data_dir(package: &str) -> PathBuf {
    let root = std::env::var_os("PENGUDROID_DATA_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
                .unwrap_or_else(std::env::temp_dir)
                .join("pengudroid/data")
        });
    let dir = root.join(package);
    let legacy = std::env::temp_dir().join("pengudroid-data").join(package);
    if !dir.exists() && legacy.is_dir() && legacy != dir {
        match move_tree(&legacy, &dir) {
            Ok(()) => println!("data: moved {} to {}", legacy.display(), dir.display()),
            Err(e) => eprintln!("data: could not move {} to {}: {e}", legacy.display(), dir.display()),
        }
    }
    dir
}

/// Move a directory tree, across filesystems if need be (tmpfs to disk).
fn move_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // A partial copy goes to a sibling name first, so an interrupted move
    // never looks like a complete data directory.
    let staging = to.with_extension("moving");
    let _ = std::fs::remove_dir_all(&staging);
    copy_tree(from, &staging)?;
    std::fs::rename(&staging, to)?;
    std::fs::remove_dir_all(from)
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// The default prefix for a package: `$XDG_DATA_HOME/pengudroid/prefixes/<pkg>`.
pub fn default_prefix(package: &str) -> PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    data.join("pengudroid/prefixes").join(package)
}

/// Create the prefix layout and return the environment it defines.
///
/// The layout mirrors what an app expects to be writable: `files`, `cache`,
/// `code_cache` and a `shared_prefs` directory, plus `pengudroid.env` for the
/// user's own overrides (`KEY=VALUE`, `#` comments).
pub fn create_prefix(prefix: &Path, package: &str) -> Result<Vec<(String, String)>, String> {
    for sub in ["files", "cache", "code_cache", "shared_prefs"] {
        let dir = prefix.join(sub);
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let env_file = prefix.join("pengudroid.env");
    if !env_file.exists() {
        let mut f = std::fs::File::create(&env_file)
            .map_err(|e| format!("cannot create {}: {e}", env_file.display()))?;
        let _ = writeln!(
            f,
            "# PenguDroid environment overrides for {package}\n\
             # One KEY=VALUE per line; lines starting with '#' are ignored.\n\
             # Example:\n\
             #   PENGUDROID_WINDOW_WIDTH=1600\n"
        );
    }
    let mut out = vec![
        ("ANDROID_DATA".to_string(), prefix.display().to_string()),
        (
            "PENGUDROID_PREFIX".to_string(),
            prefix.display().to_string(),
        ),
        ("HOME".to_string(), prefix.display().to_string()),
    ];
    let text = std::fs::read_to_string(&env_file).unwrap_or_default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok(out)
}

/// `pengudroid launch <app.apk> [options]`
pub fn launch(args: &[String]) -> i32 {
    let mut apk_path: Option<String> = None;
    let mut prefix_arg: Option<String> = None;
    let mut backend_arg: Option<String> = None;
    let mut component: Option<String> = None;
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut density: Option<i32> = None;
    let mut app_args: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--prefix" => prefix_arg = it.next().cloned(),
            "--backend" => backend_arg = it.next().cloned(),
            "--component" => component = it.next().cloned(),
            "--width" => match it.next().and_then(|v| v.parse().ok()) {
                Some(v) => width = Some(v),
                None => {
                    eprintln!("pengudroid launch: --width needs a number");
                    return 2;
                }
            },
            "--height" => match it.next().and_then(|v| v.parse().ok()) {
                Some(v) => height = Some(v),
                None => {
                    eprintln!("pengudroid launch: --height needs a number");
                    return 2;
                }
            },
            "--density" => match it.next().and_then(|v| v.parse().ok()) {
                Some(v) => density = Some(v),
                None => {
                    eprintln!("pengudroid launch: --density needs a number (dpi)");
                    return 2;
                }
            },
            "--" => {
                app_args.extend(it.by_ref().cloned());
                break;
            }
            other if other.starts_with('-') => {
                eprintln!("pengudroid launch: unknown option {other}");
                return 2;
            }
            other => apk_path = Some(other.to_string()),
        }
    }
    let Some(apk_path) = apk_path else {
        eprintln!(
            "usage: pengudroid launch <app.apk> [--backend auto|native|pengu] [--prefix DIR] \
             [--width PX] [--height PX] [--density DPI] [-- ARGS]"
        );
        return 2;
    };

    let (info, planned) = match plan(&apk_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("pengudroid launch: {e}");
            return 1;
        }
    };
    let backend_default = std::env::var("PENGUDROID_BACKEND").ok();
    let backend = match backend_arg.as_deref().or(backend_default.as_deref()) {
        None | Some("auto") => planned.backend,
        Some("native") => Backend::Native,
        Some("pengu") => Backend::Pengu,
        Some("art") => {
            eprintln!("pengudroid launch: the legacy ART/Android system backend has been removed; use --backend pengu or native");
            return 2;
        }
        Some(other) => {
            eprintln!("pengudroid launch: unknown backend {other}");
            return 2;
        }
    };
    let _ = (density, &app_args);

    let prefix = prefix_arg
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("PENGUDROID_PREFIX")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| default_prefix(&info.package));
    let env = match create_prefix(&prefix, &info.package) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("pengudroid launch: {e}");
            return 1;
        }
    };

    // Re-exec before unpacking a bundle or extracting hundreds of MiB of native
    // libraries. Only the preloaded child materializes the application payload.
    if backend == Backend::Pengu {
        if let Some(code) = prepare_pengu_process(&info, &prefix) { return code; }
    }

    // A bundle is materialised into the prefix once: `base.apk`, the split for
    // the architecture we intend to use, and the OBB payload. Everything after
    // this point works on an ordinary APK path.
    let mut app_path = apk_path.clone();
    // Every other member of a split bundle has to reach the app's class path as
    // well: a `config.<abi>` split carries native libraries, but Roblox's bundle
    // layout also names components that live beside the base. `art-test` puts
    // each extra `--classpath` into `ApplicationInfo.splitSourceDirs`.
    let mut split_paths: Vec<String> = Vec::new();
    let mut bundle_selected_abi: Option<String> = None;
    if crate::bundle::is_bundle(std::path::Path::new(&apk_path)) {
        match crate::bundle::Bundle::open(std::path::Path::new(&apk_path)) {
            Ok(b) => {
                let dir = prefix.join("bundle");
                let abi = bundle_abi(&b, backend);
                bundle_selected_abi = abi.clone();
                match b.extract_to(&dir, abi.as_deref()) {
                    Ok(written) => {
                        println!("  bundle  : {} ({} members -> {})", b.kind.name(), written.len(), dir.display());
                        if !b.obb.is_empty() {
                            println!("  obb     : {} file(s)", b.obb.len());
                        }
                        if let Some(base) = written.first() {
                            app_path = base.display().to_string();
                        }
                        for extra in written.iter().skip(1) {
                            split_paths.push(extra.display().to_string());
                        }
                        if !split_paths.is_empty() {
                            println!("  splits  : {}", split_paths.len());
                        }
                    }
                    Err(e) => {
                        eprintln!("pengudroid launch: {e}");
                        return 1;
                    }
                }
            }
            Err(e) => {
                eprintln!("pengudroid launch: {e}");
                return 1;
            }
        }
    }

    // The guest runs in the asset directory, so every path handed to it has to be
    // absolute.
    app_path = std::fs::canonicalize(&app_path)
        .map(|p| p.display().to_string())
        .unwrap_or(app_path);
    for split in &mut split_paths {
        if let Ok(p) = std::fs::canonicalize(&*split) {
            *split = p.display().to_string();
        }
    }

    println!("PenguDroid launch");
    println!("  package : {}", info.package);
    if let Some(v) = &info.version_name {
        println!("  version : {v}");
    }
    println!("  apk     : {apk_path}");
    println!("  prefix  : {}", prefix.display());
    println!("  cpu     : {}", host_simd_tier());
    let reason = if backend == Backend::Pengu { "independent DEX/JNI; no ART/framework fallback" } else { planned.reason.as_str() };
    println!("  backend : {} ({reason})", backend.name());
    if backend != planned.backend {
        println!("  note    : forced with --backend");
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());

    if bundle_selected_abi.as_deref() == Some("armeabi-v7a") {
        eprintln!(
            "pengudroid launch: {} only ships 32-bit armeabi-v7a libraries; \
             PenguDroid's own ARM64 translation layer requires 64-bit arm64-v8a or x86_64",
            info.package
        );
        return 1;
    }

    match backend {
        Backend::Pengu => run_pengu_vm(&app_path, &split_paths, &info, &prefix),
        Backend::Native => {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap_or_default());
            cmd.arg("native").arg(&app_path);
            if let Some(c) = &component {
                cmd.arg("--component").arg(c);
            }
            if let Some(w) = width {
                cmd.arg("--width").arg(w.to_string());
            }
            if let Some(h) = height {
                cmd.arg("--height").arg(h.to_string());
            }
            apply_env(&mut cmd, &env);
            if let Some(dir) = asset_root(&app_path, &prefix, &split_paths) {
                cmd.current_dir(dir);
            }
            run_child(cmd)
        }
    }
}

/// Highest SIMD ISA tier supported by the host CPU at runtime.
fn host_simd_tier() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("fma")
            && std::arch::is_x86_feature_detected!("bmi2")
        {
            return "x86_64 (AVX2+FMA+BMI2)";
        }
        if std::arch::is_x86_feature_detected!("sse4.2")
            && std::arch::is_x86_feature_detected!("popcnt")
        {
            return "x86_64 (SSE4.2+POPCNT)";
        }
        "x86_64 (baseline SSE2)"
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        std::env::consts::ARCH
    }
}

/// Which ABI split to keep for the chosen backend: the host ABI for a native
/// run, and for ART the architecture the translator can handle best (arm64
/// before armv7, because 32-bit translation needs a 32-bit host process).
fn bundle_abi(b: &crate::bundle::Bundle, backend: Backend) -> Option<String> {
    if b.abis.is_empty() {
        return None;
    }
    match backend {
        Backend::Native => {
            let host = crate::nativelib::host_abi();
            if b.abis.iter().any(|a| a == host) {
                Some(host.to_string())
            } else {
                Some(b.abis[0].clone())
            }
        }
        Backend::Pengu => {
            // Prefer the host ABI when the bundle has it. An ARM-only bundle has
            // no x86_64 split, so pick the architecture the native bridge can
            // translate: arm64-v8a before armeabi-v7a. Falling back to
            // `abis.first()` made the choice depend on split order, which for a
            // Play bundle is not a contract.
            let host = crate::nativelib::host_abi();
            if b.abis.iter().any(|a| a == host) {
                Some(host.to_string())
            } else if b.abis.iter().any(|a| a == "arm64-v8a") {
                Some("arm64-v8a".to_string())
            } else if b.abis.iter().any(|a| a == "armeabi-v7a") {
                Some("armeabi-v7a".to_string())
            } else {
                b.abis.first().cloned()
            }
        }
    }
}

/// True when the payload ships `arm64-v8a` native libraries and no `x86_64` ones.
fn is_arm64_only_payload(
    bundle_abi: Option<&str>,
    app_path: &str,
    split_paths: &[String],
) -> bool {
    if let Some(abi) = bundle_abi {
        return abi == "arm64-v8a";
    }
    let mut has_arm64 = false;
    let mut has_x86_64 = false;
    for path in std::iter::once(app_path).chain(split_paths.iter().map(String::as_str)) {
        if let Ok(entries) = apk::apk_entries(path) {
            has_arm64 |= entries
                .iter()
                .any(|e| e.starts_with("lib/arm64-v8a/") && e.ends_with(".so"));
            has_x86_64 |= entries
                .iter()
                .any(|e| e.starts_with("lib/x86_64/") && e.ends_with(".so"));
        }
    }
    has_arm64 && !has_x86_64
}

/// Prefer PenguDroid's own Rust ARM64 bridge when it has been built beside the CLI.
fn find_own_arm64_bridge() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("PENGUDROID_OWN_ARM64_BRIDGE") {
        let path = PathBuf::from(explicit);
        return path.is_file().then_some(path);
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("libpengudroid_arm64_bridge.so"));
            candidates.push(dir.join("../lib/pengudroid/bridge/libpengudroid_arm64_bridge.so"));
            candidates.push(dir.join("../lib/libpengudroid_arm64_bridge.so"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn apply_env(cmd: &mut std::process::Command, env: &[(String, String)]) {
    for (k, v) in env {
        cmd.env(k, v);
    }
}

/// Materialise the APK's `assets/` and return the directory to run the app in.
///
/// Android apps read assets through `AssetManager`, which this project serves
/// straight out of the APK, so extracting them should be unnecessary. Roblox
/// does not: it opens `content/guac/defaultConfigs/GuacDefaultPolicy-GlobalDist.json`
/// with a **relative path**, i.e. against the process working directory. When that
/// open fails its configuration map stays empty, and the next lookup returns
/// null and `libroblox.so + 0x224e4af` dereferences it — the crash that blocked
/// this app for two sessions. Running from the asset root fixes it.
///
/// The directory is created once under the prefix; a marker file records that the
/// extraction finished, so a later launch does not repeat a ~60 MB unpack.
fn asset_root(apk: &str, prefix: &Path, splits: &[String]) -> Option<PathBuf> {
    let root = prefix.join("assets");
    let marker = root.join(".extracted");
    if !marker.exists() {
        // `assets/` is only in the base APK; a split never carries it.
        let Ok(bytes) = crate::apk::extract_prefix(apk, "assets/", &root) else {
            return None;
        };
        if bytes == 0 {
            return None;
        }
        let _ = std::fs::write(&marker, bytes.to_string());
        println!("  assets  : {bytes} byte(s) -> {}", root.display());
    }
    let _ = splits;
    Some(root)
}

fn run_child(mut cmd: std::process::Command) -> i32 {
    match cmd.status() {
        Ok(s) if s.success() => 0,
        Ok(s) => {
            if let Some(code) = s.code() {
                code
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    let sig = s.signal().unwrap_or(0);
                    eprintln!("pengudroid launch: child terminated by signal {sig}");
                    128 + sig
                }
                #[cfg(not(unix))]
                { 1 }
            }
        }
        Err(e) => {
            eprintln!("pengudroid launch: cannot start the guest: {e}");
            1
        }
    }
}

fn prepare_pengu_process(info: &ApkInfo, prefix: &Path) -> Option<i32> {
    // The independent backend must never provision or resolve ART/framework
    // modules from a caller's legacy runtime environment.
    for name in ["PENGUDROID_SYSROOT", "PENGUDROID_ART_SYSROOT", "PENGUDROID_RUNTIME",
        "PENGUDROID_RUNTIME_MANIFEST", "PENGUDROID_RUNTIME_MODULES"] {
        std::env::remove_var(name);
    }
    if let Some(root) = std::env::var_os("PENGUDROID_ARM64_GUEST_ROOT") {
        match pengudroid_runtime::Runtime::from_root_if_component(Path::new(&root)) {
            Ok(Some(runtime)) if runtime.independent => {
                std::env::set_var(pengudroid_runtime::ENV, runtime.descriptor());
            }
            Ok(Some(_)) => { eprintln!("pengudroid vm: ARM64 support descriptor contains ART/framework components"); return Some(1); }
            Ok(None) => {}
            Err(error) => { eprintln!("pengudroid vm: invalid native support descriptor: {error}"); return Some(1); }
        }
    }
    if std::env::var_os("PENGUDROID_PENGU_PRELOADED").is_none() {
        let mut preloads: Vec<String> = Vec::new();
        if let Some(s) = crate::deps::find_shim() {
            preloads.push(s.to_string_lossy().into_owned());
        }
        if let Some(g) = crate::nativelib::find_gleshim() {
            preloads.push(g.to_string_lossy().into_owned());
        }
        if let Some(v) = crate::nativelib::find_vkshim() {
            preloads.push(v.to_string_lossy().into_owned());
        }
        for cand in [
            "/usr/lib/x86_64-linux-gnu/libvulkan.so.1",
            "/usr/lib64/libvulkan.so.1",
            "/usr/lib/libvulkan.so.1",
        ] {
            if Path::new(cand).is_file() {
                preloads.push(cand.to_string());
                break;
            }
        }

        let mut lib_paths: Vec<String> = vec![
            "/system/lib64/arm64/bootstrap".to_string(),
            "/system/lib64/arm64".to_string(),
        ];
        if let Ok(cdir) = crate::nativelib::ensure_compat_dir() {
            lib_paths.push(cdir.to_string_lossy().into_owned());
        }
        lib_paths.push(prefix.join("lib").to_string_lossy().into_owned());
        lib_paths.push(prefix.join("lib/arm64").to_string_lossy().into_owned());

        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap_or_default());
        cmd.args(std::env::args_os().skip(1));
        let app_env = match create_prefix(prefix, &info.package) {
            Ok(env) => env,
            Err(e) => { eprintln!("pengudroid vm: {e}"); return Some(1); }
        };
        apply_env(&mut cmd, &app_env);
        if let Some(manifest) = std::env::var_os(pengudroid_runtime::ENV) {
            cmd.env(pengudroid_runtime::ENV, manifest);
        } else { cmd.env_remove(pengudroid_runtime::ENV); }
        cmd.env("PENGUDROID_PENGU_PRELOADED", "1");
        if !preloads.is_empty() {
            cmd.env("LD_PRELOAD", preloads.join(":"));
        }
        if let Some(prev) = std::env::var_os("LD_LIBRARY_PATH") {
            lib_paths.push(prev.to_string_lossy().into_owned());
        }
        cmd.env("LD_LIBRARY_PATH", lib_paths.join(":"));
        return Some(run_child(cmd));
    }

    None
}

fn run_pengu_vm(apk_path: &str, split_paths: &[String], info: &ApkInfo, prefix: &Path) -> i32 {
    if let Some(code) = prepare_pengu_process(info, prefix) { return code; }

    let entries = match apk::apk_entries(apk_path) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("pengudroid vm: cannot list {apk_path}: {e}");
            return 1;
        }
    };
    let mut vm = pengudroid_dexvm::Vm::new();
    unsafe {
        type SetJavaVm = unsafe extern "C" fn(*mut std::ffi::c_void);
        let sym = libc::dlsym(libc::RTLD_DEFAULT, c"__pengudroid_set_java_vm".as_ptr());
        if !sym.is_null() {
            let f: SetJavaVm = std::mem::transmute(sym);
            f(pengudroid_dexvm::jni_host::java_vm_ptr());
        }
    }
    vm.set_package_name(&info.package);
    vm.set_app_version(info.version_name.as_deref(), info.version_code);
    vm.set_split_apks(split_paths);
    let lib_dir = prefix.join("lib");
    let arm64_dir = lib_dir.join("arm64");
    let _ = std::fs::create_dir_all(&arm64_dir);
    let mut x86_count = apk::extract_prefix(apk_path, "lib/x86_64/", &lib_dir).unwrap_or(0);
    for split in split_paths {
        x86_count += apk::extract_prefix(split, "lib/x86_64/", &lib_dir).unwrap_or(0);
    }
    let mut arm64_count = 0u64;
    if x86_count == 0 {
        arm64_count += apk::extract_prefix(apk_path, "lib/arm64-v8a/", &arm64_dir).unwrap_or(0);
        for split in split_paths {
            arm64_count += apk::extract_prefix(split, "lib/arm64-v8a/", &arm64_dir).unwrap_or(0);
        }
    }
    let active_lib_dir = if x86_count > 0 { lib_dir.clone() } else { arm64_dir.clone() };
    vm.set_runtime_paths(
        &active_lib_dir.to_string_lossy(),
        apk_path,
        &prefix.join("files").to_string_lossy(),
    );
    vm.add_native_dir(active_lib_dir);

    let has_arm64 = arm64_count > 0
        || std::fs::read_dir(&arm64_dir)
            .map(|mut d| d.any(|e| e.ok().is_some_and(|f| f.path().extension().and_then(|x| x.to_str()) == Some("so"))))
            .unwrap_or(false);
    if x86_count == 0 && has_arm64 {
        if let Some(open_path) = find_own_arm64_bridge() {
            let cache_dir = prefix.join("code_cache");
            let staged_bridge = cache_dir.join("bridge");
            let _ = std::fs::create_dir_all(&staged_bridge);
            if let Ok(c_open) = std::ffi::CString::new(open_path.as_os_str().as_encoded_bytes()) {
                unsafe { libc::dlopen(c_open.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
            }
            match pengudroid_nativebridge::Translator::open(&open_path) {
                Err(e) => {
                    eprintln!("pengudroid vm: Translator::open({}) failed: {e}", open_path.display());
                    return 1;
                }
                Ok(mut translator) => {
                // The bridge retains this pointer after initialize returns. A
                // stack table becomes dangling once this block exits in release.
                static CBS: pengudroid_nativebridge::RuntimeCallbacks = pengudroid_nativebridge::RuntimeCallbacks {
                    get_method_shorty: pengudroid_dexvm::jni_host::bridge_get_method_shorty,
                    get_native_method_count:
                        pengudroid_dexvm::jni_host::bridge_get_native_method_count,
                    get_native_methods: pengudroid_dexvm::jni_host::bridge_get_native_methods,
                };
                std::env::set_var("PENGUDROID_APK", apk_path);
                if !split_paths.is_empty() {
                    std::env::set_var("PENGUDROID_SPLIT_APKS", split_paths.join(":"));
                }
                let prev_ld = std::env::var_os("LD_LIBRARY_PATH");
                let prev_preload = std::env::var_os("LD_PRELOAD");
                std::env::set_var(
                    "LD_LIBRARY_PATH",
                    format!(
                        "{}:{}:{}:/system/lib64/arm64/bootstrap:/system/lib64/arm64",
                        staged_bridge.display(),
                        arm64_dir.display(),
                        lib_dir.display()
                    ),
                );
                std::env::remove_var("LD_PRELOAD");
                let init_res = translator.initialize(
                    &CBS,
                    &cache_dir,
                    pengudroid_nativebridge::ARM64_ISA,
                );
                match prev_ld {
                    Some(v) => std::env::set_var("LD_LIBRARY_PATH", v),
                    None => std::env::remove_var("LD_LIBRARY_PATH"),
                }
                if let Some(v) = prev_preload {
                    std::env::set_var("LD_PRELOAD", v);
                }
                if let Err(e) = init_res {
                    eprintln!("pengudroid vm: ARM64 bridge initialize failed: {e}");
                    return 1;
                } else {
                    println!(
                        "pengudroid vm: initialized ARM64 bridge from {} (zero ART/framework)",
                        open_path.display()
                    );
                    let bridge_state = std::rc::Rc::new(std::cell::RefCell::new((
                        translator,
                        Vec::<pengudroid_nativebridge::GuestLibrary>::new(),
                        std::collections::HashSet::<String>::new(),
                    )));
                    let loader_state = std::rc::Rc::clone(&bridge_state);
                    vm.set_native_loader(Box::new(move |so_path: &str| {
                        let mut st = loader_state.borrow_mut();
                        if st.2.contains(so_path) {
                            return Ok(());
                        }
                        // (path, JNI_OnLoad trampoline if any, is_main_library)
                        let mut on_loads: Vec<(String, *mut std::ffi::c_void, bool)> = Vec::new();
                        if let Some(parent) = Path::new(so_path).parent() {
                            for dep_name in ["libc++_shared.so", "libfmod.so", "libfmodstudio.so"] {
                                let dep = parent.join(dep_name);
                                let dep_str = dep.to_string_lossy().into_owned();
                                if dep.is_file() && dep_str != so_path && !st.2.contains(&dep_str) {
                                    if let Ok(dep_lib) = st.0.load_library(&dep) {
                                        // Dependencies need their JNI_OnLoad too:
                                        // libfmod caches the JavaVM there and
                                        // FMOD_System_Create fails with
                                        // FMOD_ERR_INVALID_HANDLE (28) without it.
                                        let ptr = st.0.jni_on_load(&dep_lib).ok().unwrap_or(std::ptr::null_mut());
                                        st.1.push(dep_lib);
                                        st.2.insert(dep_str.clone());
                                        on_loads.push((dep_str, ptr, false));
                                    }
                                }
                            }
                        }
                        let lib = st
                            .0
                            .load_library(Path::new(so_path))
                            .map_err(|e| format!("bridge load_library({so_path}): {e}"))?;
                        st.2.insert(so_path.to_string());
                        let on_load_ptr = st.0.jni_on_load(&lib).ok().unwrap_or(std::ptr::null_mut());
                        st.1.push(lib);
                        on_loads.push((so_path.to_string(), on_load_ptr, true));
                        drop(st);
                        type FnOnLoad = unsafe extern "C" fn(
                            *mut std::ffi::c_void,
                            *mut std::ffi::c_void,
                        ) -> i32;
                        for (path, ptr, is_main) in on_loads {
                            if ptr.is_null() {
                                continue;
                            }
                            let f: FnOnLoad = unsafe { std::mem::transmute(ptr) };
                            let ver = unsafe {
                                f(
                                    pengudroid_dexvm::jni_host::java_vm_ptr(),
                                    std::ptr::null_mut(),
                                )
                            };
                            if ver < 0 {
                                if is_main {
                                    return Err(format!("JNI_OnLoad({path}) returned {ver}"));
                                }
                                eprintln!("pengudroid vm: JNI_OnLoad({path}) returned {ver} (dependency; continuing)");
                            } else if std::env::var_os("PENGUDROID_ARM64_TRACE_IMPORTS").is_some() {
                                eprintln!("[pengudroid-arm64] JNI_OnLoad({path}) -> {ver:#x}");
                            }
                        }
                        Ok(())
                    }));
                    let sym_state = std::rc::Rc::clone(&bridge_state);
                    vm.set_symbol_resolver(Box::new(move |sym: &str, shorty_str: &str| {
                        let st = sym_state.borrow();
                        let shorty = pengudroid_nativebridge::Shorty::parse(shorty_str).ok()?;
                        for lib in &st.1 {
                            if let Ok(gf) = st.0.guest_function(lib, sym, &shorty) {
                                return Some(gf.address() as usize);
                            }
                        }
                        None
                    }));
                    let wrap_state = std::rc::Rc::clone(&bridge_state);
                    vm.set_pointer_wrapper(Box::new(move |raw_ptr: usize, shorty_str: &str| {
                        let st = wrap_state.borrow();
                        let shorty = pengudroid_nativebridge::Shorty::parse(shorty_str).ok()?;
                        st.0.trampoline_for_function_pointer(
                            raw_ptr as *const std::ffi::c_void,
                            &shorty,
                        )
                        .ok()
                        .map(|p| p as usize)
                    }));
                }
                }
            }
        } else {
            // Own-crate / DexVM path: never require an Android runtime image or an
            // external translator. Continue into the Java application; native
            // libraries that need ARM64 translation report their own load errors.
            eprintln!(
                "pengudroid vm: no ARM64 native bridge found; continuing with the DexVM Java path \
                 (pure-DEX code runs, ARM64 .so libraries are unavailable)"
            );
        }
    }

    let mut dex_count = 0usize;
    for entry in entries {
        if entry.starts_with("classes") && entry.ends_with(".dex") && !entry.contains('/') {
            match apk::extract_named(apk_path, &entry) {
                Ok(bytes) => {
                    if let Err(e) = vm.load_dex(&bytes) {
                        eprintln!("pengudroid vm: failed to load {entry}: {e}");
                        return 1;
                    }
                    dex_count += 1;
                }
                Err(e) => {
                    eprintln!("pengudroid vm: failed to extract {entry}: {e}");
                    return 1;
                }
            }
        }
    }
    println!(
        "pengudroid vm: loaded {dex_count} DEX file(s) for {} (zero ART/framework modules)",
        info.package
    );
    let Some(act) = info.main_activity_name() else {
        eprintln!("pengudroid vm: no main activity found in manifest");
        return 1;
    };
    let resolved = info.resolve(act);
    let desc = format!("L{};", resolved.replace('.', "/"));
    if std::env::var_os(crate::display::SURFACE_W_ENV).is_none() {
        std::env::set_var(crate::display::SURFACE_W_ENV, "1280");
    }
    if std::env::var_os(crate::display::SURFACE_H_ENV).is_none() {
        std::env::set_var(crate::display::SURFACE_H_ENV, "720");
    }
    if let Err(error) = crate::runner::ensure_daemon(&pengudroid_proto::default_socket_path()) {
        eprintln!("pengudroid vm: warning: daemon not started: {error}");
    }
    println!("pengudroid vm: launching {desc}");
    let violations = match loaded_android_runtime_components() {
        Ok(paths) => paths,
        Err(error) => { eprintln!("pengudroid vm: cannot verify runtime mappings: {error}"); return 1; }
    };
    if !violations.is_empty() {
        eprintln!("pengudroid vm: independent backend found forbidden Android runtime mappings: {violations:?}");
        return 1;
    }
    {
        let mut state = pengudroid_dexvm::jni_host::jni_state().lock().unwrap();
        let bundle = state.heap.new_instance("Landroid/os/Bundle;");
        let values: Vec<_> = info.application_meta.iter().map(|(name,value)| {
            let value = match value {
                apk::MetaValue::Str(s) => pengudroid_dexvm::Value::Ref(Some(state.heap.new_string(s.clone()))),
                apk::MetaValue::Int(v) => pengudroid_dexvm::Value::Int(*v),
                apk::MetaValue::Bool(v) => pengudroid_dexvm::Value::Int(*v as i32),
                apk::MetaValue::Ref(v) | apk::MetaValue::ValueRef(v) => pengudroid_dexvm::Value::Int(*v as i32),
            }; (name.clone(),value)
        }).collect();
        if let Some(pengudroid_dexvm::HeapObject::Instance{fields,..})=state.heap.get_mut(bundle){fields.extend(values);}
        vm.static_fields.insert("PENGUDROID_MANIFEST_META".into(),pengudroid_dexvm::Value::Ref(Some(bundle)));
    }
    let application = info.application_class.as_ref().map(|name|format!("L{};",name.replace('.',"/"))).unwrap_or_else(||"Landroid/app/Application;".into());
    let result = vm.launch_application(&application).and_then(|_| vm.launch_activity(&desc));
    let violations = match loaded_android_runtime_components() {
        Ok(paths) => paths,
        Err(error) => { eprintln!("pengudroid vm: cannot verify runtime mappings: {error}"); return 1; }
    };
    let missing_jni = pengudroid_dexvm::jni_host::missing_jni_calls();
    let write_report = |vm: &pengudroid_dexvm::Vm, phase: &str| {
    if let Some(path) = std::env::var_os("PENGUDROID_COMPAT_REPORT") {
        let report = serde_json::json!({
            "schema": 1, "observation_phase": phase, "version": env!("CARGO_PKG_VERSION"), "backend": "pengu",
            "package": info.package, "launch_returned": result.is_ok(),
            "launch_error": result.as_ref().err(), "gameplay_verified": false,
            "forbidden_android_runtime_mappings": violations,
            "missing_methods": vm.all_missing_methods(),
            "worker_failures": vm.worker_failures(),
            "unimplemented_jni_calls": pengudroid_dexvm::jni_host::missing_jni_calls(),
            "jni_table": {"function_slots": 229, "wired_slots": pengudroid_dexvm::jni_host::wired_jni_slots(),
                "note": "Wired handlers include partial implementations; this is not an Android compatibility percentage."}
        });
        if let Err(error) = std::fs::write(&path, serde_json::to_vec_pretty(&report).unwrap()) {
            eprintln!("pengudroid vm: cannot write compatibility report: {error}");
        }
    }
    };
    write_report(&vm, "activity_lifecycle_returned");
    if !violations.is_empty() { eprintln!("pengudroid vm: unexpected ART/framework mapping: {violations:?}"); return 1; }
    match &result {
        Ok(_) => {
            println!("pengudroid vm: launch_activity returned ({} unimplemented method(s), {} unimplemented JNI slot(s); rendering not verified)", vm.all_missing_methods().len(), missing_jni.len());
            if let Ok(seconds) = std::env::var("PENGUDROID_PENGU_WAIT_SECS") {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds.parse().unwrap_or(0));
                let mut next_report = std::time::Instant::now();
                while std::time::Instant::now() < deadline {
                    if std::time::Instant::now() >= next_report {
                        write_report(&vm, "main_queue_running");
                        next_report = std::time::Instant::now() + std::time::Duration::from_secs(2);
                    }
                    if let Err(error) = vm.pump_main_messages() { eprintln!("pengudroid vm: main queue failed: {error}"); return 1; }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                vm.shutdown_workers();
                write_report(&vm, "bounded_run_finished");
            } else if let Err(error) = vm.run_main_loop() {
                eprintln!("pengudroid vm: main Looper failed: {error}"); return 1;
            }
            0
        }
        Err(e) => {
            eprintln!("pengudroid vm: activity failed: {e}");
            1
        }
    }
}

fn loaded_android_runtime_components() -> Result<Vec<String>, String> {
    let names = ["libart.so", "libartd.so", "libandroid_runtime.so", "libandroidfw.so", "libhwui.so",
        "libgui.so", "libjavacore.so", "libopenjdk.so", "framework.jar", "core-oj.jar", "core-libart.jar"];
    let mut found = std::collections::BTreeSet::new();
    let maps = std::fs::read_to_string("/proc/self/maps").map_err(|error| error.to_string())?;
    {
        for line in maps.lines() {
            if let Some(path) = line.split_whitespace().nth(5) {
                if Path::new(path).file_name().and_then(|name| name.to_str()).is_some_and(|name| names.contains(&name)) {
                    found.insert(path.to_string());
                }
            }
        }
    }
    Ok(found.into_iter().collect())
}

pub fn compatibility_index() -> i32 {
    let mappings = match loaded_android_runtime_components() {
        Ok(paths) => paths,
        Err(error) => { eprintln!("pengudroid: cannot audit runtime mappings: {error}"); return 1; }
    };
    println!("{}", serde_json::to_string_pretty(&serde_json::json!({
        "schema": 1, "version": env!("CARGO_PKG_VERSION"), "backend": "pengu",
        "jni_function_slots": 229, "wired_jni_slots": pengudroid_dexvm::jni_host::wired_jni_slots(),
        "note": "Wiring is not semantic conformance or whole-Android compatibility.",
        "forbidden_android_runtime_mappings": mappings,
    })).unwrap());
    0
}

#[cfg(test)]
mod data_dir_tests {
    use super::*;

    #[test]
    fn moving_a_tree_keeps_files_links_and_nesting() {
        let base = std::env::temp_dir().join(format!("pd-move-{}", std::process::id()));
        let from = base.join("from");
        std::fs::create_dir_all(from.join("shared_prefs")).unwrap();
        std::fs::write(from.join("shared_prefs/login.xml"), "token").unwrap();
        std::os::unix::fs::symlink("shared_prefs/login.xml", from.join("link")).unwrap();
        let to = base.join("disk/data/pkg");
        // copy_tree is what a cross-device move falls back to.
        copy_tree(&from, &to).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("shared_prefs/login.xml")).unwrap(), "token");
        assert_eq!(std::fs::read_link(to.join("link")).unwrap(), PathBuf::from("shared_prefs/login.xml"));
        std::fs::remove_dir_all(&to).unwrap();
        move_tree(&from, &to).unwrap();
        assert!(!from.exists());
        assert!(to.join("shared_prefs/login.xml").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_prefix_is_per_package() {
        let p = default_prefix("com.example.game");
        assert!(p.ends_with("com.example.game"));
        assert!(p.to_string_lossy().contains("pengudroid/prefixes"));
    }

    #[test]
    fn prefix_layout_and_env_overrides() {
        let dir = std::env::temp_dir().join(format!("pd-prefix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let env = create_prefix(&dir, "com.example").unwrap();
        for sub in ["files", "cache", "code_cache", "shared_prefs"] {
            assert!(dir.join(sub).is_dir(), "{sub} missing");
        }
        assert!(env.iter().any(|(k, _)| k == "ANDROID_DATA"));
        assert!(dir.join("pengudroid.env").is_file());

        std::fs::write(
            dir.join("pengudroid.env"),
            "# comment\n\nPENGUDROID_WINDOW_WIDTH=1600\nFOO=bar\n",
        )
        .unwrap();
        let env = create_prefix(&dir, "com.example").unwrap();
        assert!(env.contains(&("PENGUDROID_WINDOW_WIDTH".into(), "1600".into())));
        assert!(env.contains(&("FOO".into(), "bar".into())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_names_are_stable() {
        assert_eq!(Backend::Native.name(), "native");
        assert_eq!(Backend::Pengu.name(), "pengu");
    }
}

fn needs_native_bridge(apks: &[String]) -> bool {
    let mut arm = false;
    for apk in apks {
        let Ok(libs) = crate::apk::native_libs(apk) else { continue };
        for lib in libs {
            match lib.abi.as_str() {
                "x86_64" => return false,
                "arm64-v8a" | "armeabi-v7a" => arm = true,
                _ => {}
            }
        }
    }
    arm
}
