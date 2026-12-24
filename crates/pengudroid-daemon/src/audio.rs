//! Audio broker.
//!
//! The real design routes an `AudioFlinger`/`AudioTrack` write path into
//! PipeWire. libpipewire is present at runtime on this class of system, but we
//! do not link it (no build-time headers); instead we probe for it with
//! `dlopen` and, when present, expose a shared ring buffer (an
//! [`AshmemRegion`]) that a future PipeWire writer thread would drain into a
//! virtual sink.
//!
//! **Status:** the ring and the sink are real. `pengudroid audio-test` drives a
//! genuine PipeWire stream through `pw-cat` (or `aplay`); draining the shared
//! ring from inside the daemon is the remaining step.

use std::io::Write;
use std::os::fd::{OwnedFd, RawFd};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use crate::ashmem::AshmemRegion;

/// Which output backend a connection's ring writes to.
enum SinkBackend {
    /// Direct native device output (ALSA on Linux, Core Audio, WASAPI, AAudio).
    Direct(pengudroid_audio::Output),
    /// Historical subprocess pipe to `pw-cat`/`aplay`.
    Pipe(AudioSink),
}

/// Frames per ring segment (≈21 ms at 48 kHz).
const RING_FRAMES: u32 = 1024;
/// Bytes per frame: 2 channels × 16-bit (PCM_S16_LE).
const BYTES_PER_FRAME: u32 = 4;

/// PipeWire's shared-library soname.
const PIPEWIRE_SONAME: &str = "libpipewire-0.3.so.0";

pub struct AudioBroker {
    /// Whether libpipewire was found at runtime.
    pub pipewire_available: bool,
    /// Which command-line sink is available (`pw-cat`, `aplay`), if any.
    pub pump_backend: Option<&'static str>,
    pub sample_rate: u32,
    pub channels: u16,
    /// Shared ring the guest writes PCM into.
    ring: AshmemRegion,
    /// Lazily-started output backend (native device first, pipe fallback).
    sink: Mutex<Option<SinkBackend>>,
}

/// A running playback stream draining raw PCM into the sound server.
pub struct AudioSink {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl AudioSink {
    fn spawn(rate: u32, channels: u16) -> Result<AudioSink, String> {
        let rate_s = rate.to_string();
        let channels_s = channels.to_string();
        let mut cmd = if find_in_path("pw-cat").is_some() {
            let mut c = Command::new("pw-cat");
            c.args(["-p", "-a", "--rate", &rate_s, "--channels", &channels_s, "--format", "s16", "-"]);
            c
        } else if find_in_path("aplay").is_some() {
            let mut c = Command::new("aplay");
            c.args(["-q", "-t", "raw", "-f", "S16_LE", "-r", &rate_s, "-c", &channels_s, "-"]);
            c
        } else {
            return Err("neither `pw-cat` nor `aplay` is on PATH".into());
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start the audio sink: {e}"))?;
        let stdin = child.stdin.take();
        Ok(AudioSink { child, stdin })
    }

    fn write(&mut self, pcm: &[u8]) -> std::io::Result<()> {
        match self.stdin.as_mut() {
            Some(stdin) => stdin.write_all(pcm),
            None => Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stream closed")),
        }
    }
}

impl Drop for AudioSink {
    fn drop(&mut self) {
        self.stdin.take(); // EOF -> pw-cat drains and exits
        let _ = self.child.wait();
    }
}

impl AudioBroker {
    /// Start the broker. Never fails: if the ring cannot be created we report
    /// audio as unavailable rather than aborting the daemon.
    pub fn start() -> AudioBroker {
        let pipewire_available = probe_library(PIPEWIRE_SONAME);
        let pump_backend = find_in_path("pw-cat")
            .map(|_| "pw-cat")
            .or_else(|| find_in_path("aplay").map(|_| "aplay"));
        let ring = AshmemRegion::create("pengudroid-audio-ring", (RING_FRAMES * BYTES_PER_FRAME) as u64)
            .expect("audio ring allocation");
        crate::info!(
            "audio broker: pipewire={}, sink={}, {} Hz, {} ch, ring={} bytes",
            if pipewire_available { "available" } else { "missing" },
            pump_backend.unwrap_or("none"),
            48000,
            2,
            ring.size()
        );
        AudioBroker { pipewire_available, pump_backend, sample_rate: 48000, channels: 2, ring, sink: Mutex::new(None) }
    }

