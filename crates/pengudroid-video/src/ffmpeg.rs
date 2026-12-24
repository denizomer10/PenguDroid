//! Portable FFmpeg H.264 decoder loaded at runtime (`libloading`), so PenguDroid builds
//! without FFmpeg development headers. The structure offsets match FFmpeg 7/8
//! (`libavcodec` 61..=63, the same table measured in DivaX Native).

use crate::DecodedFrame;
use libloading::Library;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::path::PathBuf;

const AV_CODEC_ID_H264: c_int = 27;
const AV_PIX_FMT_YUV420P: c_int = 0;
const AV_PIX_FMT_YUVJ420P: c_int = 12;
const AV_PIX_FMT_NV12: c_int = 23;
const EAGAIN: c_int = -11;

// Offsets in FFmpeg 7/8's public structures (64-bit), measured by DivaX Native.
const PACKET_PTS: usize = 8;
const PACKET_DATA: usize = 24;
const FRAME_LINESIZE: usize = 64;
const FRAME_WIDTH: usize = 104;
const FRAME_HEIGHT: usize = 108;
const FRAME_FORMAT: usize = 116;

type FindDecoder = unsafe extern "C" fn(c_int) -> *const c_void;
type AllocContext = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type Open = unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int;
type FreeContext = unsafe extern "C" fn(*mut *mut c_void);
type SendPacket = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
type ReceiveFrame = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type Flush = unsafe extern "C" fn(*mut c_void);
type PacketAlloc = unsafe extern "C" fn() -> *mut c_void;
type PacketFree = unsafe extern "C" fn(*mut *mut c_void);
type NewPacket = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type PacketUnref = unsafe extern "C" fn(*mut c_void);
type FrameAlloc = unsafe extern "C" fn() -> *mut c_void;
type FrameFree = unsafe extern "C" fn(*mut *mut c_void);
type FrameUnref = unsafe extern "C" fn(*mut c_void);
type OptSet = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int;

struct Ffmpeg {
    _util: Library,
    _codec: Library,
    find_decoder: FindDecoder,
    alloc_context: AllocContext,
    open: Open,
    free_context: FreeContext,
    send_packet: SendPacket,
    receive_frame: ReceiveFrame,
    flush: Flush,
    packet_alloc: PacketAlloc,
    packet_free: PacketFree,
    new_packet: NewPacket,
    packet_unref: PacketUnref,
    frame_alloc: FrameAlloc,
    frame_free: FrameFree,
    frame_unref: FrameUnref,
    opt_set: OptSet,
}

// SAFETY: function pointers into libraries that stay loaded; no mutable state.
unsafe impl Send for Ffmpeg {}
// SAFETY: as above.
unsafe impl Sync for Ffmpeg {}

fn symbol<T: Copy>(lib: &Library, name: &[u8]) -> Option<T> {
    // SAFETY: caller names a real symbol with its true signature.
    unsafe { lib.get::<T>(name).ok().map(|s| *s) }
}

fn dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::var_os("PENGUDROID_FFMPEG_DIR") {
        dirs.push(PathBuf::from(d));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin) = exe.parent()
    {
        dirs.push(bin.join("lib"));
        dirs.push(bin.join("../lib"));
    }
    dirs
}

fn util_names() -> &'static [&'static str] {
    #[cfg(target_os = "windows")]
    {
        &[
            "avutil-62.dll", "avutil-61.dll", "avutil-60.dll", "avutil-59.dll", "avutil.dll",
        ]
    }
    #[cfg(not(target_os = "windows"))]
    {
        &[
            "libavutil.so.62",
            "libavutil.so.61",
            "libavutil.so.60",
            "libavutil.so.59",
            "libavutil.dylib",
            "libavutil.so",
        ]
    }
}

fn codec_names() -> &'static [&'static str] {
    #[cfg(target_os = "windows")]
    {
        &[
            "avcodec-63.dll", "avcodec-62.dll", "avcodec-61.dll", "avcodec-60.dll", "avcodec-59.dll",
            "avcodec.dll",
        ]
    }
    #[cfg(not(target_os = "windows"))]
    {
        &[
            "libavcodec.so.63",
            "libavcodec.so.62",
            "libavcodec.so.61",
            "libavcodec.so.60",
            "libavcodec.so.59",
            "libavcodec.dylib",
            "libavcodec.so",
        ]
    }
}

fn open_named(names: &[&str]) -> Option<Library> {
    let mut paths: Vec<PathBuf> = dirs().into_iter().flat_map(|d| names.iter().map(move |n| d.join(n))).collect();
    paths.extend(names.iter().map(PathBuf::from));
    for path in paths {
        // SAFETY: loading a shared library by path; the library stays loaded for the process.
        if let Ok(lib) = unsafe { Library::new(path.as_os_str()) } {
            return Some(lib);
        }
    }
    None
}

