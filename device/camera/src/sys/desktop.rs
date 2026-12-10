//! Desktop camera implementation using V4L2 on Linux and Media Foundation on
//! Windows.
//!
//! Desktop cameras don't support professional controls (ISO, focus, etc.).
//! The camera runs in the uncompressed format closest to the requested
//! resolution and frame rate when it offers one: NV12 frames upload as
//! `YCbCr420` planes and YUYV frames as one packed `YCbCr422` texture, with no
//! CPU colour conversion. A compressed MJPEG stream is decoded on the CPU and
//! uploads as `Rgb`. Each frame's planes are uploaded into textures created
//! for it, and desktop frames are always upright.
//!
//! Frame timestamps come from each platform's monotonic capture clock
//! (`v4l2_buffer.timestamp` in `CLOCK_MONOTONIC` on Linux,
//! `IMFSample::GetSampleTime` in 100-nanosecond ticks on Windows) mapped
//! through [`crate::clock::StreamClock`].
//!
//! Video recording runs the capture stream through `waterkit-codec` and
//! `waterkit-video-container` on a dedicated worker thread; raw recording
//! writes uncompressed WKRV version 2 RGBA8 frames.

#[cfg(target_os = "linux")]
mod linux;
mod recording;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "windows")]
use windows as platform;

use crate::upload::{CpuPlanes, FrameUploader, nv12_len};
use crate::{
    AnalysisFrame, CameraCapabilities, CameraConfig, CameraControls, CameraError, CameraInfo,
    ColorPrimaries, ColorRange, DynamicRangeProfile, Frame, FrameConverter, MatrixCoefficients,
    Orientation, Photo, RawPhoto, RawVideoFormat, Resolution, StabilizationMode, TransferFunction,
    VideoColorInfo,
};
use recording::RecordingSession;
use std::borrow::Cow;
use std::fmt;
use std::num::NonZeroU8;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

/// Pixel formats the desktop backends negotiate with cameras.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PixelFormat {
    /// Biplanar 4:2:0 `NV12`.
    Nv12,
    /// Packed 4:2:2 `YUYV` (`YUY2`).
    Yuyv,
    /// Motion JPEG (`MJPG`), decoded on the CPU to `RGBA8`.
    Mjpeg,
}

impl fmt::Display for PixelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nv12 => f.write_str("NV12"),
            Self::Yuyv => f.write_str("YUYV"),
            Self::Mjpeg => f.write_str("MJPEG"),
        }
    }
}

/// One advertised camera stream mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CameraMode {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub frame_rate: u32,
}

/// Negotiated stream properties returned by the platform backend when a camera
/// opens on the capture thread.
pub(super) struct OpenedStream {
    pub resolution: Resolution,
    pub frame_rate: u32,
    pub source_color: VideoColorInfo,
    pub offered_resolutions: Vec<Resolution>,
    pub offered_frame_rates: Vec<u32>,
}

/// One frame returned by the platform backend, carrying its monotonic capture
/// clock reading before `StreamClock` rebasing.
pub(super) struct CapturedSample {
    pub pixels: CapturedPixels,
    pub color: VideoColorInfo,
    pub width: u32,
    pub height: u32,
    pub capture_time: Duration,
}

/// Frame formats the desktop backend runs a camera in, most preferred first:
/// the uncompressed formats upload as they are, MJPEG needs a decode.
pub(super) const DELIVERED_FORMATS: [PixelFormat; 3] =
    [PixelFormat::Nv12, PixelFormat::Yuyv, PixelFormat::Mjpeg];

/// Default UVC 1.5 YCbCr colour description (BT.709 primaries and transfer,
/// SMPTE 170M matrix, video range) used when a driver leaves colour fields
/// unspecified.
pub(super) const UVC_YCBCR_COLOR: VideoColorInfo = VideoColorInfo {
    matrix: MatrixCoefficients::Bt601,
    primaries: ColorPrimaries::Bt709,
    transfer: TransferFunction::Sdr,
    range: ColorRange::Limited,
    content_light_level: None,
    dolby_vision: false,
};

/// MJPEG frames are JFIF (BT.601 full range) decoded to sRGB R'G'B'.
pub(super) const JFIF_RGB_COLOR: VideoColorInfo = VideoColorInfo {
    matrix: MatrixCoefficients::Bt601,
    primaries: ColorPrimaries::Bt709,
    transfer: TransferFunction::Sdr,
    range: ColorRange::Full,
    content_light_level: None,
    dolby_vision: false,
};

#[cfg(test)]
const fn default_source_color(format: PixelFormat) -> VideoColorInfo {
    match format {
        PixelFormat::Nv12 | PixelFormat::Yuyv => UVC_YCBCR_COLOR,
        PixelFormat::Mjpeg => JFIF_RGB_COLOR,
    }
}

