//! Linux camera capture backend using V4L2 (`<linux/videodev2.h>`).
//!
//! Enumerates `/dev/video*` capture nodes, negotiates NV12, YUYV, or MJPEG,
//! streams frames through kernel MMAP ring buffers, and reads hardware
//! `CLOCK_MONOTONIC` timestamps directly from `v4l2_buffer.timestamp`.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use waterkit_video_core::{
    ColorPrimaries, ColorRange, MatrixCoefficients, TransferFunction, VideoColorInfo,
};

use super::{
    CameraMode, CapturedPixels, CapturedSample, JFIF_RGB_COLOR, OpenedStream, PixelFormat,
    UVC_YCBCR_COLOR, choose_format, decode_mjpeg, repack_nv12, repack_yuyv,
};
use crate::{CameraConfig, CameraError, CameraInfo, Resolution};

#[cfg(not(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "loongarch64"
)))]
compile_error!(
    "V4L2 ioctl encoding assumes Linux asm-generic <ioctl.h> layout on this architecture"
);

#[allow(dead_code, non_camel_case_types)]
mod v4l2 {
    use std::ffi::{c_ulong, c_void};
    use std::mem::size_of;

    pub const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
        u32::from_le_bytes([a, b, c, d])
    }

    pub const PIX_FMT_NV12: u32 = fourcc(b'N', b'V', b'1', b'2');
    pub const PIX_FMT_YUYV: u32 = fourcc(b'Y', b'U', b'Y', b'V');
    pub const PIX_FMT_MJPEG: u32 = fourcc(b'M', b'J', b'P', b'G');

    pub const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
    pub const MEMORY_MMAP: u32 = 1;
    pub const FIELD_NONE: u32 = 1;

    pub const CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
    pub const CAP_STREAMING: u32 = 0x0400_0000;
    pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
    pub const CAP_TIMEPERFRAME: u32 = 0x0000_1000;

    pub const FRMSIZE_TYPE_DISCRETE: u32 = 1;
    pub const FRMSIZE_TYPE_CONTINUOUS: u32 = 2;
    pub const FRMSIZE_TYPE_STEPWISE: u32 = 3;

    pub const FRMIVAL_TYPE_DISCRETE: u32 = 1;
    pub const FRMIVAL_TYPE_CONTINUOUS: u32 = 2;
    pub const FRMIVAL_TYPE_STEPWISE: u32 = 3;

    pub const BUF_FLAG_ERROR: u32 = 0x0000_0040;
    pub const BUF_FLAG_TIMESTAMP_MASK: u32 = 0x0000_e000;
    pub const BUF_FLAG_TIMESTAMP_UNKNOWN: u32 = 0x0000_0000;
    pub const BUF_FLAG_TIMESTAMP_MONOTONIC: u32 = 0x0000_2000;
    pub const BUF_FLAG_TIMESTAMP_COPY: u32 = 0x0000_4000;

    pub const COLORSPACE_SMPTE170M: u32 = 1;
    pub const COLORSPACE_REC709: u32 = 3;
    pub const COLORSPACE_JPEG: u32 = 7;
    pub const COLORSPACE_SRGB: u32 = 8;
    pub const COLORSPACE_BT2020: u32 = 10;

    pub const YCBCR_ENC_DEFAULT: u32 = 0;
    pub const YCBCR_ENC_601: u32 = 1;
    pub const YCBCR_ENC_709: u32 = 2;
    pub const YCBCR_ENC_XV601: u32 = 3;
    pub const YCBCR_ENC_XV709: u32 = 4;
    pub const YCBCR_ENC_BT2020: u32 = 6;
    pub const YCBCR_ENC_BT2020_CONST_LUM: u32 = 7;

    pub const QUANTIZATION_DEFAULT: u32 = 0;
    pub const QUANTIZATION_FULL_RANGE: u32 = 1;
    pub const QUANTIZATION_LIM_RANGE: u32 = 2;

    pub const XFER_FUNC_709: u32 = 1;
    pub const XFER_FUNC_SRGB: u32 = 2;
    pub const XFER_FUNC_SMPTE2084: u32 = 6;

    const IOC_WRITE: u32 = 1;
    const IOC_READ: u32 = 2;

    #[allow(
        clippy::cast_lossless,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap
    )]
    const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::Ioctl {
        let raw = (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32);
        raw as libc::Ioctl
    }

    const fn ior<T>(ty: u8, nr: u8) -> libc::Ioctl {
        ioc(IOC_READ, ty, nr, size_of::<T>())
    }

    const fn iow<T>(ty: u8, nr: u8) -> libc::Ioctl {
        ioc(IOC_WRITE, ty, nr, size_of::<T>())
    }

    const fn iowr<T>(ty: u8, nr: u8) -> libc::Ioctl {
        ioc(IOC_READ | IOC_WRITE, ty, nr, size_of::<T>())
    }

    pub const VIDIOC_QUERYCAP: libc::Ioctl = ior::<Capability>(b'V', 0);
    pub const VIDIOC_ENUM_FMT: libc::Ioctl = iowr::<FmtDesc>(b'V', 2);
    pub const VIDIOC_S_FMT: libc::Ioctl = iowr::<Format>(b'V', 5);
    pub const VIDIOC_REQBUFS: libc::Ioctl = iowr::<RequestBuffers>(b'V', 8);
    pub const VIDIOC_QUERYBUF: libc::Ioctl = iowr::<Buffer>(b'V', 9);
    pub const VIDIOC_QBUF: libc::Ioctl = iowr::<Buffer>(b'V', 15);
    pub const VIDIOC_DQBUF: libc::Ioctl = iowr::<Buffer>(b'V', 17);
    pub const VIDIOC_STREAMON: libc::Ioctl = iow::<u32>(b'V', 18);
    pub const VIDIOC_STREAMOFF: libc::Ioctl = iow::<u32>(b'V', 19);
    pub const VIDIOC_G_PARM: libc::Ioctl = iowr::<StreamParm>(b'V', 21);
    pub const VIDIOC_S_PARM: libc::Ioctl = iowr::<StreamParm>(b'V', 22);
    pub const VIDIOC_ENUM_FRAMESIZES: libc::Ioctl = iowr::<FrmSizeEnum>(b'V', 74);
    pub const VIDIOC_ENUM_FRAMEINTERVALS: libc::Ioctl = iowr::<FrmIvalEnum>(b'V', 75);

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Capability {
        pub driver: [u8; 16],
        pub card: [u8; 32],
        pub bus_info: [u8; 32],
        pub version: u32,
        pub capabilities: u32,
        pub device_caps: u32,
        pub reserved: [u32; 3],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct FmtDesc {
        pub index: u32,
        pub type_: u32,
        pub flags: u32,
        pub description: [u8; 32],
        pub pixelformat: u32,
        pub mbus_code: u32,
        pub reserved: [u32; 3],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct FrmSizeDiscrete {
        pub width: u32,
        pub height: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct FrmSizeStepwise {
        pub min_width: u32,
        pub max_width: u32,
        pub step_width: u32,
        pub min_height: u32,
        pub max_height: u32,
        pub step_height: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union FrmSizeUnion {
        pub discrete: FrmSizeDiscrete,
        pub stepwise: FrmSizeStepwise,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct FrmSizeEnum {
        pub index: u32,
        pub pixel_format: u32,
        pub type_: u32,
        pub size: FrmSizeUnion,
        pub reserved: [u32; 2],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Fract {
        pub numerator: u32,
        pub denominator: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct FrmIvalStepwise {
        pub min: Fract,
        pub max: Fract,
        pub step: Fract,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union FrmIvalUnion {
        pub discrete: Fract,
        pub stepwise: FrmIvalStepwise,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct FrmIvalEnum {
        pub index: u32,
        pub pixel_format: u32,
        pub width: u32,
        pub height: u32,
        pub type_: u32,
        pub ival: FrmIvalUnion,
        pub reserved: [u32; 2],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PixFormat {
        pub width: u32,
        pub height: u32,
        pub pixelformat: u32,
        pub field: u32,
        pub bytesperline: u32,
        pub sizeimage: u32,
        pub colorspace: u32,
        pub priv_: u32,
        pub flags: u32,
        pub ycbcr_enc: u32,
        pub quantization: u32,
        pub xfer_func: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union FormatUnion {
        pub pix: PixFormat,
        pub raw_data: [u8; 200],
        // `v4l2_format::fmt` contains `v4l2_window` (which holds pointers),
        // giving the union pointer alignment on 64-bit targets.
        pub _align: *const c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Format {
        pub type_: u32,
        pub fmt: FormatUnion,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CaptureParm {
        pub capability: u32,
        pub capturemode: u32,
        pub timeperframe: Fract,
        pub extendedmode: u32,
        pub readbuffers: u32,
        pub reserved: [u32; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union StreamParmUnion {
        pub capture: CaptureParm,
        pub raw_data: [u8; 200],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct StreamParm {
        pub type_: u32,
        pub parm: StreamParmUnion,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct RequestBuffers {
        pub count: u32,
        pub type_: u32,
        pub memory: u32,
        pub capabilities: u32,
        pub flags: u8,
        pub reserved: [u8; 3],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Timecode {
        pub type_: u32,
        pub flags: u32,
        pub frames: u8,
        pub seconds: u8,
        pub minutes: u8,
        pub hours: u8,
        pub userbits: [u8; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union BufferMemory {
        pub offset: u32,
        pub userptr: c_ulong,
        pub planes: *mut c_void,
        pub fd: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Buffer {
        pub index: u32,
        pub type_: u32,
        pub bytesused: u32,
        pub flags: u32,
        pub field: u32,
        pub timestamp: libc::timeval,
        pub timecode: Timecode,
        pub sequence: u32,
        pub memory: u32,
        pub m: BufferMemory,
        pub length: u32,
        pub reserved2: u32,
        pub request_fd_or_reserved: u32,
    }
}

/// Number of kernel ring-buffer slots requested for MMAP streaming.
const RING_BUFFER_COUNT: u32 = 4;

fn ioctl_retry<T>(fd: &OwnedFd, request: libc::Ioctl, arg: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: `fd` is an open V4L2 device descriptor and `arg` points to
        // the ABI-matching `#[repr(C)]` struct expected by `request`.
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), request, ptr::from_mut(arg)) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn open_device_fd(path: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "device path contains NUL"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path; `O_CLOEXEC` prevents
    // descriptor leaks across `exec`.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by a successful `open` call.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn c_str_from_bytes(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

const fn pixel_format_from_fourcc(fourcc: u32) -> Option<PixelFormat> {
    match fourcc {
        v4l2::PIX_FMT_NV12 => Some(PixelFormat::Nv12),
        v4l2::PIX_FMT_YUYV => Some(PixelFormat::Yuyv),
        v4l2::PIX_FMT_MJPEG => Some(PixelFormat::Mjpeg),
        _ => None,
    }
}

const fn fourcc_from_pixel_format(format: PixelFormat) -> u32 {
    match format {
        PixelFormat::Nv12 => v4l2::PIX_FMT_NV12,
        PixelFormat::Yuyv => v4l2::PIX_FMT_YUYV,
        PixelFormat::Mjpeg => v4l2::PIX_FMT_MJPEG,
    }
}

fn query_capability(fd: &OwnedFd) -> io::Result<v4l2::Capability> {
    // SAFETY: `v4l2::Capability` is a plain-old-data C struct.
    let mut cap: v4l2::Capability = unsafe { std::mem::zeroed() };
    ioctl_retry(fd, v4l2::VIDIOC_QUERYCAP, &mut cap)?;
    Ok(cap)
}

const fn effective_caps(cap: &v4l2::Capability) -> u32 {
    if cap.capabilities & v4l2::CAP_DEVICE_CAPS != 0 {
        cap.device_caps
    } else {
        cap.capabilities
    }
}

const fn supports_streaming_capture(cap: &v4l2::Capability) -> bool {
    let required = v4l2::CAP_VIDEO_CAPTURE | v4l2::CAP_STREAMING;
    (effective_caps(cap) & required) == required
}

fn video_device_paths() -> Result<Vec<(u32, PathBuf)>, CameraError> {
    let entries = std::fs::read_dir("/dev")
        .map_err(|err| CameraError::EnumerationFailed(format!("failed to read /dev: {err}")))?;
    let mut nodes = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(suffix) = name.strip_prefix("video") else {
            continue;
        };
        if let Ok(index) = suffix.parse::<u32>() {
            nodes.push((index, entry.path()));
        }
    }
    nodes.sort_unstable_by_key(|(index, _)| *index);
    Ok(nodes)
}

pub fn list() -> Result<Vec<CameraInfo>, CameraError> {
    let nodes = video_device_paths()?;
    let mut cameras = Vec::new();
    for (_index, path) in nodes {
        let fd = match open_device_fd(&path) {
            Ok(fd) => fd,
            Err(err) => {
                tracing::debug!(path = %path.display(), %err, "skipping unreadable V4L2 node");
                continue;
            }
        };
        let cap = match query_capability(&fd) {
            Ok(cap) => cap,
            Err(err) => {
                tracing::debug!(path = %path.display(), %err, "VIDIOC_QUERYCAP failed");
                continue;
            }
        };
        if !supports_streaming_capture(&cap) {
            continue;
        }
        let id = path.to_string_lossy().into_owned();
        let card = c_str_from_bytes(&cap.card);
        let name = if card.is_empty() { id.clone() } else { card };
        let driver = c_str_from_bytes(&cap.driver);
        let bus = c_str_from_bytes(&cap.bus_info);
        let description = match (driver.is_empty(), bus.is_empty()) {
            (false, false) => Some(format!("{driver} ({bus})")),
            (false, true) => Some(driver),
            (true, false) => Some(bus),
            (true, true) => None,
        };
        cameras.push(CameraInfo {
            id,
            name,
            description,
            is_front_facing: false,
        });
    }
    Ok(cameras)
}

fn resolve_device_path(camera_id: &str) -> PathBuf {
    if camera_id.starts_with('/') {
        PathBuf::from(camera_id)
    } else if let Ok(index) = camera_id.parse::<u32>() {
        PathBuf::from(format!("/dev/video{index}"))
    } else {
        PathBuf::from(camera_id)
    }
}

#[allow(clippy::cast_lossless, clippy::cast_possible_truncation)]
const fn fps_from_interval(fract: v4l2::Fract) -> Option<u32> {
    if fract.numerator == 0 || fract.denominator == 0 {
        return None;
    }
    let num = fract.numerator as u64;
    let den = fract.denominator as u64;
    let rounded = (den + num / 2) / num;
    let clamped = if rounded == 0 {
        1
    } else if rounded > u32::MAX as u64 {
        u32::MAX as u64
    } else {
        rounded
    };
    Some(clamped as u32)
}

fn snap_to_step(value: u32, min: u32, max: u32, step: u32) -> u32 {
    let clamped = value.clamp(min, max);
    let step = step.max(1);
    let offset = clamped - min;
    let snapped = min.saturating_add((offset / step).saturating_mul(step));
    snapped.clamp(min, max)
}

fn candidate_resolutions_for_stepwise(
    stepwise: v4l2::FrmSizeStepwise,
    requested: Resolution,
) -> Vec<Resolution> {
    let presets = [
        requested,
        Resolution {
            width: 640,
            height: 480,
        },
        Resolution::HD,
        Resolution::FULL_HD,
        Resolution::UHD,
        Resolution {
            width: stepwise.min_width,
            height: stepwise.min_height,
        },
        Resolution {
            width: stepwise.max_width,
            height: stepwise.max_height,
        },
    ];
    let mut out = Vec::new();
    for preset in presets {
        let width = snap_to_step(
            preset.width,
            stepwise.min_width,
            stepwise.max_width,
            stepwise.step_width,
        );
        let height = snap_to_step(
            preset.height,
            stepwise.min_height,
            stepwise.max_height,
            stepwise.step_height,
        );
        let candidate = Resolution { width, height };
        if width > 0 && height > 0 && !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

fn candidate_fps_for_stepwise(stepwise: v4l2::FrmIvalStepwise, requested_fps: u32) -> Vec<u32> {
    // Shorter interval = higher frame rate.
    let max_fps = fps_from_interval(stepwise.min).unwrap_or(60);
    let min_fps = fps_from_interval(stepwise.max).unwrap_or(1);
    let (low, high) = if min_fps <= max_fps {
        (min_fps, max_fps)
    } else {
        (max_fps, min_fps)
    };
    let mut out = Vec::new();
    for fps in [requested_fps, 15, 24, 30, 60, low, high] {
        let clamped = fps.clamp(low, high);
        if clamped > 0 && !out.contains(&clamped) {
            out.push(clamped);
        }
    }
    out
}

fn enumerate_frame_rates(
    fd: &OwnedFd,
    fourcc: u32,
    width: u32,
    height: u32,
    requested_fps: u32,
) -> Vec<u32> {
    let mut rates = Vec::new();
    for index in 0.. {
        // SAFETY: `FrmIvalEnum` is a plain-old-data C struct.
        let mut ival: v4l2::FrmIvalEnum = unsafe { std::mem::zeroed() };
        ival.index = index;
        ival.pixel_format = fourcc;
        ival.width = width;
        ival.height = height;
        if ioctl_retry(fd, v4l2::VIDIOC_ENUM_FRAMEINTERVALS, &mut ival).is_err() {
            break;
        }
        match ival.type_ {
            v4l2::FRMIVAL_TYPE_DISCRETE => {
                // SAFETY: `type_ == FRMIVAL_TYPE_DISCRETE` selects the `discrete` field.
                let discrete = unsafe { ival.ival.discrete };
                if let Some(fps) = fps_from_interval(discrete)
                    && !rates.contains(&fps)
                {
                    rates.push(fps);
                }
            }
            v4l2::FRMIVAL_TYPE_CONTINUOUS | v4l2::FRMIVAL_TYPE_STEPWISE => {
                // SAFETY: continuous/stepwise both populate `stepwise`.
                let stepwise = unsafe { ival.ival.stepwise };
                for fps in candidate_fps_for_stepwise(stepwise, requested_fps) {
                    if !rates.contains(&fps) {
                        rates.push(fps);
                    }
                }
                break;
            }
            _ => break,
        }
    }
    if rates.is_empty() {
        rates.push(requested_fps.max(1));
    }
    rates
}

fn enumerate_modes(fd: &OwnedFd, config: &CameraConfig) -> Result<Vec<CameraMode>, CameraError> {
    let requested_fps = config.frame_rate.max(1);
    let mut modes = Vec::new();
    for fmt_index in 0.. {
        // SAFETY: `FmtDesc` is a plain-old-data C struct.
        let mut desc: v4l2::FmtDesc = unsafe { std::mem::zeroed() };
        desc.index = fmt_index;
        desc.type_ = v4l2::BUF_TYPE_VIDEO_CAPTURE;
        if let Err(err) = ioctl_retry(fd, v4l2::VIDIOC_ENUM_FMT, &mut desc) {
            if err.raw_os_error() == Some(libc::EINVAL) {
                break;
            }
            return Err(CameraError::OpenFailed(format!(
                "VIDIOC_ENUM_FMT failed: {err}"
            )));
        }
        let Some(format) = pixel_format_from_fourcc(desc.pixelformat) else {
            continue;
        };
        for size_index in 0.. {
            // SAFETY: `FrmSizeEnum` is a plain-old-data C struct.
            let mut size: v4l2::FrmSizeEnum = unsafe { std::mem::zeroed() };
            size.index = size_index;
            size.pixel_format = desc.pixelformat;
            if ioctl_retry(fd, v4l2::VIDIOC_ENUM_FRAMESIZES, &mut size).is_err() {
                break;
            }
            match size.type_ {
                v4l2::FRMSIZE_TYPE_DISCRETE => {
                    // SAFETY: `type_ == FRMSIZE_TYPE_DISCRETE` selects `discrete`.
                    let discrete = unsafe { size.size.discrete };
                    for frame_rate in enumerate_frame_rates(
                        fd,
                        desc.pixelformat,
                        discrete.width,
                        discrete.height,
                        requested_fps,
                    ) {
                        modes.push(CameraMode {
                            width: discrete.width,
                            height: discrete.height,
                            format,
                            frame_rate,
                        });
                    }
                }
                v4l2::FRMSIZE_TYPE_CONTINUOUS | v4l2::FRMSIZE_TYPE_STEPWISE => {
                    // SAFETY: continuous/stepwise both populate `stepwise`.
                    let stepwise = unsafe { size.size.stepwise };
                    for res in candidate_resolutions_for_stepwise(stepwise, config.resolution) {
                        for frame_rate in enumerate_frame_rates(
                            fd,
                            desc.pixelformat,
                            res.width,
                            res.height,
                            requested_fps,
                        ) {
                            modes.push(CameraMode {
                                width: res.width,
                                height: res.height,
                                format,
                                frame_rate,
                            });
                        }
                    }
                    break;
                }
                _ => break,
            }
        }
    }
    Ok(modes)
}

const fn v4l2_color_info(format: PixelFormat, pix: &v4l2::PixFormat) -> VideoColorInfo {
    if matches!(format, PixelFormat::Mjpeg) {
        return JFIF_RGB_COLOR;
    }
    let primaries = match pix.colorspace {
        v4l2::COLORSPACE_SMPTE170M => ColorPrimaries::Bt601,
        v4l2::COLORSPACE_BT2020 => ColorPrimaries::Bt2020,
        v4l2::COLORSPACE_REC709 | v4l2::COLORSPACE_SRGB | v4l2::COLORSPACE_JPEG => {
            ColorPrimaries::Bt709
        }
        _ => UVC_YCBCR_COLOR.primaries,
    };
    let matrix = match pix.ycbcr_enc {
        v4l2::YCBCR_ENC_601 | v4l2::YCBCR_ENC_XV601 => MatrixCoefficients::Bt601,
        v4l2::YCBCR_ENC_709 | v4l2::YCBCR_ENC_XV709 => MatrixCoefficients::Bt709,
        v4l2::YCBCR_ENC_BT2020 => MatrixCoefficients::Bt2020NonConstantLuminance,
        v4l2::YCBCR_ENC_BT2020_CONST_LUM => MatrixCoefficients::Bt2020ConstantLuminance,
        v4l2::YCBCR_ENC_DEFAULT => match pix.colorspace {
            v4l2::COLORSPACE_REC709 => MatrixCoefficients::Bt709,
            v4l2::COLORSPACE_BT2020 => MatrixCoefficients::Bt2020NonConstantLuminance,
            v4l2::COLORSPACE_SMPTE170M | v4l2::COLORSPACE_JPEG | v4l2::COLORSPACE_SRGB => {
                MatrixCoefficients::Bt601
            }
            _ => UVC_YCBCR_COLOR.matrix,
        },
        _ => UVC_YCBCR_COLOR.matrix,
    };
    let range = match pix.quantization {
        v4l2::QUANTIZATION_FULL_RANGE => ColorRange::Full,
        v4l2::QUANTIZATION_LIM_RANGE => ColorRange::Limited,
        v4l2::QUANTIZATION_DEFAULT => match pix.colorspace {
            v4l2::COLORSPACE_JPEG => ColorRange::Full,
            _ => UVC_YCBCR_COLOR.range,
        },
        _ => UVC_YCBCR_COLOR.range,
    };
    let transfer = match pix.xfer_func {
        v4l2::XFER_FUNC_SMPTE2084 => TransferFunction::Pq,
        v4l2::XFER_FUNC_709 | v4l2::XFER_FUNC_SRGB => TransferFunction::Sdr,
        _ => UVC_YCBCR_COLOR.transfer,
    };
    VideoColorInfo {
        matrix,
        primaries,
        transfer,
        range,
        content_light_level: None,
        dolby_vision: false,
    }
}

fn buffer_capture_time(buf: &v4l2::Buffer) -> Result<Duration, CameraError> {
    let ts_domain = buf.flags & v4l2::BUF_FLAG_TIMESTAMP_MASK;
    if !matches!(
        ts_domain,
        v4l2::BUF_FLAG_TIMESTAMP_MONOTONIC
            | v4l2::BUF_FLAG_TIMESTAMP_COPY
            | v4l2::BUF_FLAG_TIMESTAMP_UNKNOWN
    ) {
        return Err(CameraError::CaptureFailed(format!(
            "V4L2 buffer reported unrecognized timestamp domain (flags={:#x})",
            buf.flags
        )));
    }
    let capture_time = timeval_to_duration(buf.timestamp)?;
    if ts_domain != v4l2::BUF_FLAG_TIMESTAMP_MONOTONIC && capture_time.is_zero() {
        return Err(CameraError::CaptureFailed(format!(
            "V4L2 driver omitted buffer capture timestamp (flags={:#x})",
            buf.flags
        )));
    }
    Ok(capture_time)
}

fn timeval_to_duration(tv: libc::timeval) -> Result<Duration, CameraError> {
    let secs = u64::try_from(tv.tv_sec).map_err(|_| {
        CameraError::CaptureFailed(format!(
            "V4L2 buffer reported negative timestamp seconds ({})",
            tv.tv_sec
        ))
    })?;
    let usecs = u32::try_from(tv.tv_usec).map_err(|_| {
        CameraError::CaptureFailed(format!(
            "V4L2 buffer reported out-of-range timestamp microseconds ({})",
            tv.tv_usec
        ))
    })?;
    if usecs >= 1_000_000 {
        return Err(CameraError::CaptureFailed(format!(
            "V4L2 buffer reported non-normalized microseconds ({usecs})"
        )));
    }
    Ok(Duration::new(secs, usecs * 1_000))
}

struct MmapBuffer {
    ptr: NonNull<u8>,
    len: usize,
}

impl MmapBuffer {
    fn map(fd: &OwnedFd, length: u32, offset: u32) -> io::Result<Self> {
        let len = length as usize;
        #[allow(clippy::unnecessary_fallible_conversions)]
        let offset = libc::off_t::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "mmap offset overflow"))?;
        // SAFETY: `fd` is an open V4L2 device with MMAP buffers requested,
        // `offset` and `length` came from `VIDIOC_QUERYBUF`.
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                offset,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(mapped.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null pointer"))?;
        Ok(Self { ptr, len })
    }

    const fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` points to a valid `self.len`-byte MMAP mapping
        // owned by this `MmapBuffer` for its entire lifetime.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for MmapBuffer {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` come from a successful `mmap`.
        unsafe {
            let _ = libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

/// Wakes a V4L2 `poll` loop immediately on camera drop via an `eventfd`.
pub struct StopHandle {
    wake_fd: Arc<OwnedFd>,
}

impl StopHandle {
    pub fn signal(&self) {
        let one = 1u64.to_ne_bytes();
        // SAFETY: `wake_fd` is a valid non-blocking `eventfd` and `one` is an 8-byte value.
        unsafe {
            let _ = libc::write(self.wake_fd.as_raw_fd(), one.as_ptr().cast(), one.len());
        }
    }
}

/// Ensures a dequeued V4L2 buffer is re-queued if frame extraction returns early.
struct RequeueGuard<'a> {
    fd: &'a OwnedFd,
    index: u32,
    armed: bool,
}

impl<'a> RequeueGuard<'a> {
    const fn new(fd: &'a OwnedFd, index: u32) -> Self {
        Self {
            fd,
            index,
            armed: true,
        }
    }

    fn requeue_now(mut self) -> io::Result<()> {
        self.armed = false;
        queue_buffer(self.fd, self.index)
    }
}

impl Drop for RequeueGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = queue_buffer(self.fd, self.index);
        }
    }
}

fn queue_buffer(fd: &OwnedFd, index: u32) -> io::Result<()> {
    // SAFETY: `v4l2::Buffer` is a plain-old-data C struct.
    let mut buf: v4l2::Buffer = unsafe { std::mem::zeroed() };
    buf.index = index;
    buf.type_ = v4l2::BUF_TYPE_VIDEO_CAPTURE;
    buf.memory = v4l2::MEMORY_MMAP;
    ioctl_retry(fd, v4l2::VIDIOC_QBUF, &mut buf)
}

fn create_eventfd() -> io::Result<OwnedFd> {
    // SAFETY: `eventfd` returns a new file descriptor or `-1` on error.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just created by `eventfd`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub struct CaptureDevice {
    fd: OwnedFd,
    wake_fd: Arc<OwnedFd>,
    buffers: Vec<MmapBuffer>,
    format: PixelFormat,
    width: u32,
    height: u32,
    bytesperline: usize,
    color: VideoColorInfo,
    streaming: bool,
}

struct NegotiatedFormat {
    format: PixelFormat,
    width: u32,
    height: u32,
    bytesperline: usize,
    color: VideoColorInfo,
    frame_rate: u32,
}

fn negotiate_format(fd: &OwnedFd, chosen: CameraMode) -> Result<NegotiatedFormat, CameraError> {
    // SAFETY: `v4l2::Format` is a plain-old-data C struct.
    let mut fmt: v4l2::Format = unsafe { std::mem::zeroed() };
    fmt.type_ = v4l2::BUF_TYPE_VIDEO_CAPTURE;
    fmt.fmt.pix = v4l2::PixFormat {
        width: chosen.width,
        height: chosen.height,
        pixelformat: fourcc_from_pixel_format(chosen.format),
        field: v4l2::FIELD_NONE,
        bytesperline: 0,
        sizeimage: 0,
        colorspace: 0,
        priv_: 0,
        flags: 0,
        ycbcr_enc: 0,
        quantization: 0,
        xfer_func: 0,
    };
    ioctl_retry(fd, v4l2::VIDIOC_S_FMT, &mut fmt)
        .map_err(|err| CameraError::OpenFailed(format!("VIDIOC_S_FMT failed: {err}")))?;
    // SAFETY: `type_ == BUF_TYPE_VIDEO_CAPTURE` selects `fmt.pix`.
    let negotiated = unsafe { fmt.fmt.pix };
    let format = pixel_format_from_fourcc(negotiated.pixelformat).ok_or_else(|| {
        CameraError::OpenFailed(format!(
            "camera negotiated unsupported V4L2 fourcc {:#010x}",
            negotiated.pixelformat
        ))
    })?;
    if negotiated.width == 0 || negotiated.height == 0 {
        return Err(CameraError::OpenFailed(format!(
            "camera negotiated empty frame size {}x{}",
            negotiated.width, negotiated.height
        )));
    }
    let color = v4l2_color_info(format, &negotiated);
    let frame_rate = configure_frame_rate(fd, chosen.frame_rate.max(1));
    Ok(NegotiatedFormat {
        format,
        width: negotiated.width,
        height: negotiated.height,
        bytesperline: negotiated.bytesperline as usize,
        color,
        frame_rate,
    })
}

fn allocate_and_queue_mmap_buffers(fd: &OwnedFd) -> Result<Vec<MmapBuffer>, CameraError> {
    // SAFETY: `RequestBuffers` is a plain-old-data C struct.
    let mut req: v4l2::RequestBuffers = unsafe { std::mem::zeroed() };
    req.count = RING_BUFFER_COUNT;
    req.type_ = v4l2::BUF_TYPE_VIDEO_CAPTURE;
    req.memory = v4l2::MEMORY_MMAP;
    ioctl_retry(fd, v4l2::VIDIOC_REQBUFS, &mut req)
        .map_err(|err| CameraError::StartFailed(format!("VIDIOC_REQBUFS failed: {err}")))?;
    if req.count == 0 {
        return Err(CameraError::StartFailed(
            "V4L2 driver granted zero MMAP buffers".into(),
        ));
    }

    let mut buffers = Vec::with_capacity(req.count as usize);
    for index in 0..req.count {
        // SAFETY: `v4l2::Buffer` is a plain-old-data C struct.
        let mut qbuf: v4l2::Buffer = unsafe { std::mem::zeroed() };
        qbuf.index = index;
        qbuf.type_ = v4l2::BUF_TYPE_VIDEO_CAPTURE;
        qbuf.memory = v4l2::MEMORY_MMAP;
        ioctl_retry(fd, v4l2::VIDIOC_QUERYBUF, &mut qbuf).map_err(|err| {
            CameraError::StartFailed(format!("VIDIOC_QUERYBUF({index}) failed: {err}"))
        })?;
        // SAFETY: `memory == MEMORY_MMAP` populates `m.offset`.
        let offset = unsafe { qbuf.m.offset };
        let mapped = MmapBuffer::map(fd, qbuf.length, offset).map_err(|err| {
            CameraError::StartFailed(format!("mmap V4L2 buffer {index} failed: {err}"))
        })?;
        buffers.push(mapped);
        queue_buffer(fd, index).map_err(|err| {
            CameraError::StartFailed(format!("VIDIOC_QBUF({index}) failed: {err}"))
        })?;
    }
    Ok(buffers)
}

impl CaptureDevice {
    pub fn open(
        camera_id: &str,
        config: &CameraConfig,
    ) -> Result<(Self, OpenedStream, StopHandle), CameraError> {
        let path = resolve_device_path(camera_id);
        let fd = open_device_fd(&path).map_err(|err| match err.raw_os_error() {
            Some(libc::ENOENT | libc::ENODEV | libc::ENXIO) => {
                CameraError::NotFound(camera_id.to_string())
            }
            Some(libc::EACCES | libc::EPERM) => CameraError::PermissionDenied,
            Some(libc::EBUSY) => CameraError::AlreadyInUse,
            _ => CameraError::OpenFailed(format!("failed to open {}: {err}", path.display())),
        })?;

        let cap = query_capability(&fd)
            .map_err(|err| CameraError::OpenFailed(format!("VIDIOC_QUERYCAP failed: {err}")))?;
        if !supports_streaming_capture(&cap) {
            return Err(CameraError::OpenFailed(format!(
                "{} does not support V4L2 streaming video capture",
                path.display()
            )));
        }

        let offered = enumerate_modes(&fd, config)?;
        let chosen = choose_format(&offered, config.resolution, config.frame_rate.max(1))
            .ok_or_else(|| {
                CameraError::OpenFailed(format!(
                    "camera offers none of the formats the desktop backend runs ({:?}): {offered:?}",
                    super::DELIVERED_FORMATS
                ))
            })?;

        let mut offered_resolutions = Vec::new();
        let mut offered_frame_rates = Vec::new();
        for mode in &offered {
            let res = Resolution {
                width: mode.width,
                height: mode.height,
            };
            if !offered_resolutions.contains(&res) {
                offered_resolutions.push(res);
            }
            if !offered_frame_rates.contains(&mode.frame_rate) {
                offered_frame_rates.push(mode.frame_rate);
            }
        }

        let negotiated = negotiate_format(&fd, chosen)?;
        let buffers = allocate_and_queue_mmap_buffers(&fd)?;

        let wake_fd = Arc::new(
            create_eventfd()
                .map_err(|err| CameraError::StartFailed(format!("eventfd failed: {err}")))?,
        );
        let stop_handle = StopHandle {
            wake_fd: Arc::clone(&wake_fd),
        };

        let mut buf_type = v4l2::BUF_TYPE_VIDEO_CAPTURE;
        ioctl_retry(&fd, v4l2::VIDIOC_STREAMON, &mut buf_type)
            .map_err(|err| CameraError::StartFailed(format!("VIDIOC_STREAMON failed: {err}")))?;

        let opened = OpenedStream {
            resolution: Resolution {
                width: negotiated.width,
                height: negotiated.height,
            },
            frame_rate: negotiated.frame_rate,
            source_color: negotiated.color,
            offered_resolutions,
            offered_frame_rates,
        };
        let capture = Self {
            fd,
            wake_fd,
            buffers,
            format: negotiated.format,
            width: negotiated.width,
            height: negotiated.height,
            bytesperline: negotiated.bytesperline,
            color: negotiated.color,
            streaming: true,
        };
        Ok((capture, opened, stop_handle))
    }

    pub fn next_frame(
        &self,
        streaming: &AtomicBool,
    ) -> Result<Option<CapturedSample>, CameraError> {
        loop {
            if !streaming.load(Ordering::Acquire) {
                return Ok(None);
            }
            let mut fds = [
                libc::pollfd {
                    fd: self.fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wake_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` points to 2 valid `pollfd` entries.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(CameraError::CaptureFailed(format!(
                    "V4L2 poll failed: {err}"
                )));
            }
            if fds[1].revents != 0 || !streaming.load(Ordering::Acquire) {
                return Ok(None);
            }
            if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(CameraError::CaptureFailed(format!(
                    "V4L2 device disconnected or errored (revents={:#x})",
                    fds[0].revents
                )));
            }
            if fds[0].revents & libc::POLLIN == 0 {
                continue;
            }

            // SAFETY: `v4l2::Buffer` is a plain-old-data C struct.
            let mut buf: v4l2::Buffer = unsafe { std::mem::zeroed() };
            buf.type_ = v4l2::BUF_TYPE_VIDEO_CAPTURE;
            buf.memory = v4l2::MEMORY_MMAP;
            if let Err(err) = ioctl_retry(&self.fd, v4l2::VIDIOC_DQBUF, &mut buf) {
                if err.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                if !streaming.load(Ordering::Acquire) {
                    return Ok(None);
                }
                return Err(CameraError::CaptureFailed(format!(
                    "VIDIOC_DQBUF failed: {err}"
                )));
            }

            let guard = RequeueGuard::new(&self.fd, buf.index);
            if buf.flags & v4l2::BUF_FLAG_ERROR != 0 {
                tracing::warn!(index = buf.index, "V4L2 flagged a corrupt frame; dropping");
                guard.requeue_now().map_err(|err| {
                    CameraError::CaptureFailed(format!(
                        "VIDIOC_QBUF after error frame failed: {err}"
                    ))
                })?;
                continue;
            }

            let capture_time = buffer_capture_time(&buf)?;

            let Some(mapped) = self.buffers.get(buf.index as usize) else {
                return Err(CameraError::CaptureFailed(format!(
                    "V4L2 returned out-of-range buffer index {}",
                    buf.index
                )));
            };
            let bytesused = buf.bytesused as usize;
            let raw = mapped.as_slice().get(..bytesused).ok_or_else(|| {
                CameraError::CaptureFailed(format!(
                    "V4L2 bytesused ({bytesused}) exceeds buffer length ({})",
                    mapped.len
                ))
            })?;
            let pixels = self.extract_pixels(raw)?;

            guard
                .requeue_now()
                .map_err(|err| CameraError::CaptureFailed(format!("VIDIOC_QBUF failed: {err}")))?;

            return Ok(Some(CapturedSample {
                pixels,
                color: self.color,
                width: self.width,
                height: self.height,
                capture_time,
            }));
        }
    }

    fn extract_pixels(&self, raw: &[u8]) -> Result<CapturedPixels, CameraError> {
        match self.format {
            PixelFormat::Nv12 => {
                let stride = if self.bytesperline == 0 {
                    self.width as usize
                } else {
                    self.bytesperline
                };
                repack_nv12(raw, self.width, self.height, stride).map(CapturedPixels::Nv12)
            }
            PixelFormat::Yuyv => {
                let stride = if self.bytesperline == 0 {
                    self.width as usize * 2
                } else {
                    self.bytesperline
                };
                repack_yuyv(raw, self.width, self.height, stride).map(CapturedPixels::Yuyv)
            }
            PixelFormat::Mjpeg => {
                decode_mjpeg(raw, self.width, self.height).map(CapturedPixels::Rgba)
            }
        }
    }
}

impl Drop for CaptureDevice {
    fn drop(&mut self) {
        if self.streaming {
            let mut buf_type = v4l2::BUF_TYPE_VIDEO_CAPTURE;
            let _ = ioctl_retry(&self.fd, v4l2::VIDIOC_STREAMOFF, &mut buf_type);
            self.streaming = false;
        }
        // Unmap every buffer before releasing the kernel buffer queue.
        self.buffers.clear();
        // SAFETY: `RequestBuffers` is a plain-old-data C struct.
        let mut req: v4l2::RequestBuffers = unsafe { std::mem::zeroed() };
        req.count = 0;
        req.type_ = v4l2::BUF_TYPE_VIDEO_CAPTURE;
        req.memory = v4l2::MEMORY_MMAP;
        let _ = ioctl_retry(&self.fd, v4l2::VIDIOC_REQBUFS, &mut req);
    }
}

fn configure_frame_rate(fd: &OwnedFd, desired_fps: u32) -> u32 {
    // SAFETY: `StreamParm` is a plain-old-data C struct.
    let mut parm: v4l2::StreamParm = unsafe { std::mem::zeroed() };
    parm.type_ = v4l2::BUF_TYPE_VIDEO_CAPTURE;
    if ioctl_retry(fd, v4l2::VIDIOC_G_PARM, &mut parm).is_err() {
        return desired_fps;
    }
    // SAFETY: `type_ == BUF_TYPE_VIDEO_CAPTURE` selects `parm.capture`.
    let capability = unsafe { parm.parm.capture.capability };
    if capability & v4l2::CAP_TIMEPERFRAME == 0 {
        return desired_fps;
    }
    parm.parm.capture.timeperframe = v4l2::Fract {
        numerator: 1,
        denominator: desired_fps,
    };
    if ioctl_retry(fd, v4l2::VIDIOC_S_PARM, &mut parm).is_err() {
        return desired_fps;
    }
    // SAFETY: `type_ == BUF_TYPE_VIDEO_CAPTURE` selects `parm.capture`.
    let applied = unsafe { parm.parm.capture.timeperframe };
    fps_from_interval(applied).unwrap_or(desired_fps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn v4l2_struct_sizes_match_linux_uapi_abi() {
        assert_eq!(size_of::<v4l2::Capability>(), 104);
        assert_eq!(size_of::<v4l2::FmtDesc>(), 64);
        assert_eq!(size_of::<v4l2::FrmSizeEnum>(), 44);
        assert_eq!(size_of::<v4l2::FrmIvalEnum>(), 52);
        assert_eq!(size_of::<v4l2::PixFormat>(), 48);
        assert_eq!(size_of::<v4l2::StreamParm>(), 204);
        assert_eq!(size_of::<v4l2::RequestBuffers>(), 20);
        #[cfg(target_pointer_width = "64")]
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            assert_eq!(size_of::<v4l2::Format>(), 208);
            assert_eq!(offset_of!(v4l2::Format, fmt), 8);
            assert_eq!(size_of::<v4l2::Buffer>(), 88);
            assert_eq!(offset_of!(v4l2::Buffer, timestamp), 24);
            assert_eq!(offset_of!(v4l2::Buffer, m), 64);
            // Values verified against `<linux/videodev2.h>` on 64-bit Linux.
            assert_eq!(v4l2::VIDIOC_QUERYCAP as u32, 0x8068_5600);
            assert_eq!(v4l2::VIDIOC_ENUM_FMT as u32, 0xc040_5602);
            assert_eq!(v4l2::VIDIOC_S_FMT as u32, 0xc0d0_5605);
            assert_eq!(v4l2::VIDIOC_REQBUFS as u32, 0xc014_5608);
            assert_eq!(v4l2::VIDIOC_QUERYBUF as u32, 0xc058_5609);
            assert_eq!(v4l2::VIDIOC_QBUF as u32, 0xc058_560f);
            assert_eq!(v4l2::VIDIOC_DQBUF as u32, 0xc058_5611);
            assert_eq!(v4l2::VIDIOC_STREAMON as u32, 0x4004_5612);
            assert_eq!(v4l2::VIDIOC_STREAMOFF as u32, 0x4004_5613);
            assert_eq!(v4l2::VIDIOC_G_PARM as u32, 0xc0cc_5615);
            assert_eq!(v4l2::VIDIOC_S_PARM as u32, 0xc0cc_5616);
            assert_eq!(v4l2::VIDIOC_ENUM_FRAMESIZES as u32, 0xc02c_564a);
            assert_eq!(v4l2::VIDIOC_ENUM_FRAMEINTERVALS as u32, 0xc034_564b);
        }
    }

    #[test]
    fn timeval_converts_monotonic_timestamps_and_rejects_invalid_values() {
        let ok = timeval_to_duration(libc::timeval {
            tv_sec: 123,
            tv_usec: 456_789,
        })
        .expect("valid timeval");
        assert_eq!(ok, Duration::new(123, 456_789_000));

        assert!(
            timeval_to_duration(libc::timeval {
                tv_sec: -1,
                tv_usec: 0,
            })
            .is_err()
        );
        assert!(
            timeval_to_duration(libc::timeval {
                tv_sec: 0,
                tv_usec: 1_000_000,
            })
            .is_err()
        );
    }

    #[test]
    fn v4l2_color_info_maps_reported_fields_and_defaults_to_uvc() {
        // SAFETY: plain-old-data C struct.
        let default_pix: v4l2::PixFormat = unsafe { std::mem::zeroed() };
        assert_eq!(
            v4l2_color_info(PixelFormat::Nv12, &default_pix),
            UVC_YCBCR_COLOR
        );
        assert_eq!(
            v4l2_color_info(PixelFormat::Mjpeg, &default_pix),
            JFIF_RGB_COLOR
        );

        let rec709_full = v4l2::PixFormat {
            colorspace: v4l2::COLORSPACE_REC709,
            ycbcr_enc: v4l2::YCBCR_ENC_709,
            quantization: v4l2::QUANTIZATION_FULL_RANGE,
            xfer_func: v4l2::XFER_FUNC_709,
            ..default_pix
        };
        assert_eq!(
            v4l2_color_info(PixelFormat::Yuyv, &rec709_full),
            VideoColorInfo {
                matrix: MatrixCoefficients::Bt709,
                primaries: ColorPrimaries::Bt709,
                transfer: TransferFunction::Sdr,
                range: ColorRange::Full,
                content_light_level: None,
                dolby_vision: false,
            }
        );
    }

    #[test]
    fn stepwise_resolution_and_fps_candidates_snap_within_bounds() {
        let stepwise = v4l2::FrmSizeStepwise {
            min_width: 320,
            max_width: 1920,
            step_width: 16,
            min_height: 240,
            max_height: 1080,
            step_height: 16,
        };
        let candidates = candidate_resolutions_for_stepwise(
            stepwise,
            Resolution {
                width: 1285,
                height: 725,
            },
        );
        assert!(candidates.contains(&Resolution {
            width: 1280,
            height: 720,
        }));
        assert!(candidates.iter().all(|res| {
            res.width >= 320
                && res.width <= 1920
                && (res.width - 320).is_multiple_of(16)
                && res.height >= 240
                && res.height <= 1080
                && (res.height - 240).is_multiple_of(16)
        }));

        let ival = v4l2::FrmIvalStepwise {
            min: v4l2::Fract {
                numerator: 1,
                denominator: 60,
            },
            max: v4l2::Fract {
                numerator: 1,
                denominator: 10,
            },
            step: v4l2::Fract {
                numerator: 1,
                denominator: 60,
            },
        };
        let rates = candidate_fps_for_stepwise(ival, 30);
        assert!(rates.contains(&30));
        assert!(rates.iter().all(|&fps| (10..=60).contains(&fps)));
    }

    #[test]
    fn list_succeeds_even_without_cameras() {
        let devices = list().expect("V4L2 enumeration must succeed on Linux");
        for device in devices {
            assert!(device.id.starts_with("/dev/video"));
        }
    }

    #[test]
    #[ignore = "requires a live V4L2 stream at WATERKIT_V4L2_TEST_DEVICE"]
    fn live_v4l2_stream_delivers_monotonic_hardware_timestamps_and_reopens_cleanly() {
        use crate::{AnalysisConfig, Camera, FrameConverter, FramePlanes};
        use futures::StreamExt;

        let device_path = std::env::var("WATERKIT_V4L2_TEST_DEVICE")
            .expect("set WATERKIT_V4L2_TEST_DEVICE to a live V4L2 node");
        let expected_format = std::env::var("WATERKIT_V4L2_TEST_FORMAT").unwrap_or_default();

        let cameras = Camera::list().expect("Camera::list succeeds");
        assert!(
            cameras.iter().any(|c| c.id == device_path),
            "expected {device_path} in Camera::list(): {cameras:?}"
        );

        let (gpu_device, gpu_queue) = crate::test_support::gpu(wgpu::Features::empty());
        let config = CameraConfig {
            resolution: Resolution {
                width: 640,
                height: 480,
            },
            frame_rate: 30,
            analysis: Some(AnalysisConfig::default()),
        };

        let mut camera = pollster::block_on(Camera::open(
            &device_path,
            config.clone(),
            Arc::clone(&gpu_device),
            Arc::clone(&gpu_queue),
        ))
        .expect("Camera::open succeeds on live V4L2 device");

        let mut timestamps = Vec::new();
        {
            let stream = camera.frames();
            futures::pin_mut!(stream);
            let mut converter = FrameConverter::new(&gpu_device);
            for _ in 0..8 {
                let frame = pollster::block_on(stream.next())
                    .expect("stream stays open")
                    .expect("frame decodes and uploads");
                assert_eq!((frame.width(), frame.height()), (640, 480));
                match expected_format.as_str() {
                    "nv12" => assert!(matches!(frame.planes(), FramePlanes::YCbCr420 { .. })),
                    "yuyv" => assert!(matches!(frame.planes(), FramePlanes::YCbCr422 { .. })),
                    "mjpeg" => assert!(matches!(frame.planes(), FramePlanes::Rgb(_))),
                    _ => {}
                }
                let _upright = converter
                    .convert(&gpu_device, &gpu_queue, &frame)
                    .expect("GPU frame conversion succeeds");
                timestamps.push(frame.timestamp());
            }
        }
        assert_eq!(timestamps[0], Duration::ZERO);
        for window in timestamps.windows(2) {
            assert!(
                window[1] > window[0],
                "hardware capture timestamps must strictly advance: {timestamps:?}"
            );
        }

        // Verify analysis frame stream and still photo capture.
        let analysis = {
            let analysis_stream = camera.analysis_frames();
            futures::pin_mut!(analysis_stream);
            pollster::block_on(analysis_stream.next())
                .expect("analysis stream open")
                .expect("analysis frame produced")
        };
        assert_eq!((analysis.width(), analysis.height()), (640, 480));

        let photo = pollster::block_on(camera.capture_photo()).expect("capture_photo succeeds");
        assert_eq!((photo.width(), photo.height()), (640, 480));

        // Verify eventfd-based drop unblocks poll immediately and releases the device.
        let drop_start = std::time::Instant::now();
        drop(camera);
        assert!(
            drop_start.elapsed() < Duration::from_secs(1),
            "Camera drop took too long: {:?}",
            drop_start.elapsed()
        );

        let reopened = pollster::block_on(Camera::open(
            &device_path,
            config,
            Arc::clone(&gpu_device),
            Arc::clone(&gpu_queue),
        ))
        .expect("re-opening immediately after drop must not race with EBUSY");
        drop(reopened);
    }
}