fn loaded() -> Option<&'static Ffmpeg> {
    static FFMPEG: std::sync::OnceLock<Option<Ffmpeg>> = std::sync::OnceLock::new();
    FFMPEG
        .get_or_init(|| {
            let util = open_named(util_names())?;
            let codec = open_named(codec_names())?;
            // SAFETY: symbols below are FFmpeg's documented entry points.
            unsafe {
                let version: unsafe extern "C" fn() -> c_uint = symbol(&codec, b"avcodec_version\0")?;
                let major = version() >> 16;
                if !(61..=63).contains(&major) {
                    return None;
                }
                Some(Ffmpeg {
                    find_decoder: symbol(&codec, b"avcodec_find_decoder\0")?,
                    alloc_context: symbol(&codec, b"avcodec_alloc_context3\0")?,
                    open: symbol(&codec, b"avcodec_open2\0")?,
                    free_context: symbol(&codec, b"avcodec_free_context\0")?,
                    send_packet: symbol(&codec, b"avcodec_send_packet\0")?,
                    receive_frame: symbol(&codec, b"avcodec_receive_frame\0")?,
                    flush: symbol(&codec, b"avcodec_flush_buffers\0")?,
                    packet_alloc: symbol(&codec, b"av_packet_alloc\0")?,
                    packet_free: symbol(&codec, b"av_packet_free\0")?,
                    new_packet: symbol(&codec, b"av_new_packet\0")?,
                    packet_unref: symbol(&codec, b"av_packet_unref\0")?,
                    frame_alloc: symbol(&util, b"av_frame_alloc\0")?,
                    frame_free: symbol(&util, b"av_frame_free\0")?,
                    frame_unref: symbol(&util, b"av_frame_unref\0")?,
                    opt_set: symbol(&util, b"av_opt_set\0")?,
                    _util: util,
                    _codec: codec,
                })
            }
        })
        .as_ref()
}

/// Software H.264 decoder over FFmpeg's stable ABI. Used on Linux and Windows (and anywhere an
/// FFmpeg runtime is installed); macOS/Android use their OS decoders.
pub struct FfmpegDecoder {
    context: *mut c_void,
    packet: *mut c_void,
    frame: *mut c_void,
    queue: VecDeque<DecodedFrame>,
    failed: bool,
    logged: bool,
}

// SAFETY: the decoder is used by one thread at a time behind the caller's lock; FFmpeg
// contexts are movable between threads when not used concurrently.
unsafe impl Send for FfmpegDecoder {}

impl FfmpegDecoder {
    pub const DISPLAY_ORDER: bool = true;

    pub fn new() -> Self {
        Self {
            context: std::ptr::null_mut(),
            packet: std::ptr::null_mut(),
            frame: std::ptr::null_mut(),
            queue: VecDeque::new(),
            failed: false,
            logged: false,
        }
    }

    pub fn want_gpu_frames(&mut self, _on: bool) {}

    fn complain(&mut self, what: &str) {
        if !self.logged {
            self.logged = true;
            eprintln!("[video] {what}; pictures will be unavailable");
        }
    }