/// Copies an NV12 frame with row stride `stride` into a tightly packed NV12
/// buffer.
pub(super) fn repack_nv12(
    data: &[u8],
    width: u32,
    height: u32,
    stride: usize,
) -> Result<Vec<u8>, CameraError> {
    let y_row = width as usize;
    let uv_row = width.div_ceil(2) as usize * 2;
    let uv_rows = height.div_ceil(2) as usize;
    if stride < y_row || stride < uv_row {
        return Err(CameraError::CaptureFailed(format!(
            "NV12 stride {stride} is narrower than {width}x{height}"
        )));
    }
    let expected = nv12_len(width, height);
    if stride == y_row && stride == uv_row {
        if data.len() < expected {
            return Err(CameraError::CaptureFailed(format!(
                "{width}x{height} NV12 frame holds {} bytes, its layout needs {expected}",
                data.len()
            )));
        }
        return Ok(data[..expected].to_vec());
    }
    let required = stride.saturating_mul(height as usize + uv_rows);
    if data.len() < required {
        return Err(CameraError::CaptureFailed(format!(
            "{width}x{height} strided NV12 frame (stride {stride}) holds {} bytes, needs {required}",
            data.len()
        )));
    }
    let mut out = Vec::with_capacity(expected);
    for row in 0..height as usize {
        let start = row * stride;
        out.extend_from_slice(&data[start..start + y_row]);
    }
    for row in 0..uv_rows {
        let start = (height as usize + row) * stride;
        out.extend_from_slice(&data[start..start + uv_row]);
    }
    Ok(out)
}

/// Copies a packed YUYV (`YUY2`) frame with row stride `stride` into a tightly
/// packed buffer.
pub(super) fn repack_yuyv(
    data: &[u8],
    width: u32,
    height: u32,
    stride: usize,
) -> Result<Vec<u8>, CameraError> {
    let row_bytes = width as usize * 2;
    if stride < row_bytes {
        return Err(CameraError::CaptureFailed(format!(
            "YUYV stride {stride} is narrower than {row_bytes} bytes"
        )));
    }
    let expected = row_bytes.saturating_mul(height as usize);
    if stride == row_bytes {
        if data.len() < expected {
            return Err(CameraError::CaptureFailed(format!(
                "{width}x{height} YUYV frame holds {} bytes, its layout needs {expected}",
                data.len()
            )));
        }
        return Ok(data[..expected].to_vec());
    }
    let required = stride.saturating_mul(height as usize);
    if data.len() < required {
        return Err(CameraError::CaptureFailed(format!(
            "{width}x{height} strided YUYV frame (stride {stride}) holds {} bytes, needs {required}",
            data.len()
        )));
    }
    let mut out = Vec::with_capacity(expected);
    for row in 0..height as usize {
        let start = row * stride;
        out.extend_from_slice(&data[start..start + row_bytes]);
    }
    Ok(out)
}

/// Standard ITU-T T.81 Annex K (Tables K.3–K.6) DHT marker segment (`0xFF 0xC4`,
/// length `0x01A2` = 418 bytes, 420 bytes total). UVC MJPEG cameras routinely
/// omit Huffman tables from each frame and rely on these fixed tables.
#[rustfmt::skip]
const MJPEG_STANDARD_DHT: [u8; 420] = [
    0xFF, 0xC4, 0x01, 0xA2,
    // Table K.3: DC luminance (Tc=0, Th=0).
    0x00,
    0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
    // Table K.5: AC luminance (Tc=1, Th=0).
    0x10,
    0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04, 0x00, 0x00, 0x01, 0x7D,
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
    // Table K.4: DC chrominance (Tc=0, Th=1).
    0x01,
    0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
    // Table K.6: AC chrominance (Tc=1, Th=1).
    0x11,
    0x00, 0x02, 0x01, 0x02, 0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77,
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

fn inject_mjpeg_dht_if_missing(bytes: &[u8]) -> Cow<'_, [u8]> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Cow::Borrowed(bytes);
    }
    let mut pos = 2;
    while pos + 1 < bytes.len() {
        if bytes[pos] != 0xFF {
            return Cow::Borrowed(bytes);
        }
        let marker_start = pos;
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            return Cow::Borrowed(bytes);
        }
        let marker = bytes[pos];
        pos += 1;
        match marker {
            // SOS reached without DHT: insert the standard MJPEG DHT segment.
            0xDA => {
                let mut patched = Vec::with_capacity(bytes.len() + MJPEG_STANDARD_DHT.len());
                patched.extend_from_slice(&bytes[..marker_start]);
                patched.extend_from_slice(&MJPEG_STANDARD_DHT);
                patched.extend_from_slice(&bytes[marker_start..]);
                return Cow::Owned(patched);
            }
            // Standalone markers carry no length payload.
            0x01 | 0xD0..=0xD8 => {}
            // DHT already present, EOI, or stuffed byte: leave untouched.
            0xC4 | 0x00 | 0xD9 => return Cow::Borrowed(bytes),
            _ => {
                if pos + 2 > bytes.len() {
                    return Cow::Borrowed(bytes);
                }
                let seg_len = usize::from(u16::from_be_bytes([bytes[pos], bytes[pos + 1]]));
                if seg_len < 2 || pos + seg_len > bytes.len() {
                    return Cow::Borrowed(bytes);
                }
                pos += seg_len;
            }
        }
    }
    Cow::Borrowed(bytes)
}

