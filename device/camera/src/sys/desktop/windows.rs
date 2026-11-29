//! Windows camera capture backend using Media Foundation (`IMFSourceReader`).
//!
//! Enumerates video capture devices via `MFEnumDeviceSources`, negotiates
//! native NV12, YUY2 (`YUYV`), or MJPG media types with video processing
//! disabled, and reads monotonic hardware capture timestamps from
//! `IMFSample::GetSampleTime` (100-nanosecond ticks).

use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use waterkit_video_core::{
    ColorPrimaries, ColorRange, MatrixCoefficients, TransferFunction, VideoColorInfo,
};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMF2DBuffer2, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaSource,
    IMFMediaType, IMFSample, IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_NO_MORE_TYPES,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_VERSION, MF2DBuffer_LockFlags_Read,
    MFCreateAttributes, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources,
    MFNominalRange_0_255, MFNominalRange_16_235, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
    MFVideoPrimaries_BT709, MFVideoPrimaries_BT2020, MFVideoPrimaries_SMPTE170M,
    MFVideoTransFunc_709, MFVideoTransFunc_2084, MFVideoTransFunc_HLG, MFVideoTransferMatrix_BT601,
    MFVideoTransferMatrix_BT709, MFVideoTransferMatrix_BT2020_10,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{AgileReference, GUID, Interface, PWSTR};

use super::{
    CameraMode, CapturedPixels, CapturedSample, JFIF_RGB_COLOR, OpenedStream, PixelFormat,
    UVC_YCBCR_COLOR, choose_format, decode_mjpeg, repack_nv12, repack_yuyv,
};
use crate::{CameraConfig, CameraError, CameraInfo, Resolution};

/// Media Foundation subtype GUIDs follow `MFVideoFormat_Base`:
/// `{FOURCC-0000-0010-8000-00AA00389B71}` (see `<mfapi.h>` `DEFINE_MEDIATYPE_GUID`).
const fn mf_video_fourcc(fourcc: [u8; 4]) -> GUID {
    GUID::from_values(
        u32::from_le_bytes(fourcc),
        0x0000,
        0x0010,
        [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
    )
}

const MF_VIDEO_FORMAT_NV12: GUID = mf_video_fourcc(*b"NV12");
const MF_VIDEO_FORMAT_YUY2: GUID = mf_video_fourcc(*b"YUY2");
const MF_VIDEO_FORMAT_MJPG: GUID = mf_video_fourcc(*b"MJPG");

const fn pixel_format_from_subtype(subtype: GUID) -> Option<PixelFormat> {
    if subtype.data1 == MF_VIDEO_FORMAT_NV12.data1
        && subtype.data2 == MF_VIDEO_FORMAT_NV12.data2
        && subtype.data3 == MF_VIDEO_FORMAT_NV12.data3
        && subtype.data4[0] == MF_VIDEO_FORMAT_NV12.data4[0]
        && subtype.data4[1] == MF_VIDEO_FORMAT_NV12.data4[1]
        && subtype.data4[2] == MF_VIDEO_FORMAT_NV12.data4[2]
        && subtype.data4[3] == MF_VIDEO_FORMAT_NV12.data4[3]
        && subtype.data4[4] == MF_VIDEO_FORMAT_NV12.data4[4]
        && subtype.data4[5] == MF_VIDEO_FORMAT_NV12.data4[5]
        && subtype.data4[6] == MF_VIDEO_FORMAT_NV12.data4[6]
        && subtype.data4[7] == MF_VIDEO_FORMAT_NV12.data4[7]
    {
        Some(PixelFormat::Nv12)
    } else if subtype.data1 == MF_VIDEO_FORMAT_YUY2.data1
        && subtype.data2 == MF_VIDEO_FORMAT_YUY2.data2
        && subtype.data3 == MF_VIDEO_FORMAT_YUY2.data3
        && subtype.data4[0] == MF_VIDEO_FORMAT_YUY2.data4[0]
        && subtype.data4[1] == MF_VIDEO_FORMAT_YUY2.data4[1]
        && subtype.data4[2] == MF_VIDEO_FORMAT_YUY2.data4[2]
        && subtype.data4[3] == MF_VIDEO_FORMAT_YUY2.data4[3]
        && subtype.data4[4] == MF_VIDEO_FORMAT_YUY2.data4[4]
        && subtype.data4[5] == MF_VIDEO_FORMAT_YUY2.data4[5]
        && subtype.data4[6] == MF_VIDEO_FORMAT_YUY2.data4[6]
        && subtype.data4[7] == MF_VIDEO_FORMAT_YUY2.data4[7]
    {
        Some(PixelFormat::Yuyv)
    } else if subtype.data1 == MF_VIDEO_FORMAT_MJPG.data1
        && subtype.data2 == MF_VIDEO_FORMAT_MJPG.data2
        && subtype.data3 == MF_VIDEO_FORMAT_MJPG.data3
        && subtype.data4[0] == MF_VIDEO_FORMAT_MJPG.data4[0]
        && subtype.data4[1] == MF_VIDEO_FORMAT_MJPG.data4[1]
        && subtype.data4[2] == MF_VIDEO_FORMAT_MJPG.data4[2]
        && subtype.data4[3] == MF_VIDEO_FORMAT_MJPG.data4[3]
        && subtype.data4[4] == MF_VIDEO_FORMAT_MJPG.data4[4]
        && subtype.data4[5] == MF_VIDEO_FORMAT_MJPG.data4[5]
        && subtype.data4[6] == MF_VIDEO_FORMAT_MJPG.data4[6]
        && subtype.data4[7] == MF_VIDEO_FORMAT_MJPG.data4[7]
    {
        Some(PixelFormat::Mjpeg)
    } else {
        None
    }
}

/// RAII guard for COM + Media Foundation initialization on the current thread.
struct MfSession {
    uninit_com: bool,
}

impl MfSession {
    fn new(map_err: impl FnOnce(String) -> CameraError) -> Result<Self, CameraError> {
        // SAFETY: `CoInitializeEx` initializes COM for the calling thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let uninit_com = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            // The caller already initialized COM in another apartment (e.g. STA
            // on a GUI thread). Media Foundation works there, and we must not
            // balance a COM init we did not own.
            false
        } else {
            return Err(map_err(format!("CoInitializeEx failed: {hr:?}")));
        };
        // SAFETY: `MFStartup` is reference-counted per process and paired with
        // `MFShutdown` in `Drop`.
        if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            if uninit_com {
                // SAFETY: balances the `CoInitializeEx` that succeeded above.
                unsafe { CoUninitialize() };
            }
            return Err(map_err(format!("MFStartup failed: {err}")));
        }
        Ok(Self { uninit_com })
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        // SAFETY: balances `MFStartup` and, when owned, `CoInitializeEx`.
        unsafe {
            if let Err(err) = MFShutdown() {
                tracing::error!(%err, "MFShutdown failed");
            }
            if self.uninit_com {
                CoUninitialize();
            }
        }
    }
}