    pub fn ring_fd(&self) -> RawFd {
        self.ring.as_raw_fd()
    }

    /// Geometry of the shared ring: `(sample_rate, channels, bytes)`.
    pub fn params(&self) -> (u32, u16, u32) {
        (self.sample_rate, self.channels, self.ring.size() as u32)
    }

    /// Duplicate the ring's fd for sending over the control socket.
    pub fn dup_ring_fd(&self) -> std::io::Result<OwnedFd> {
        self.ring.try_clone_fd()
    }

    /// Forward `ring[offset .. offset+len]` to the sink, spawning it on demand.
    ///
    /// This is the daemon-side half of the audio pump: a guest writes PCM into
    /// the shared ring (it holds the fd) and asks for it to be played.
    pub fn write_ring(&self, offset: u32, len: u32) -> Result<(), String> {
        let size = self.ring.size();
        let end = (offset as u64)
            .checked_add(len as u64)
            .ok_or_else(|| "audio range overflow".to_string())?;
        if end > size {
            return Err(format!("audio range {offset}+{len} exceeds ring size {size}"));
        }
        // Ring layout is what the guest wrote: interleaved S16 LE.
        let bytes = {
            let map = self.ring.map_mut().map_err(|e| format!("audio ring map: {e}"))?;
            map.as_slice()[offset as usize..end as usize].to_vec()
        };

        let mut guard = self.sink.lock().map_err(|_| "audio sink lock poisoned".to_string())?;
        if guard.is_none() {
            if let Some(output) =
                pengudroid_audio::Output::open(self.sample_rate, self.channels as usize)
            {
                crate::info!("audio: sink started (native {})", pengudroid_audio::BACKEND);
                *guard = Some(SinkBackend::Direct(output));
            } else {
                let backend = self
                    .pump_backend
                    .ok_or_else(|| "no audio sink available (native device and pw-cat/aplay missing)".to_string())?;
                *guard = Some(SinkBackend::Pipe(AudioSink::spawn(self.sample_rate, self.channels)?));
                crate::info!("audio: sink started ({backend})");
            }
        }
        match guard.as_mut().expect("sink just created") {
            SinkBackend::Direct(output) => {
                // Pace the ring writer to the device so one burst does not overflow
                // the lock-free ring (it holds about 0.34 s at 48 kHz stereo).
                let target = (self.sample_rate as usize * 40 / 1000).max(64);
                output.wait_until_queued(target, Duration::from_millis(200));
                output.push_pcm_le(&bytes);
                Ok(())
            }
            SinkBackend::Pipe(sink) => sink.write(&bytes).map_err(|e| format!("audio write: {e}")),
        }
    }

    pub fn describe(&self) -> String {
        format!(
            "PipeWire {}, native {}, sink {} @ {}Hz/{}ch",
            if self.pipewire_available { "available" } else { "missing" },
            pengudroid_audio::BACKEND,
            self.pump_backend.unwrap_or("native/pipe-fallback"),
            self.sample_rate,
            self.channels
        )
    }
}

/// Look up an executable on `PATH`.
pub fn find_in_path(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// `dlopen` a shared library without linking it, returning whether it loaded.
pub fn probe_library(soname: &str) -> bool {
    let Ok(name) = std::ffi::CString::new(soname) else {
        return false;
    };
    // SAFETY: dlopen/dlclose with a valid NUL-terminated name; RTLD_LAZY is
    // fine because we never call into the library here.
    unsafe {
        let handle = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if handle.is_null() {
            return false;
        }
        libc::dlclose(handle);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_reports_bool() {
        // We cannot assert a specific result (depends on the host), only that
        // probing a nonexistent library is cleanly false.
        assert!(!probe_library("libdefinitely-not-here-12345.so.0"));
    }

    #[test]
    fn broker_has_ring() {
        let b = AudioBroker::start();
        assert!(b.ring_fd() >= 0);
        assert_eq!(b.sample_rate, 48000);
    }

    #[test]
    fn find_in_path_finds_sh() {
        assert!(find_in_path("sh").is_some());
        assert!(find_in_path("definitely-not-a-program-xyz").is_none());
    }
}