/// Decodes a compressed MJPEG frame into tightly packed `RGBA8` pixels.
pub(super) fn decode_mjpeg(
    bytes: &[u8],
    expected_width: u32,
    expected_height: u32,
) -> Result<Vec<u8>, CameraError> {
    let jpeg = inject_mjpeg_dht_if_missing(bytes);
    let image = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
        .map_err(|error| CameraError::CaptureFailed(format!("MJPEG frame decode: {error}")))?
        .into_rgba8();
    if image.width() != expected_width || image.height() != expected_height {
        return Err(CameraError::CaptureFailed(format!(
            "MJPEG frame decoded as {}x{}, expected {expected_width}x{expected_height}",
            image.width(),
            image.height()
        )));
    }
    Ok(image.into_raw())
}

/// One captured frame in the layout the camera delivered, timestamped on the
/// stream's hardware monotonic capture clock.
pub(super) struct RawFrame {
    pixels: CapturedPixels,
    color: VideoColorInfo,
    width: u32,
    height: u32,
    timestamp: Duration,
}

/// The pixel layouts the capture thread forwards.
pub(super) enum CapturedPixels {
    /// NV12 as the camera delivered it.
    Nv12(Vec<u8>),
    /// Packed YUYV 4:2:2 as the camera delivered it.
    Yuyv(Vec<u8>),
    /// RGBA decoded from a compressed MJPEG frame.
    Rgba(Vec<u8>),
}

impl RawFrame {
    fn upload(&self, uploader: &FrameUploader) -> Frame {
        let planes = match &self.pixels {
            CapturedPixels::Nv12(data) => CpuPlanes::Nv12 { data },
            CapturedPixels::Yuyv(data) => CpuPlanes::Yuyv { data },
            CapturedPixels::Rgba(data) => CpuPlanes::Rgb {
                format: wgpu::TextureFormat::Rgba8Unorm,
                data,
                stride: self.width * 4,
            },
        };
        uploader.upload(
            &planes,
            self.color,
            self.width,
            self.height,
            Orientation::Up,
            self.timestamp,
        )
    }

    /// The captured pixels as an analysis frame: NV12 passes through, YUYV
    /// is re-subsampled to 4:2:0, and decoded MJPEG RGBA is converted — all
    /// on the CPU, keeping the samples' matrix and range.
    fn analysis_frame(&self) -> Result<AnalysisFrame, CameraError> {
        let pixels = match &self.pixels {
            CapturedPixels::Nv12(data) => data.clone(),
            CapturedPixels::Yuyv(data) => recording::yuyv_to_nv12(data, self.width, self.height)
                .map_err(|error| {
                    CameraError::CaptureFailed(format!("YUYV to Y'CbCr 4:2:0 re-sampling: {error}"))
                })?,
            CapturedPixels::Rgba(data) => {
                let (range, matrix) =
                    crate::raw_video::yuv_encoding(self.color.matrix, self.color.range)
                        .ok_or_else(|| {
                            CameraError::CaptureFailed(format!(
                                "the camera's color description {:?} cannot encode Y'CbCr",
                                self.color
                            ))
                        })?;
                let mut image = yuv::YuvBiPlanarImageMut::alloc(
                    self.width,
                    self.height,
                    yuv::YuvChromaSubsampling::Yuv420,
                );
                yuv::rgba_to_yuv_nv12(
                    &mut image,
                    data,
                    self.width * 4,
                    range,
                    matrix,
                    yuv::YuvConversionMode::Balanced,
                )
                .map_err(|error| {
                    CameraError::CaptureFailed(format!("RGBA to Y'CbCr 4:2:0 conversion: {error}"))
                })?;
                let mut nv12 = Vec::with_capacity(nv12_len(self.width, self.height));
                nv12.extend_from_slice(image.y_plane.borrow());
                nv12.extend_from_slice(image.uv_plane.borrow());
                nv12
            }
        };
        Ok(AnalysisFrame::nv12(
            pixels,
            self.width,
            self.height,
            self.color,
            self.timestamp,
        ))
    }
}

/// The delivered format closest to the request: nearest resolution first,
/// then nearest frame rate, then the format least work to upload.
pub(super) fn choose_format(
    formats: &[CameraMode],
    resolution: Resolution,
    frame_rate: u32,
) -> Option<CameraMode> {
    formats
        .iter()
        .filter_map(|mode| {
            let preference = DELIVERED_FORMATS
                .iter()
                .position(|delivered| *delivered == mode.format)?;
            let resolution_distance =
                mode.width.abs_diff(resolution.width) + mode.height.abs_diff(resolution.height);
            let frame_rate_distance = mode.frame_rate.abs_diff(frame_rate);
            Some((
                (resolution_distance, frame_rate_distance, preference),
                *mode,
            ))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, mode)| mode)
}