    fn ready(&mut self) -> Option<&'static Ffmpeg> {
        if self.failed {
            return None;
        }
        let Some(av) = loaded() else {
            self.failed = true;
            self.complain("no FFmpeg (libavcodec 61..=63) found");
            return None;
        };
        if !self.context.is_null() {
            return Some(av);
        }
        // SAFETY: FFmpeg allocation/open calls with pointers it returns.
        unsafe {
            let codec = (av.find_decoder)(AV_CODEC_ID_H264);
            if codec.is_null() {
                self.failed = true;
                self.complain("this FFmpeg has no H.264 decoder");
                return None;
            }
            self.context = (av.alloc_context)(codec);
            if self.context.is_null() {
                self.failed = true;
                return None;
            }
            (av.opt_set)(self.context, c"thread_type".as_ptr(), c"slice".as_ptr(), 0);
            (av.opt_set)(self.context, c"threads".as_ptr(), c"2".as_ptr(), 0);
            if (av.open)(self.context, codec, std::ptr::null_mut()) < 0 {
                (av.free_context)(&mut self.context);
                self.failed = true;
                self.complain("cannot open the H.264 decoder");
                return None;
            }
            self.packet = (av.packet_alloc)();
            self.frame = (av.frame_alloc)();
        }
        if self.packet.is_null() || self.frame.is_null() {
            self.failed = true;
            return None;
        }
        Some(av)
    }

    pub fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
        let av = self.ready()?;
        if !es.is_empty() {
            let status = self.send(av, es, pts);
            if status < 0 && status != EAGAIN && !self.logged {
                self.logged = true;
                eprintln!("[video] H.264 decode error {status} (es={} B)", es.len());
            }
            self.receive(av, pts);
        }
        self.queue.pop_front()
    }

    fn send(&mut self, av: &Ffmpeg, es: &[u8], pts: (u32, u32)) -> c_int {
        // SAFETY: the packet is ours; `av_new_packet` gives it `es.len()` writable bytes at
        // `data`, where the stream is copied.
        unsafe {
            if (av.new_packet)(self.packet, es.len() as c_int) != 0 {
                return EAGAIN;
            }
            let data = *self.packet.cast::<u8>().add(PACKET_DATA).cast::<*mut u8>();
            std::ptr::copy_nonoverlapping(es.as_ptr(), data, es.len());
            *self.packet.cast::<u8>().add(PACKET_PTS).cast::<i64>() =
                (i64::from(pts.0) << 32) | i64::from(pts.1);
            let status = (av.send_packet)(self.context, self.packet);
            (av.packet_unref)(self.packet);
            status
        }
    }

    fn receive(&mut self, av: &Ffmpeg, pts: (u32, u32)) {
        // SAFETY: the frame is ours; once received, its planes hold `height` rows of `linesize`
        // bytes, valid until `av_frame_unref`.
        unsafe {
            while (av.receive_frame)(self.context, self.frame) == 0 {
                let f = self.frame.cast::<u8>();
                let format = *f.add(FRAME_FORMAT).cast::<c_int>();
                let planes = f.cast::<*const u8>();
                let lines = f.add(FRAME_LINESIZE).cast::<c_int>();
                let width = *f.add(FRAME_WIDTH).cast::<c_int>() as usize;
                let height = *f.add(FRAME_HEIGHT).cast::<c_int>() as usize;
                let strides = [*lines, *lines.add(1), *lines.add(2)];
                let ok = match format {
                    AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => {
                        width > 0
                            && height > 0
                            && strides[0] as usize >= width
                            && strides[1] as usize >= width / 2
                            && strides[2] as usize >= width / 2
                    }
                    AV_PIX_FMT_NV12 => {
                        width > 0
                            && height > 0
                            && width.is_multiple_of(2)
                            && strides[0] as usize >= width
                            && strides[1] as usize >= width
                    }
                    _ => false,
                };
                if !ok {
                    self.complain(&format!("unexpected picture format {format}"));
                } else {
                    let row = |plane: usize, y: usize, len: usize| {
                        std::slice::from_raw_parts(
                            (*planes.add(plane)).add(y * strides[plane] as usize),
                            len,
                        )
                    };
                    let mut y_plane = Vec::with_capacity(width * height);
                    for y in 0..height {
                        y_plane.extend_from_slice(row(0, y, width));
                    }
                    let (cw, ch) = (width / 2, height / 2);
                    let mut uv_plane = Vec::with_capacity(width * ch);
                    if format == AV_PIX_FMT_NV12 {
                        for y in 0..ch {
                            uv_plane.extend_from_slice(row(1, y, width));
                        }
                    } else {
                        for y in 0..ch {
                            let (u, v) = (row(1, y, cw), row(2, y, cw));
                            for x in 0..cw {
                                uv_plane.push(u[x]);
                                uv_plane.push(v[x]);
                            }
                            if width % 2 == 1 {
                                uv_plane.extend_from_slice(&[128, 128]);
                            }
                        }
                    }
                    self.queue.push_back(DecodedFrame {
                        width: width as u32,
                        height: height as u32,
                        y_plane,
                        uv_plane,
                        pts,
                    });
                }
                (av.frame_unref)(self.frame);
            }
        }
    }

    pub fn finish(&mut self) -> Option<DecodedFrame> {
        if !self.context.is_null()
            && let Some(av) = loaded()
        {
            // SAFETY: a null packet asks the open decoder to drain, then flush for the next stream.
            unsafe {
                (av.send_packet)(self.context, std::ptr::null());
                self.receive(av, (u32::MAX, u32::MAX));
                (av.flush)(self.context);
            }
        }
        self.queue.pop_front()
    }
}

impl Default for FfmpegDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        let Some(av) = loaded() else { return };
        // SAFETY: each pointer was allocated by FFmpeg and is freed once.
        unsafe {
            if !self.frame.is_null() {
                (av.frame_free)(&mut self.frame);
            }
            if !self.packet.is_null() {
                (av.packet_free)(&mut self.packet);
            }
            if !self.context.is_null() {
                (av.free_context)(&mut self.context);
            }
        }
    }
}

#[allow(dead_code)]
fn _symbol_keeps_cstr_import(_: &CStr) {
    let _ = CString::new("");
}
