//! H.264 decoding shared by every PenguDroid target. Each operating system uses its own
//! native decoder path, matching the DivaX Native layout:
//!
//! | OS      | Backend                                             |
//! | ------- | --------------------------------------------------- |
//! | Linux   | FFmpeg (`libavcodec` / `libavutil`, loaded at run time) |
//! | Windows | FFmpeg (`avcodec-*.dll` / `avutil-*.dll`)            |
//! | macOS   | VideoToolbox (`VTDecompressionSession`)              |
//! | Android | MediaCodec (`libmediandk.so`)                        |
//!
//! All backends produce tight NV12 planes ([`DecodedFrame`]): full-size luma and half-size
//! interleaved chroma. The `HostDecoder` type is the platform decoder.

/// One decoded picture: full-size luma and half-size interleaved chroma, tight.
#[derive(Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub uv_plane: Vec<u8>,
    pub pts: (u32, u32),
}

/// Split an Annex-B byte stream (`00 00 01` or `00 00 00 01` start codes) into raw NAL units.
pub fn parse_annex_b(es: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0;
    let mut nal_start: Option<usize> = None;
    while i < es.len() {
        let sc_len = if es[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if es[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(start) = nal_start
                && start < i
            {
                nals.push(&es[start..i]);
            }
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nal_start
        && start < es.len()
    {
        nals.push(&es[start..]);
    }
    nals
}

/// The thin interface every backend implements.
pub trait VideoDecoder {
    /// Whether pictures come out in display order; callers reorder when false.
    const DISPLAY_ORDER: bool;
    fn new_decoder() -> Self
    where
        Self: Sized;
    /// Let the host decoder keep pictures on the GPU when the platform supports it.
    fn want_gpu_frames(&mut self, _on: bool) {}
    /// Decode one access unit; at most one picture out per call.
    fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame>;
    /// Drain queued pictures at stream end.
    fn finish(&mut self) -> Option<DecodedFrame> {
        None
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos", target_os = "android")))]
compile_error!("unsupported target for pengudroid-video");

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub mod ffmpeg;

#[cfg(target_os = "linux")]
mod platform {
    pub use crate::ffmpeg::FfmpegDecoder as HostDecoder;
}
#[cfg(windows)]
mod platform {
    pub use crate::ffmpeg::FfmpegDecoder as HostDecoder;
}
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(target_os = "android")]
#[path = "android.rs"]
mod platform;

pub use platform::HostDecoder;

impl VideoDecoder for HostDecoder {
    const DISPLAY_ORDER: bool = HostDecoder::DISPLAY_ORDER;

    fn new_decoder() -> Self {
        HostDecoder::new()
    }

    fn want_gpu_frames(&mut self, on: bool) {
        HostDecoder::want_gpu_frames(self, on);
    }

    fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
        HostDecoder::decode(self, es, pts)
    }

    fn finish(&mut self) -> Option<DecodedFrame> {
        HostDecoder::finish(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_splits_three_and_four_byte_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xce, 0, 0, 1, 0x65, 0x88, 0,
        ];
        let nals = parse_annex_b(&stream);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x42]);
        assert_eq!(nals[1], &[0x68, 0xce]);
        assert_eq!(nals[2], &[0x65, 0x88, 0]);
    }

    #[test]
    fn annex_b_empty_and_trailing_start_code() {
        assert!(parse_annex_b(&[]).is_empty());
        assert!(parse_annex_b(&[0, 0, 1]).is_empty());
    }
}