/// What the capture thread delivers: a frame, or the error that ended the
/// capture, after which the subscription closes.
pub(super) type Captured = Result<Arc<RawFrame>, CameraError>;

/// One live frame subscription, owned by the capture thread.
struct Subscriber {
    sender: async_channel::Sender<Captured>,
    /// Frames displaced by `force_send` before the receiver could read them.
    dropped: Arc<AtomicU64>,
}

/// A capture-stream receiver plus the count of frames it missed because a
/// newer frame displaced the pending one before it was read.
pub(super) struct FrameSubscription {
    pub receiver: async_channel::Receiver<Captured>,
    pub dropped: Arc<AtomicU64>,
}

pub struct CameraInner {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    resolution: Resolution,
    source_color: VideoColorInfo,
    capabilities: CameraCapabilities,
    controls: CameraControls,
    /// Registrations travel to the capture thread over this unbounded
    /// channel; the subscriber vector itself is owned by that thread alone.
    subscriber_tx: async_channel::Sender<Subscriber>,
    /// Populated before the capture thread closes `registration_rx` when a
    /// capture error terminates the stream, so subscribers created after the
    /// failure still receive the error instead of an empty stream.
    terminal_error: Arc<OnceLock<CameraError>>,
    streaming: Arc<AtomicBool>,
    stop: platform::StopHandle,
    capture_thread: Option<JoinHandle<()>>,
    frame_rate: u32,
    /// Whether the camera was opened with an analysis output. The captured
    /// CPU pixels are already what an analysis frame carries, so no second
    /// stream is opened; the flag gates [`Camera::analysis_frames`].
    ///
    /// [`Camera::analysis_frames`]: crate::Camera::analysis_frames
    analysis_enabled: bool,
    recording: Option<RecordingSession>,
    /// Converts the frame a photo is taken from upright.
    photo_converter: FrameConverter,
}

/// Preview subscribers only ever need the newest frame.
const PREVIEW_QUEUE: usize = 1;
/// A recording may lag briefly on scheduler jitter before frames must drop.
const RECORDING_QUEUE: usize = 4;

fn build_desktop_capabilities(opened: &OpenedStream) -> Result<CameraCapabilities, CameraError> {
    let mut resolutions = Vec::with_capacity(opened.offered_resolutions.len() + 1);
    resolutions.push(opened.resolution);
    for &res in &opened.offered_resolutions {
        if !resolutions.contains(&res) {
            resolutions.push(res);
        }
    }

    let mut frame_rates = Vec::with_capacity(opened.offered_frame_rates.len() + 1);
    let active_fps = opened.frame_rate.max(1);
    frame_rates.push(active_fps);
    for &fps in &opened.offered_frame_rates {
        if fps > 0 && !frame_rates.contains(&fps) {
            frame_rates.push(fps);
        }
    }

    let capabilities = CameraCapabilities {
        resolutions,
        frame_rates,
        iso_range: None,
        exposure_duration_range: None,
        supports_exposure_compensation: false,
        supports_manual_focus: false,
        supports_manual_white_balance: false,
        zoom_range: None,
        dynamic_ranges: vec![DynamicRangeProfile::Sdr],
        supports_dolby_vision: false,
        stabilization_modes: vec![StabilizationMode::Off],
        has_flash: false,
        has_torch: false,
        supports_concurrent_multi_camera: false,
        max_concurrent_cameras: NonZeroU8::MIN,
        uses_system_photo_pipeline: false,
        uses_system_video_pipeline: false,
        supports_raw_photo: false,
        raw_photo_formats: Vec::new(),
        supports_raw_video: true,
        raw_video_formats: vec![RawVideoFormat::Rgba8Frames],
    };
    capabilities.validate()?;
    Ok(capabilities)
}