struct CoTaskMemGuard(*mut std::ffi::c_void);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: pointer was allocated by COM (`CoTaskMemAlloc`).
            unsafe { CoTaskMemFree(Some(self.0)) };
        }
    }
}

fn read_allocated_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut raw = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: `GetAllocatedString` writes a `CoTaskMem`-allocated UTF-16 buffer.
    unsafe { attrs.GetAllocatedString(key, &raw mut raw, &raw mut len) }.ok()?;
    let _guard = CoTaskMemGuard(raw.0.cast());
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` points to `len` valid UTF-16 code units.
    let slice = unsafe { std::slice::from_raw_parts(raw.0, len as usize) };
    Some(String::from_utf16_lossy(slice))
}

fn enum_video_activates(
    map_err: impl Fn(String) -> CameraError,
) -> Result<Vec<IMFActivate>, CameraError> {
    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: `MFCreateAttributes` writes a newly created `IMFAttributes`.
    unsafe { MFCreateAttributes(&raw mut attrs, 1) }
        .map_err(|err| map_err(format!("MFCreateAttributes failed: {err}")))?;
    let attrs = attrs.ok_or_else(|| map_err("MFCreateAttributes returned null".into()))?;
    // SAFETY: setting the documented video capture source-type GUID attribute.
    unsafe {
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
    }
    .map_err(|err| map_err(format!("SetGUID(SOURCE_TYPE) failed: {err}")))?;

    let mut raw_ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: `MFEnumDeviceSources` allocates an array of `count` `IMFActivate` pointers.
    unsafe { MFEnumDeviceSources(&attrs, &raw mut raw_ptr, &raw mut count) }
        .map_err(|err| map_err(format!("MFEnumDeviceSources failed: {err}")))?;
    let _array_guard = CoTaskMemGuard(raw_ptr.cast());
    if raw_ptr.is_null() || count == 0 {
        return Ok(Vec::new());
    }
    let mut activates = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        // SAFETY: `MFEnumDeviceSources` initialized `count` entries; moving each
        // `Option<IMFActivate>` transfers its COM reference count into `activates`.
        if let Some(activate) = unsafe { ptr::read(raw_ptr.add(index)) } {
            activates.push(activate);
        }
    }
    Ok(activates)
}

pub fn list() -> Result<Vec<CameraInfo>, CameraError> {
    let _session = MfSession::new(CameraError::EnumerationFailed)?;
    let activates = enum_video_activates(CameraError::EnumerationFailed)?;
    let mut cameras = Vec::with_capacity(activates.len());
    for (index, activate) in activates.iter().enumerate() {
        let attrs: IMFAttributes = activate.cast().map_err(|err| {
            CameraError::EnumerationFailed(format!("IMFActivate -> IMFAttributes cast: {err}"))
        })?;
        let id = read_allocated_string(
            &attrs,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
        )
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| index.to_string());
        let name = read_allocated_string(&attrs, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Camera {index}"));
        cameras.push(CameraInfo {
            id,
            name,
            description: Some("Media Foundation".to_string()),
            is_front_facing: false,
        });
    }
    Ok(cameras)
}

const fn unpack_u64(value: u64) -> (u32, u32) {
    #[allow(clippy::cast_possible_truncation)]
    ((value >> 32) as u32, value as u32)
}

#[allow(clippy::cast_lossless, clippy::cast_possible_truncation)]
const fn fps_from_ratio(numerator: u32, denominator: u32) -> Option<u32> {
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let num = numerator as u64;
    let den = denominator as u64;
    let rounded = (num + den / 2) / den;
    let clamped = if rounded == 0 {
        1
    } else if rounded > u32::MAX as u64 {
        u32::MAX as u64
    } else {
        rounded
    };
    Some(clamped as u32)
}

pub(super) fn hns_to_duration(hns: i64) -> Result<Duration, CameraError> {
    let ticks = u64::try_from(hns).map_err(|_| {
        CameraError::CaptureFailed(format!(
            "Media Foundation delivered a negative sample timestamp ({hns} 100ns ticks)"
        ))
    })?;
    let secs = ticks / 10_000_000;
    #[allow(clippy::cast_possible_truncation)]
    let nanos = ((ticks % 10_000_000) * 100) as u32;
    Ok(Duration::new(secs, nanos))
}

fn mf_color_info(format: PixelFormat, media_type: &IMFMediaType) -> VideoColorInfo {
    if matches!(format, PixelFormat::Mjpeg) {
        return JFIF_RGB_COLOR;
    }
    // SAFETY: `GetUINT32` reads optional video color metadata attributes.
    let matrix = unsafe { media_type.GetUINT32(&MF_MT_YUV_MATRIX) }
        .ok()
        .and_then(|v| {
            #[allow(clippy::cast_possible_wrap)]
            match v as i32 {
                x if x == MFVideoTransferMatrix_BT601.0 => Some(MatrixCoefficients::Bt601),
                x if x == MFVideoTransferMatrix_BT709.0 => Some(MatrixCoefficients::Bt709),
                x if x == MFVideoTransferMatrix_BT2020_10.0 => {
                    Some(MatrixCoefficients::Bt2020NonConstantLuminance)
                }
                _ => None,
            }
        });
    let primaries = unsafe { media_type.GetUINT32(&MF_MT_VIDEO_PRIMARIES) }
        .ok()
        .and_then(|v| {
            #[allow(clippy::cast_possible_wrap)]
            match v as i32 {
                x if x == MFVideoPrimaries_SMPTE170M.0 => Some(ColorPrimaries::Bt601),
                x if x == MFVideoPrimaries_BT709.0 => Some(ColorPrimaries::Bt709),
                x if x == MFVideoPrimaries_BT2020.0 => Some(ColorPrimaries::Bt2020),
                _ => None,
            }
        });
    let transfer = unsafe { media_type.GetUINT32(&MF_MT_TRANSFER_FUNCTION) }
        .ok()
        .and_then(|v| {
            #[allow(clippy::cast_possible_wrap)]
            match v as i32 {
                x if x == MFVideoTransFunc_709.0 => Some(TransferFunction::Sdr),
                x if x == MFVideoTransFunc_2084.0 => Some(TransferFunction::Pq),
                x if x == MFVideoTransFunc_HLG.0 => Some(TransferFunction::Hlg),
                _ => None,
            }
        });
    let range = unsafe { media_type.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) }
        .ok()
        .and_then(|v| {
            #[allow(clippy::cast_possible_wrap)]
            match v as i32 {
                x if x == MFNominalRange_0_255.0 => Some(ColorRange::Full),
                x if x == MFNominalRange_16_235.0 => Some(ColorRange::Limited),
                _ => None,
            }
        });
    VideoColorInfo {
        matrix: matrix.unwrap_or(UVC_YCBCR_COLOR.matrix),
        primaries: primaries.unwrap_or(UVC_YCBCR_COLOR.primaries),
        transfer: transfer.unwrap_or(UVC_YCBCR_COLOR.transfer),
        range: range.unwrap_or(UVC_YCBCR_COLOR.range),
        content_light_level: None,
        dolby_vision: false,
    }
}

/// Calls `IMFMediaSource::Shutdown` across threads to abort a pending
/// `ReadSample` immediately when `Camera` drops.
pub struct StopHandle {
    source: AgileReference<IMFMediaSource>,
}

impl StopHandle {
    pub fn signal(&self) {
        if let Ok(source) = self.source.resolve() {
            // SAFETY: `Shutdown` is safe to invoke on an active `IMFMediaSource`
            // to terminate streaming and release the camera hardware.
            let _ = unsafe { source.Shutdown() };
        }
    }
}

struct MediaSourceGuard(Option<IMFMediaSource>);

impl MediaSourceGuard {
    const fn new(source: IMFMediaSource) -> Self {
        Self(Some(source))
    }

    fn take(mut self) -> IMFMediaSource {
        self.0.take().expect("MediaSourceGuard already taken")
    }
}

impl Drop for MediaSourceGuard {
    fn drop(&mut self) {
        if let Some(source) = self.0.take() {
            // SAFETY: releases the capture source on an early error during `open`.
            let _ = unsafe { source.Shutdown() };
        }
    }
}

struct MediaBufferLock<'a> {
    buffer: &'a IMFMediaBuffer,
    ptr: *mut u8,
    len: usize,
}

impl<'a> MediaBufferLock<'a> {
    fn lock(buffer: &'a IMFMediaBuffer) -> Result<Self, CameraError> {
        let mut ptr = ptr::null_mut();
        let mut len = 0u32;
        // SAFETY: `Lock` returns a pointer valid until `Unlock` runs in `Drop`.
        unsafe { buffer.Lock(&raw mut ptr, None, Some(&raw mut len)) }
            .map_err(|err| CameraError::CaptureFailed(format!("IMFMediaBuffer::Lock: {err}")))?;
        Ok(Self {
            buffer,
            ptr,
            len: len as usize,
        })
    }

    const fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: `self.ptr` is locked for `self.len` readable bytes.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

impl Drop for MediaBufferLock<'_> {
    fn drop(&mut self) {
        // SAFETY: pairs with `IMFMediaBuffer::Lock`.
        let _ = unsafe { self.buffer.Unlock() };
    }
}

struct Buffer2DLock<'a> {
    buffer: &'a IMF2DBuffer,
    scanline0: *mut u8,
    pitch: i32,
}

impl<'a> Buffer2DLock<'a> {
    fn lock(buffer: &'a IMF2DBuffer) -> Result<Self, CameraError> {
        let mut scanline0 = ptr::null_mut();
        let mut pitch = 0i32;
        // SAFETY: `Lock2D` locks the surface until `Unlock2D` runs in `Drop`.
        unsafe { buffer.Lock2D(&raw mut scanline0, &raw mut pitch) }
            .map_err(|err| CameraError::CaptureFailed(format!("IMF2DBuffer::Lock2D: {err}")))?;
        Ok(Self {
            buffer,
            scanline0,
            pitch,
        })
    }
}

impl Drop for Buffer2DLock<'_> {
    fn drop(&mut self) {
        // SAFETY: pairs with `IMF2DBuffer::Lock2D`.
        let _ = unsafe { self.buffer.Unlock2D() };
    }
}

struct Buffer2D2Lock<'a> {
    buffer: &'a IMF2DBuffer2,
    scanline0: *mut u8,
    pitch: i32,
    buffer_len: usize,
}

impl<'a> Buffer2D2Lock<'a> {
    fn lock_read(buffer: &'a IMF2DBuffer2) -> Result<Self, CameraError> {
        let mut scanline0 = ptr::null_mut();
        let mut pitch = 0i32;
        let mut start = ptr::null_mut();
        let mut len = 0u32;
        // SAFETY: `Lock2DSize` locks the surface for reading until `Unlock2D` runs.
        unsafe {
            buffer.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &raw mut scanline0,
                &raw mut pitch,
                &raw mut start,
                &raw mut len,
            )
        }
        .map_err(|err| CameraError::CaptureFailed(format!("IMF2DBuffer2::Lock2DSize: {err}")))?;
        Ok(Self {
            buffer,
            scanline0,
            pitch,
            buffer_len: len as usize,
        })
    }
}

impl Drop for Buffer2D2Lock<'_> {
    fn drop(&mut self) {
        // SAFETY: pairs with `IMF2DBuffer2::Lock2DSize`.
        let _ = unsafe { self.buffer.Unlock2D() };
    }
}

/// Copies a 2D surface whose row step `pitch` may be positive (top-down) or
/// negative (bottom-up) into a tightly packed NV12 buffer.
///
/// # Safety
///
/// `scanline0` must remain readable across all `height` luma rows and
/// `height.div_ceil(2)` chroma rows stepped by `pitch`.
unsafe fn copy_2d_nv12(
    scanline0: *const u8,
    pitch: i32,
    width: u32,
    height: u32,
    available_bytes: Option<usize>,
) -> Result<Vec<u8>, CameraError> {
    let abs_pitch = usize::try_from(pitch.unsigned_abs())
        .map_err(|_| CameraError::CaptureFailed(format!("invalid 2D buffer pitch ({pitch})")))?;
    let y_row = width as usize;
    let uv_row = width.div_ceil(2) as usize * 2;
    let uv_rows = height.div_ceil(2) as usize;
    if abs_pitch < y_row || abs_pitch < uv_row {
        return Err(CameraError::CaptureFailed(format!(
            "NV12 2D buffer pitch {abs_pitch} is narrower than {width}x{height}"
        )));
    }
    let total_rows = height as usize + uv_rows;
    let min_bytes = abs_pitch.saturating_mul(total_rows);
    if let Some(avail) = available_bytes
        && avail < min_bytes
    {
        return Err(CameraError::CaptureFailed(format!(
            "NV12 2D buffer holds {avail} bytes, needs at least {min_bytes}"
        )));
    }
    if pitch > 0 && abs_pitch == y_row && abs_pitch == uv_row {
        // SAFETY: contiguous top-down tightly packed NV12 layout.
        let slice = unsafe {
            std::slice::from_raw_parts(scanline0, crate::upload::nv12_len(width, height))
        };
        return Ok(slice.to_vec());
    }
    let mut out = Vec::with_capacity(crate::upload::nv12_len(width, height));
    let pitch_isize = pitch as isize;
    for row in 0..height as usize {
        #[allow(clippy::cast_possible_wrap)]
        let offset = (row as isize) * pitch_isize;
        // SAFETY: caller guarantees row `row` at `offset` has at least `y_row` readable bytes.
        let src = unsafe { std::slice::from_raw_parts(scanline0.offset(offset), y_row) };
        out.extend_from_slice(src);
    }
    for row in 0..uv_rows {
        #[allow(clippy::cast_possible_wrap)]
        let offset = ((height as usize + row) as isize) * pitch_isize;
        // SAFETY: caller guarantees UV row `row` at `offset` has at least `uv_row` readable bytes.
        let src = unsafe { std::slice::from_raw_parts(scanline0.offset(offset), uv_row) };
        out.extend_from_slice(src);
    }
    Ok(out)
}

/// Copies a 2D YUYV (`YUY2`) surface into tightly packed rows.
///
/// # Safety
///
/// `scanline0` must remain readable across all `height` rows stepped by `pitch`.
unsafe fn copy_2d_yuyv(
    scanline0: *const u8,
    pitch: i32,
    width: u32,
    height: u32,
    available_bytes: Option<usize>,
) -> Result<Vec<u8>, CameraError> {
    let abs_pitch = usize::try_from(pitch.unsigned_abs())
        .map_err(|_| CameraError::CaptureFailed(format!("invalid 2D buffer pitch ({pitch})")))?;
    let row_bytes = width as usize * 2;
    if abs_pitch < row_bytes {
        return Err(CameraError::CaptureFailed(format!(
            "YUYV 2D buffer pitch {abs_pitch} is narrower than {row_bytes} bytes"
        )));
    }
    let min_bytes = abs_pitch.saturating_mul(height as usize);
    if let Some(avail) = available_bytes
        && avail < min_bytes
    {
        return Err(CameraError::CaptureFailed(format!(
            "YUYV 2D buffer holds {avail} bytes, needs at least {min_bytes}"
        )));
    }
    if pitch > 0 && abs_pitch == row_bytes {
        // SAFETY: contiguous top-down tightly packed YUYV layout.
        let slice = unsafe { std::slice::from_raw_parts(scanline0, row_bytes * height as usize) };
        return Ok(slice.to_vec());
    }
    let mut out = Vec::with_capacity(row_bytes * height as usize);
    let pitch_isize = pitch as isize;
    for row in 0..height as usize {
        #[allow(clippy::cast_possible_wrap)]
        let offset = (row as isize) * pitch_isize;
        // SAFETY: caller guarantees row `row` at `offset` has at least `row_bytes` readable bytes.
        let src = unsafe { std::slice::from_raw_parts(scanline0.offset(offset), row_bytes) };
        out.extend_from_slice(src);
    }
    Ok(out)
}

fn extract_sample_pixels(
    sample: &IMFSample,
    format: PixelFormat,
    width: u32,
    height: u32,
    default_stride: Option<i32>,
) -> Result<CapturedPixels, CameraError> {
    // SAFETY: `ConvertToContiguousBuffer` returns a single `IMFMediaBuffer` view.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|err| {
        CameraError::CaptureFailed(format!("IMFSample::ConvertToContiguousBuffer: {err}"))
    })?;

    if matches!(format, PixelFormat::Mjpeg) {
        let locked = MediaBufferLock::lock(&buffer)?;
        return decode_mjpeg(locked.as_slice(), width, height).map(CapturedPixels::Rgba);
    }

    if let Ok(buf2d2) = buffer.cast::<IMF2DBuffer2>() {
        let locked = Buffer2D2Lock::lock_read(&buf2d2)?;
        return match format {
            // SAFETY: `locked` holds the read lock on the 2D buffer for `buffer_len` bytes.
            PixelFormat::Nv12 => unsafe {
                copy_2d_nv12(
                    locked.scanline0,
                    locked.pitch,
                    width,
                    height,
                    Some(locked.buffer_len),
                )
            }
            .map(CapturedPixels::Nv12),
            // SAFETY: `locked` holds the read lock on the 2D buffer for `buffer_len` bytes.
            PixelFormat::Yuyv => unsafe {
                copy_2d_yuyv(
                    locked.scanline0,
                    locked.pitch,
                    width,
                    height,
                    Some(locked.buffer_len),
                )
            }
            .map(CapturedPixels::Yuyv),
            PixelFormat::Mjpeg => unreachable!("MJPEG handled above"),
        };
    }

    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
        let locked = Buffer2DLock::lock(&buf2d)?;
        return match format {
            // SAFETY: `locked` holds the 2D buffer lock.
            PixelFormat::Nv12 => {
                unsafe { copy_2d_nv12(locked.scanline0, locked.pitch, width, height, None) }
                    .map(CapturedPixels::Nv12)
            }
            // SAFETY: `locked` holds the 2D buffer lock.
            PixelFormat::Yuyv => {
                unsafe { copy_2d_yuyv(locked.scanline0, locked.pitch, width, height, None) }
                    .map(CapturedPixels::Yuyv)
            }
            PixelFormat::Mjpeg => unreachable!("MJPEG handled above"),
        };
    }

    let locked = MediaBufferLock::lock(&buffer)?;
    let slice = locked.as_slice();
    match format {
        PixelFormat::Nv12 => {
            let stride = default_stride
                .and_then(|s| usize::try_from(s.unsigned_abs()).ok())
                .filter(|&s| s > 0)
                .unwrap_or(width as usize);
            repack_nv12(slice, width, height, stride).map(CapturedPixels::Nv12)
        }
        PixelFormat::Yuyv => {
            let stride = default_stride
                .and_then(|s| usize::try_from(s.unsigned_abs()).ok())
                .filter(|&s| s > 0)
                .unwrap_or(width as usize * 2);
            repack_yuyv(slice, width, height, stride).map(CapturedPixels::Yuyv)
        }
        PixelFormat::Mjpeg => unreachable!("MJPEG handled above"),
    }
}

fn read_next_sample(
    reader: &IMFSourceReader,
    format: PixelFormat,
    width: u32,
    height: u32,
    default_stride: Option<i32>,
    color: VideoColorInfo,
    streaming: &AtomicBool,
) -> Result<Option<CapturedSample>, CameraError> {
    #[allow(clippy::cast_sign_loss)]
    let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    loop {
        if !streaming.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut stream_index = 0u32;
        let mut flags = 0u32;
        let mut timestamp_hns = 0i64;
        let mut sample: Option<IMFSample> = None;
        // SAFETY: synchronous `ReadSample` call on the capture thread's reader.
        let read_result = unsafe {
            reader.ReadSample(
                video_stream,
                0,
                Some(&raw mut stream_index),
                Some(&raw mut flags),
                Some(&raw mut timestamp_hns),
                Some(&raw mut sample),
            )
        };
        if let Err(err) = read_result {
            if !streaming.load(Ordering::Acquire) {
                return Ok(None);
            }
            return Err(CameraError::CaptureFailed(format!(
                "IMFSourceReader::ReadSample failed: {err}"
            )));
        }
        #[allow(clippy::cast_sign_loss)]
        if flags & (MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
            return Err(CameraError::CaptureFailed(
                "Media Foundation source reader signaled a stream error".into(),
            ));
        }
        #[allow(clippy::cast_sign_loss)]
        if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            if !streaming.load(Ordering::Acquire) {
                return Ok(None);
            }
            return Err(CameraError::CaptureFailed(
                "Media Foundation camera stream ended unexpectedly".into(),
            ));
        }
        let Some(sample) = sample else {
            // `MF_SOURCE_READERF_STREAMTICK` or a gap with no sample yet.
            continue;
        };

        // Read the hardware/driver capture timestamp directly from the sample
        // in 100-nanosecond ticks on Media Foundation's monotonic clock.
        // SAFETY: `GetSampleTime` reads the sample's presentation timestamp.
        let sample_time_hns = unsafe { sample.GetSampleTime() }.map_err(|err| {
            CameraError::CaptureFailed(format!("IMFSample::GetSampleTime failed: {err}"))
        })?;
        let capture_time = hns_to_duration(sample_time_hns)?;
        let pixels = extract_sample_pixels(&sample, format, width, height, default_stride)?;
        return Ok(Some(CapturedSample {
            pixels,
            color,
            width,
            height,
            capture_time,
        }));
    }
}

pub struct CaptureDevice {
    // Drop order matters: release `reader` before shutting down `media_source`,
    // and keep `_session` (`MFShutdown` + `CoUninitialize`) alive until last.
    reader: Option<IMFSourceReader>,
    media_source: Option<IMFMediaSource>,
    _session: MfSession,
    format: PixelFormat,
    width: u32,
    height: u32,
    default_stride: Option<i32>,
    color: VideoColorInfo,
}

struct NegotiatedMfFormat {
    format: PixelFormat,
    width: u32,
    height: u32,
    frame_rate: u32,
    default_stride: Option<i32>,
    color: VideoColorInfo,
}

fn negotiate_reader_format(
    reader: &IMFSourceReader,
    chosen: CameraMode,
    chosen_type: &IMFMediaType,
) -> Result<NegotiatedMfFormat, CameraError> {
    #[allow(clippy::cast_sign_loss)]
    let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    // SAFETY: sets the negotiated native media type on the first video stream.
    unsafe { reader.SetCurrentMediaType(video_stream, None, chosen_type) }.map_err(|err| {
        CameraError::StartFailed(format!(
            "IMFSourceReader::SetCurrentMediaType failed: {err}"
        ))
    })?;

    // SAFETY: queries back the negotiated media type to read actual stride/color.
    let current = unsafe { reader.GetCurrentMediaType(video_stream) }.map_err(|err| {
        CameraError::StartFailed(format!(
            "IMFSourceReader::GetCurrentMediaType failed: {err}"
        ))
    })?;
    // SAFETY: reads standard Media Foundation media type attributes.
    let subtype = unsafe { current.GetGUID(&MF_MT_SUBTYPE) }
        .map_err(|err| CameraError::StartFailed(format!("GetGUID(MF_MT_SUBTYPE) failed: {err}")))?;
    let format = pixel_format_from_subtype(subtype).ok_or_else(|| {
        CameraError::StartFailed(format!(
            "camera negotiated unsupported Media Foundation subtype {subtype:?}"
        ))
    })?;
    // SAFETY: reads `MF_MT_FRAME_SIZE`.
    let (width, height) = unsafe { current.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map(unpack_u64)
        .map_err(|err| {
            CameraError::StartFailed(format!("GetUINT64(MF_MT_FRAME_SIZE) failed: {err}"))
        })?;
    if width == 0 || height == 0 {
        return Err(CameraError::StartFailed(format!(
            "camera negotiated empty frame size {width}x{height}"
        )));
    }
    // SAFETY: reads optional `MF_MT_FRAME_RATE` and `MF_MT_DEFAULT_STRIDE`.
    let frame_rate = unsafe { current.GetUINT64(&MF_MT_FRAME_RATE) }
        .ok()
        .and_then(|packed| {
            let (num, den) = unpack_u64(packed);
            fps_from_ratio(num, den)
        })
        .unwrap_or_else(|| chosen.frame_rate.max(1));
    #[allow(clippy::cast_possible_wrap)]
    let default_stride = unsafe { current.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .ok()
        .map(|raw| raw as i32);
    let color = mf_color_info(format, &current);
    Ok(NegotiatedMfFormat {
        format,
        width,
        height,
        frame_rate,
        default_stride,
        color,
    })
}

impl CaptureDevice {
    pub fn open(
        camera_id: &str,
        config: &CameraConfig,
    ) -> Result<(Self, OpenedStream, StopHandle), CameraError> {
        let session = MfSession::new(CameraError::OpenFailed)?;
        let activates = enum_video_activates(CameraError::OpenFailed)?;
        let selected = select_activate(&activates, camera_id)
            .ok_or_else(|| CameraError::NotFound(camera_id.to_string()))?;

        // SAFETY: activates the chosen `IMFMediaSource` capture device.
        let media_source: IMFMediaSource = unsafe { selected.ActivateObject() }.map_err(|err| {
            CameraError::OpenFailed(format!("IMFActivate::ActivateObject failed: {err}"))
        })?;
        let source_guard = MediaSourceGuard::new(media_source);
        let source_ref = source_guard.0.as_ref().expect("source guard populated");

        let mut reader_attrs: Option<IMFAttributes> = None;
        // SAFETY: creates attributes for `MFCreateSourceReaderFromMediaSource`.
        unsafe { MFCreateAttributes(&raw mut reader_attrs, 1) }
            .map_err(|err| CameraError::OpenFailed(format!("MFCreateAttributes failed: {err}")))?;
        let reader_attrs = reader_attrs
            .ok_or_else(|| CameraError::OpenFailed("MFCreateAttributes null".into()))?;
        // Disable Media Foundation's hidden video processor so native NV12/YUY2/MJPG
        // streams are delivered without silent CPU RGB conversion.
        // SAFETY: setting a documented `UINT32` attribute.
        unsafe { reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 0) }.map_err(
            |err| {
                CameraError::OpenFailed(format!("SetUINT32(ENABLE_VIDEO_PROCESSING) failed: {err}"))
            },
        )?;

        // SAFETY: creates a source reader bound to the active camera source.
        let reader =
            unsafe { MFCreateSourceReaderFromMediaSource(source_ref, Some(&reader_attrs)) }
                .map_err(|err| {
                    CameraError::OpenFailed(format!(
                        "MFCreateSourceReaderFromMediaSource failed: {err}"
                    ))
                })?;

        let (modes, media_types) = enumerate_native_modes(&reader)?;
        let chosen = choose_format(&modes, config.resolution, config.frame_rate.max(1))
            .ok_or_else(|| {
                CameraError::OpenFailed(format!(
                    "camera offers none of the formats the desktop backend runs ({:?}): {modes:?}",
                    super::DELIVERED_FORMATS
                ))
            })?;
        let chosen_index = modes
            .iter()
            .position(|mode| *mode == chosen)
            .expect("chosen mode came from `modes`");
        let negotiated = negotiate_reader_format(&reader, chosen, &media_types[chosen_index])?;

        let mut offered_resolutions = Vec::new();
        let mut offered_frame_rates = Vec::new();
        for mode in &modes {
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

        let stop_source = AgileReference::new(source_ref).map_err(|err| {
            CameraError::StartFailed(format!("AgileReference::new(IMFMediaSource) failed: {err}"))
        })?;
        let stop_handle = StopHandle {
            source: stop_source,
        };
        let media_source = source_guard.take();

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
            reader: Some(reader),
            media_source: Some(media_source),
            _session: session,
            format: negotiated.format,
            width: negotiated.width,
            height: negotiated.height,
            default_stride: negotiated.default_stride,
            color: negotiated.color,
        };
        Ok((capture, opened, stop_handle))
    }

    pub fn next_frame(
        &self,
        streaming: &AtomicBool,
    ) -> Result<Option<CapturedSample>, CameraError> {
        let reader = self
            .reader
            .as_ref()
            .expect("CaptureDevice reader lives until Drop");
        read_next_sample(
            reader,
            self.format,
            self.width,
            self.height,
            self.default_stride,
            self.color,
            streaming,
        )
    }
}

impl Drop for CaptureDevice {
    fn drop(&mut self) {
        drop(self.reader.take());
        if let Some(source) = self.media_source.take() {
            // SAFETY: ensures the capture hardware is released before COM/MF teardown.
            let _ = unsafe { source.Shutdown() };
        }
    }
}

fn select_activate<'a>(activates: &'a [IMFActivate], camera_id: &str) -> Option<&'a IMFActivate> {
    for activate in activates {
        if let Ok(attrs) = activate.cast::<IMFAttributes>()
            && let Some(symlink) = read_allocated_string(
                &attrs,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
            )
            && symlink == camera_id
        {
            return Some(activate);
        }
    }
    camera_id
        .parse::<usize>()
        .ok()
        .and_then(|index| activates.get(index))
}

fn enumerate_native_modes(
    reader: &IMFSourceReader,
) -> Result<(Vec<CameraMode>, Vec<IMFMediaType>), CameraError> {
    #[allow(clippy::cast_sign_loss)]
    let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut modes = Vec::new();
    let mut types = Vec::new();
    for index in 0.. {
        // SAFETY: iterates native media types until `MF_E_NO_MORE_TYPES`.
        let media_type = match unsafe { reader.GetNativeMediaType(video_stream, index) } {
            Ok(mt) => mt,
            Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
            Err(err) => {
                return Err(CameraError::OpenFailed(format!(
                    "IMFSourceReader::GetNativeMediaType({index}) failed: {err}"
                )));
            }
        };
        // SAFETY: reads standard subtype/size/rate attributes on the media type.
        let Ok(subtype) = (unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }) else {
            continue;
        };
        let Some(format) = pixel_format_from_subtype(subtype) else {
            continue;
        };
        let Ok(packed_size) = (unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }) else {
            continue;
        };
        let (width, height) = unpack_u64(packed_size);
        if width == 0 || height == 0 {
            continue;
        }
        let frame_rate = unsafe { media_type.GetUINT64(&MF_MT_FRAME_RATE) }
            .ok()
            .and_then(|packed| {
                let (num, den) = unpack_u64(packed);
                fps_from_ratio(num, den)
            })
            .unwrap_or(30);
        modes.push(CameraMode {
            width,
            height,
            format,
            frame_rate,
        });
        types.push(media_type);
    }
    Ok((modes, types))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hns_converts_100ns_ticks_to_duration_and_rejects_negative() {
        assert_eq!(hns_to_duration(0).unwrap(), Duration::ZERO);
        assert_eq!(
            hns_to_duration(12_345_678).unwrap(),
            Duration::new(1, 234_567_800)
        );
        // Large monotonic uptime (> 200 days) stays overflow-free.
        let ticks = 200 * 86_400 * 10_000_000i64 + 333_333;
        assert_eq!(
            hns_to_duration(ticks).unwrap(),
            Duration::new(200 * 86_400, 33_333_300)
        );
        assert!(hns_to_duration(-1).is_err());
    }

    #[test]
    fn subtype_guid_mapping_matches_nv12_yuy2_and_mjpg() {
        assert_eq!(
            pixel_format_from_subtype(MF_VIDEO_FORMAT_NV12),
            Some(PixelFormat::Nv12)
        );
        assert_eq!(
            pixel_format_from_subtype(MF_VIDEO_FORMAT_YUY2),
            Some(PixelFormat::Yuyv)
        );
        assert_eq!(
            pixel_format_from_subtype(MF_VIDEO_FORMAT_MJPG),
            Some(PixelFormat::Mjpeg)
        );
        assert_eq!(pixel_format_from_subtype(mf_video_fourcc(*b"RGB3")), None);
    }

    #[test]
    fn copy_2d_nv12_and_yuyv_handle_padded_and_bottom_up_strides() {
        // 4x2 NV12 with stride 6 (2 bytes of padding per row): 2 luma + 1 chroma row.
        let mut padded_nv12 = [0u8; 6 * 3];
        padded_nv12[0..4].copy_from_slice(&[1, 2, 3, 4]);
        padded_nv12[6..10].copy_from_slice(&[5, 6, 7, 8]);
        padded_nv12[12..16].copy_from_slice(&[90, 240, 91, 241]);
        // SAFETY: `padded_nv12` holds 3 rows of 6 bytes.
        let unpacked =
            unsafe { copy_2d_nv12(padded_nv12.as_ptr(), 6, 4, 2, Some(padded_nv12.len())) }
                .expect("padded NV12 unpacks");
        assert_eq!(unpacked, vec![1, 2, 3, 4, 5, 6, 7, 8, 90, 240, 91, 241]);

        // 2x2 YUYV with negative pitch (-6): row 0 sits at index 6, row 1 at index 0.
        let mut bottom_up = [0u8; 12];
        bottom_up[6..10].copy_from_slice(&[10, 128, 11, 128]);
        bottom_up[0..4].copy_from_slice(&[20, 128, 21, 128]);
        // SAFETY: `scanline0` points at row 0 (offset 6) and steps backward by -6 to offset 0.
        let unpacked_yuyv =
            unsafe { copy_2d_yuyv(bottom_up.as_ptr().add(6), -6, 2, 2, Some(bottom_up.len())) }
                .expect("bottom-up YUYV unpacks");
        assert_eq!(unpacked_yuyv, vec![10, 128, 11, 128, 20, 128, 21, 128]);
    }

    #[test]
    fn mf_sample_extraction_and_get_sample_time_roundtrip_nv12_and_yuy2() {
        use windows::Win32::Media::MediaFoundation::{MFCreate2DMediaBuffer, MFCreateSample};

        let _session = MfSession::new(CameraError::OpenFailed).expect("MF session initializes");
        let clock = crate::clock::StreamClock::<Duration>::new();

        // 1. Real Media Foundation 2D NV12 sample with monotonic 100ns timestamp.
        let nv12_sample = unsafe { MFCreateSample() }.expect("MFCreateSample");
        let nv12_buf = unsafe { MFCreate2DMediaBuffer(4, 2, u32::from_le_bytes(*b"NV12"), false) }
            .expect("MFCreate2DMediaBuffer(NV12)");
        {
            let buf2d: IMF2DBuffer = nv12_buf.cast().expect("IMF2DBuffer");
            let mut scanline0 = ptr::null_mut();
            let mut pitch = 0i32;
            unsafe { buf2d.Lock2D(&raw mut scanline0, &raw mut pitch) }.expect("Lock2D");
            let pitch_isize = pitch as isize;
            unsafe {
                ptr::copy_nonoverlapping([11u8, 12, 13, 14].as_ptr(), scanline0, 4);
                ptr::copy_nonoverlapping(
                    [21u8, 22, 23, 24].as_ptr(),
                    scanline0.offset(pitch_isize),
                    4,
                );
                ptr::copy_nonoverlapping(
                    [90u8, 240, 91, 241].as_ptr(),
                    scanline0.offset(pitch_isize * 2),
                    4,
                );
                buf2d.Unlock2D().expect("Unlock2D");
            }
        }
        unsafe {
            nv12_sample.AddBuffer(&nv12_buf).expect("AddBuffer");
            nv12_sample
                .SetSampleTime(50_000_000)
                .expect("SetSampleTime");
        }
        let t0 = hns_to_duration(unsafe { nv12_sample.GetSampleTime() }.expect("GetSampleTime"))
            .expect("valid HNS");
        assert_eq!(clock.timestamp(t0), Duration::ZERO);
        let CapturedPixels::Nv12(nv12_bytes) =
            extract_sample_pixels(&nv12_sample, PixelFormat::Nv12, 4, 2, None)
                .expect("extract NV12")
        else {
            panic!("expected NV12 pixels");
        };
        assert_eq!(
            nv12_bytes,
            vec![11, 12, 13, 14, 21, 22, 23, 24, 90, 240, 91, 241]
        );

        // 2. Real Media Foundation 2D YUY2 sample 33.3333ms later.
        let yuy2_sample = unsafe { MFCreateSample() }.expect("MFCreateSample");
        let yuy2_buf = unsafe { MFCreate2DMediaBuffer(2, 2, u32::from_le_bytes(*b"YUY2"), false) }
            .expect("MFCreate2DMediaBuffer(YUY2)");
        {
            let buf2d: IMF2DBuffer = yuy2_buf.cast().expect("IMF2DBuffer");
            let mut scanline0 = ptr::null_mut();
            let mut pitch = 0i32;
            unsafe { buf2d.Lock2D(&raw mut scanline0, &raw mut pitch) }.expect("Lock2D");
            let pitch_isize = pitch as isize;
            unsafe {
                ptr::copy_nonoverlapping([10u8, 128, 11, 128].as_ptr(), scanline0, 4);
                ptr::copy_nonoverlapping(
                    [20u8, 128, 21, 128].as_ptr(),
                    scanline0.offset(pitch_isize),
                    4,
                );
                buf2d.Unlock2D().expect("Unlock2D");
            }
        }
        unsafe {
            yuy2_sample.AddBuffer(&yuy2_buf).expect("AddBuffer");
            yuy2_sample
                .SetSampleTime(50_333_333)
                .expect("SetSampleTime");
        }
        let t1 = hns_to_duration(unsafe { yuy2_sample.GetSampleTime() }.expect("GetSampleTime"))
            .expect("valid HNS");
        assert_eq!(clock.timestamp(t1), Duration::from_nanos(33_333_300));
        let CapturedPixels::Yuyv(yuyv_bytes) =
            extract_sample_pixels(&yuy2_sample, PixelFormat::Yuyv, 2, 2, None)
                .expect("extract YUYV")
        else {
            panic!("expected YUYV pixels");
        };
        assert_eq!(yuyv_bytes, vec![10, 128, 11, 128, 20, 128, 21, 128]);
    }

    #[test]
    fn list_succeeds_on_both_mta_and_sta_threads() {
        // MTA (default new thread).
        let _ = list().expect("Media Foundation enumeration must succeed on MTA thread");

        // STA (simulates a Windows GUI main thread).
        std::thread::spawn(|| {
            use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;
            // SAFETY: initializes STA for this dedicated test thread.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            assert!(hr.is_ok(), "STA init failed: {hr:?}");
            let result = list();
            // SAFETY: balances the STA init above.
            unsafe { CoUninitialize() };
            result.expect("Media Foundation enumeration must succeed on STA thread");
        })
        .join()
        .expect("STA test thread must not panic");
    }
}