/// Deliver `frame` to every live subscriber. A lagging subscriber's pending
/// frame is displaced by the newer one rather than applying backpressure to
/// the capture thread; each displaced frame is counted on the subscription.
fn fan_out(subscribers: &mut Vec<Subscriber>, frame: &Captured) {
    subscribers.retain(|sub| !sub.sender.is_closed());
    for sub in subscribers.iter() {
        if let Ok(Some(_evicted)) = sub.sender.force_send(frame.clone()) {
            sub.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

type InitOutcome = Result<(OpenedStream, platform::StopHandle), CameraError>;

fn spawn_capture_thread(
    camera_id: String,
    config: CameraConfig,
    registration_rx: async_channel::Receiver<Subscriber>,
    terminal_error: Arc<OnceLock<CameraError>>,
    streaming: Arc<AtomicBool>,
    init_tx: async_channel::Sender<InitOutcome>,
) -> Result<JoinHandle<()>, CameraError> {
    std::thread::Builder::new()
        .name("waterkit-camera-capture".into())
        .spawn(move || {
            let (capture, opened, stop_handle) =
                match platform::CaptureDevice::open(&camera_id, &config) {
                    Ok(opened) => opened,
                    Err(error) => {
                        let _ = init_tx.try_send(Err(error));
                        return;
                    }
                };
            if init_tx.try_send(Ok((opened, stop_handle))).is_err() {
                return;
            }

            let clock = crate::clock::StreamClock::<Duration>::new();
            let mut subscribers: Vec<Subscriber> = Vec::new();
            let mut failure: Option<CameraError> = None;
            while streaming.load(Ordering::Acquire) {
                while let Ok(subscriber) = registration_rx.try_recv() {
                    subscribers.push(subscriber);
                }
                match capture.next_frame(&streaming) {
                    Ok(Some(sample)) => {
                        while let Ok(subscriber) = registration_rx.try_recv() {
                            subscribers.push(subscriber);
                        }
                        let timestamp = clock.timestamp(sample.capture_time);
                        let frame = RawFrame {
                            pixels: sample.pixels,
                            color: sample.color,
                            width: sample.width,
                            height: sample.height,
                            timestamp,
                        };
                        fan_out(&mut subscribers, &Ok(Arc::new(frame)));
                    }
                    Ok(None) => break,
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            if let Some(ref error) = failure {
                let _ = terminal_error.set(error.clone());
            }
            // Close the registration channel before draining it so no
            // `Subscriber` can stay stranded inside `subscriber_tx`'s queue
            // keeping its `Sender` alive after the capture thread exits.
            registration_rx.close();
            while let Ok(subscriber) = registration_rx.try_recv() {
                subscribers.push(subscriber);
            }
            if let Some(error) = failure {
                fan_out(&mut subscribers, &Err(error));
            }
        })
        .map_err(|error| {
            CameraError::StartFailed(format!("failed to spawn capture thread: {error}"))
        })
}

impl CameraInner {
    pub fn list() -> Result<Vec<CameraInfo>, CameraError> {
        platform::list()
    }

    pub async fn open(
        camera_id: &str,
        config: CameraConfig,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
    ) -> Result<Self, CameraError> {
        // Photos are converted upright on the GPU, so the device must be able
        // to run the converter before the camera opens.
        FrameConverter::check_device(&device)?;
        let photo_converter = FrameConverter::new(&device);
        let analysis_enabled = config.analysis.is_some();

        let streaming = Arc::new(AtomicBool::new(true));
        let terminal_error = Arc::new(OnceLock::new());
        let (subscriber_tx, subscriber_rx) = async_channel::unbounded();
        let (init_tx, init_rx) = async_channel::bounded(1);

        let capture_thread = spawn_capture_thread(
            camera_id.to_string(),
            config,
            subscriber_rx,
            Arc::clone(&terminal_error),
            Arc::clone(&streaming),
            init_tx,
        )?;

        let (opened, stop) = match init_rx.recv().await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => {
                let _ = capture_thread.join();
                return Err(error);
            }
            Err(_) => {
                let _ = capture_thread.join();
                return Err(CameraError::OpenFailed(
                    "capture thread exited before completing initialization".into(),
                ));
            }
        };

        let capabilities = match build_desktop_capabilities(&opened) {
            Ok(caps) => caps,
            Err(error) => {
                streaming.store(false, Ordering::SeqCst);
                stop.signal();
                let _ = capture_thread.join();
                return Err(error);
            }
        };

        Ok(Self {
            device,
            queue,
            resolution: opened.resolution,
            source_color: opened.source_color,
            capabilities,
            controls: CameraControls::default(),
            subscriber_tx,
            terminal_error,
            streaming,
            stop,
            capture_thread: Some(capture_thread),
            frame_rate: opened.frame_rate.max(1),
            analysis_enabled,
            recording: None,
            photo_converter,
        })
    }

    /// Subscribe a new receiver to the capture stream with `capacity`
    /// queued frames. Every subscriber sees every frame until it falls
    /// `capacity` behind; further frames then displace its oldest pending
    /// frame and are counted on the subscription's `dropped` tally.
    fn subscribe_frames(&self, capacity: usize) -> FrameSubscription {
        let (sender, receiver) = async_channel::bounded(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        // Unbounded, so registration never blocks. When the capture thread
        // has already exited with an error, deliver that error directly so
        // late subscribers see why capture ended.
        if let Err(async_channel::TrySendError::Closed(sub)) =
            self.subscriber_tx.try_send(Subscriber {
                sender,
                dropped: Arc::clone(&dropped),
            })
            && let Some(error) = self.terminal_error.get()
        {
            let _ = sub.sender.try_send(Err(error.clone()));
        }
        FrameSubscription { receiver, dropped }
    }

    pub const fn capabilities(&self) -> &CameraCapabilities {
        &self.capabilities
    }

    #[expect(
        clippy::unused_async,
        reason = "the desktop backend applies controls synchronously"
    )]
    pub async fn apply_controls(&mut self, controls: &CameraControls) -> Result<(), CameraError> {
        // Desktop cameras don't support professional controls
        if controls.exposure.is_some() {
            return Err(CameraError::ControlUnsupported("exposure".into()));
        }
        if controls.focus.is_some() {
            return Err(CameraError::ControlUnsupported("focus".into()));
        }
        if controls.white_balance.is_some() {
            return Err(CameraError::ControlUnsupported("white_balance".into()));
        }
        if controls.zoom.is_some() {
            return Err(CameraError::ControlUnsupported("zoom".into()));
        }
        if controls.flash.is_some() {
            return Err(CameraError::ControlUnsupported("flash".into()));
        }
        if controls.dynamic_range.is_some() {
            return Err(CameraError::ControlUnsupported("dynamic_range".into()));
        }
        if controls.stabilization.is_some() {
            return Err(CameraError::ControlUnsupported("stabilization".into()));
        }
        self.controls = controls.clone();
        Ok(())
    }

    pub const fn controls(&self) -> &CameraControls {
        &self.controls
    }

    pub const fn resolution(&self) -> Resolution {
        self.resolution
    }

    pub fn frames(&self) -> impl futures::Stream<Item = Result<Frame, CameraError>> + '_ {
        let uploader = FrameUploader::new(Arc::clone(&self.device), Arc::clone(&self.queue));
        let receiver = self.subscribe_frames(PREVIEW_QUEUE).receiver;

        futures::stream::unfold((uploader, receiver), |(uploader, receiver)| async move {
            let captured = receiver.recv().await.ok()?;
            let frame = captured.map(|raw| raw.upload(&uploader));
            Some((frame, (uploader, receiver)))
        })
    }

    /// The analysis stream reads the same captured CPU pixels, before
    /// upload, newest-wins like the preview's.
    pub fn analysis_frames(
        &self,
    ) -> impl futures::Stream<Item = Result<AnalysisFrame, CameraError>> + '_ {
        let receiver = self
            .analysis_enabled
            .then(|| self.subscribe_frames(PREVIEW_QUEUE).receiver);
        crate::analysis::stream(receiver, |captured| {
            captured.and_then(|raw| raw.analysis_frame())
        })
    }

    /// Takes the next stream frame as the photo, converted upright on the GPU.
    pub async fn capture_photo(&mut self) -> Result<Photo, CameraError> {
        let raw = self
            .subscribe_frames(PREVIEW_QUEUE)
            .receiver
            .recv()
            .await
            .map_err(|_| CameraError::CaptureFailed("no frame available".into()))??;

        let uploader = FrameUploader::new(Arc::clone(&self.device), Arc::clone(&self.queue));
        let frame = raw.upload(&uploader);
        let upright = FrameConverter::create_output(&self.device, &frame);
        let size = upright.size();
        // Photos are sampled linearized, like the mobile backends' photos; the
        // converter's storage output copies into an sRGB texture of the same
        // texels.
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("CameraPhoto"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("CameraPhoto"),
            });
        self.photo_converter
            .encode(&self.device, &mut encoder, &frame, &upright)?;
        encoder.copy_texture_to_texture(upright.as_image_copy(), texture.as_image_copy(), size);
        self.queue.submit([encoder.finish()]);

        Ok(Photo {
            texture,
            width: size.width,
            height: size.height,
        })
    }

    #[allow(
        clippy::unused_self,
        clippy::unused_async,
        reason = "RAW capture is async on supported platform backends; desktop reports the unsupported capability through the same API."
    )]
    pub async fn capture_raw_photo(&self) -> Result<RawPhoto, CameraError> {
        Err(CameraError::ControlUnsupported(
            "raw photo not supported on desktop".into(),
        ))
    }

    #[expect(
        clippy::unused_async,
        reason = "the desktop backend starts recording synchronously"
    )]
    pub async fn start_recording(&mut self, path: &Path) -> Result<(), CameraError> {
        if self.recording.is_some() {
            return Err(CameraError::AlreadyInUse);
        }
        let session = RecordingSession::compressed(
            path,
            self.subscribe_frames(RECORDING_QUEUE),
            self.resolution.width,
            self.resolution.height,
            self.frame_rate,
            self.source_color,
        )?;
        self.recording = Some(session);
        Ok(())
    }

    #[expect(
        clippy::unused_async,
        reason = "the desktop backend stops recording synchronously"
    )]
    pub async fn stop_recording(&mut self) -> Result<(), CameraError> {
        self.recording.take().map_or(Ok(()), RecordingSession::stop)
    }

    /// Ends the active recording inline; the desktop session stops
    /// synchronously, so `Drop` paths just run it.
    pub fn abandon_recording(&mut self) {
        if let Some(session) = self.recording.take() {
            let _ = session.stop();
        }
    }

    /// Same as [`Self::abandon_recording`]: the desktop backend keeps one
    /// recording slot for both modes.
    pub fn abandon_raw_recording(&mut self) {
        self.abandon_recording();
    }

    pub fn recording_duration(&self) -> Duration {
        self.recording
            .as_ref()
            .map_or(Duration::ZERO, RecordingSession::duration)
    }

    #[expect(
        clippy::unused_async,
        reason = "the desktop backend starts recording synchronously"
    )]
    pub async fn start_raw_recording(&mut self, path: &Path) -> Result<(), CameraError> {
        if self.recording.is_some() {
            return Err(CameraError::AlreadyInUse);
        }
        let session = RecordingSession::raw(
            path,
            self.subscribe_frames(RECORDING_QUEUE),
            self.resolution.width,
            self.resolution.height,
            self.frame_rate,
        )?;
        self.recording = Some(session);
        Ok(())
    }

    #[expect(
        clippy::unused_async,
        reason = "the desktop backend stops recording synchronously"
    )]
    pub async fn stop_raw_recording(&mut self) -> Result<(), CameraError> {
        self.recording.take().map_or(Ok(()), RecordingSession::stop)
    }

    pub fn raw_recording_duration(&self) -> Duration {
        self.recording
            .as_ref()
            .map_or(Duration::ZERO, RecordingSession::duration)
    }
}

impl Drop for CameraInner {
    fn drop(&mut self) {
        self.streaming.store(false, Ordering::SeqCst);
        self.stop.signal();
        if let Some(join) = self.capture_thread.take() {
            let _ = join.join();
        }
        if let Some(session) = self.recording.take() {
            let _ = session.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upload::FrameUploader;
    use std::io::Cursor;

    /// A lagging subscriber loses its pending frame to the newest one, and
    /// the loss is counted on the subscription rather than hidden.
    #[test]
    fn fan_out_counts_frames_displaced_for_a_lagging_subscriber() {
        let (sender, receiver) = async_channel::bounded(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let mut subscribers = vec![Subscriber {
            sender,
            dropped: Arc::clone(&dropped),
        }];
        let frame: Captured = Ok(Arc::new(RawFrame {
            pixels: CapturedPixels::Rgba(vec![0; 4]),
            color: JFIF_RGB_COLOR,
            width: 1,
            height: 1,
            timestamp: Duration::ZERO,
        }));
        fan_out(&mut subscribers, &frame);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        // The channel still holds the first frame, so the second displaces it.
        fan_out(&mut subscribers, &frame);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        let pending = receiver.try_recv().expect("the newest frame is pending");
        assert!(pending.is_ok(), "the pending item is a frame");
        fan_out(&mut subscribers, &frame);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        // A closed receiver is pruned from the list.
        drop(receiver);
        fan_out(&mut subscribers, &frame);
        assert!(subscribers.is_empty());
    }

    const fn offered(width: u32, height: u32, format: PixelFormat, frame_rate: u32) -> CameraMode {
        CameraMode {
            width,
            height,
            format,
            frame_rate,
        }
    }

    /// The closest resolution wins, then the closest frame rate, and only a
    /// tie between them falls to the format that needs the least work.
    #[test]
    fn format_choice_prefers_resolution_then_frame_rate_then_uncompressed() {
        let full_hd = Resolution::FULL_HD;
        let formats = [
            offered(1920, 1080, PixelFormat::Yuyv, 5),
            offered(1920, 1080, PixelFormat::Mjpeg, 30),
            offered(1280, 720, PixelFormat::Nv12, 30),
        ];
        assert_eq!(
            choose_format(&formats, full_hd, 30),
            Some(offered(1920, 1080, PixelFormat::Mjpeg, 30))
        );
        assert_eq!(
            choose_format(&formats, full_hd, 5),
            Some(offered(1920, 1080, PixelFormat::Yuyv, 5))
        );
        let tied = [
            offered(1280, 720, PixelFormat::Mjpeg, 30),
            offered(1280, 720, PixelFormat::Yuyv, 30),
            offered(1280, 720, PixelFormat::Nv12, 30),
        ];
        assert_eq!(
            choose_format(&tied, Resolution::HD, 30),
            Some(offered(1280, 720, PixelFormat::Nv12, 30))
        );
        assert_eq!(choose_format(&[], Resolution::HD, 30), None);
    }

    #[test]
    fn default_source_color_matches_the_negotiated_desktop_format() {
        assert_eq!(default_source_color(PixelFormat::Nv12), UVC_YCBCR_COLOR);
        assert_eq!(default_source_color(PixelFormat::Yuyv), UVC_YCBCR_COLOR);
        assert_eq!(default_source_color(PixelFormat::Mjpeg), JFIF_RGB_COLOR);
    }

    #[test]
    fn repack_nv12_and_yuyv_strip_row_padding() {
        // 4x2 NV12 with stride 6 (2 bytes padding per row).
        let mut padded_nv12 = [0u8; 6 * 3];
        padded_nv12[0..4].copy_from_slice(&[1, 2, 3, 4]);
        padded_nv12[6..10].copy_from_slice(&[5, 6, 7, 8]);
        padded_nv12[12..16].copy_from_slice(&[90, 240, 91, 241]);
        assert_eq!(
            repack_nv12(&padded_nv12, 4, 2, 6).expect("strided NV12 unpacks"),
            vec![1, 2, 3, 4, 5, 6, 7, 8, 90, 240, 91, 241]
        );
        assert!(repack_nv12(&padded_nv12[..10], 4, 2, 6).is_err());

        // 2x2 YUYV with stride 6 (2 bytes padding per row).
        let mut padded_yuyv = [0u8; 6 * 2];
        padded_yuyv[0..4].copy_from_slice(&[10, 128, 11, 128]);
        padded_yuyv[6..10].copy_from_slice(&[20, 128, 21, 128]);
        assert_eq!(
            repack_yuyv(&padded_yuyv, 2, 2, 6).expect("strided YUYV unpacks"),
            vec![10, 128, 11, 128, 20, 128, 21, 128]
        );
        assert!(repack_yuyv(&padded_yuyv[..4], 2, 2, 6).is_err());
    }

    /// Removes DHT (`0xFF 0xC4`) segments from a JFIF byte stream, simulating
    /// UVC MJPEG frames that rely on standard Annex K Huffman tables.
    fn strip_jpeg_dht(jpeg: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(jpeg.len());
        let mut i = 0;
        while i + 1 < jpeg.len() {
            if jpeg[i] == 0xFF && jpeg[i + 1] == 0xD8 {
                out.extend_from_slice(&jpeg[i..i + 2]);
                i += 2;
                continue;
            }
            if jpeg[i] == 0xFF && jpeg[i + 1] == 0xDA {
                // Start of Scan: copy the rest verbatim.
                out.extend_from_slice(&jpeg[i..]);
                break;
            }
            if jpeg[i] == 0xFF && jpeg[i + 1] != 0x00 && jpeg[i + 1] != 0xFF {
                let marker = jpeg[i + 1];
                let seg_len = usize::from(u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]));
                let end = i + 2 + seg_len;
                if marker != 0xC4 {
                    out.extend_from_slice(&jpeg[i..end]);
                }
                i = end;
            } else {
                out.push(jpeg[i]);
                i += 1;
            }
        }
        out
    }

    #[test]
    fn decode_mjpeg_decodes_standard_and_dht_omitted_uvc_frames() {
        let img = image::RgbImage::from_fn(8, 8, |x, y| {
            #[allow(clippy::cast_possible_truncation)]
            image::Rgb([(x * 32) as u8, (y * 32) as u8, 128])
        });
        let mut jpeg = Vec::new();
        img.write_to(&mut Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .expect("encode test JPEG");

        let decoded = decode_mjpeg(&jpeg, 8, 8).expect("standard JPEG decodes");
        assert_eq!(decoded.len(), 8 * 8 * 4);

        let mjpeg_without_dht = strip_jpeg_dht(&jpeg);
        assert!(mjpeg_without_dht.len() < jpeg.len(), "DHT must be stripped");
        let decoded_no_dht =
            decode_mjpeg(&mjpeg_without_dht, 8, 8).expect("UVC MJPEG without DHT decodes");
        assert_eq!(decoded_no_dht.len(), 8 * 8 * 4);

        assert!(decode_mjpeg(&jpeg, 16, 8).is_err());
    }

    #[test]
    fn upload_preserves_color_for_ycbcr_and_decoded_mjpeg_frames() {
        let (device, queue) = crate::test_support::gpu(wgpu::Features::empty());
        let uploader = FrameUploader::new(Arc::clone(&device), Arc::clone(&queue));
        let frames = [
            RawFrame {
                pixels: CapturedPixels::Nv12(vec![16, 16, 16, 16, 128, 128]),
                color: UVC_YCBCR_COLOR,
                width: 2,
                height: 2,
                timestamp: Duration::ZERO,
            },
            RawFrame {
                pixels: CapturedPixels::Yuyv(vec![16, 128, 16, 128, 16, 128, 16, 128]),
                color: UVC_YCBCR_COLOR,
                width: 2,
                height: 2,
                timestamp: Duration::ZERO,
            },
            RawFrame {
                pixels: CapturedPixels::Rgba(vec![0; 16]),
                color: JFIF_RGB_COLOR,
                width: 2,
                height: 2,
                timestamp: Duration::ZERO,
            },
        ];
        for (frame, expected) in
            frames
                .iter()
                .zip([UVC_YCBCR_COLOR, UVC_YCBCR_COLOR, JFIF_RGB_COLOR])
        {
            assert_eq!(frame.upload(&uploader).color(), expected);
        }
    }
}
