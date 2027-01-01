//! AV1 software encoding (rav1e) and decoding (rav1d).

use crate::{CodecError, DecodePacket, DecodedPixelLayout};
#[cfg(waterkit_av1_software_encode)]
use crate::{
    DEFAULT_FRAME_RATE, EncodeFrameOptions, EncodedPacket, EncoderConfig as CrateEncoderConfig,
    InputPixelFormat, LatencyMode,
};
#[cfg(waterkit_av1_software_encode)]
use num_traits::FromPrimitive;
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
    DAV1D_PIXEL_LAYOUT_I444,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib as rav1d_lib;
#[cfg(waterkit_av1_software_encode)]
use rav1e::prelude::*;
#[cfg(waterkit_av1_software_encode)]
use std::collections::BTreeMap;
use std::fmt;
use std::mem::MaybeUninit;
use std::ptr::NonNull;
#[cfg(waterkit_av1_software_encode)]
use std::time::Duration;
use std::{ptr, slice};
#[cfg(all(
    not(any(target_os = "android", target_arch = "wasm32")),
    any(test, not(target_vendor = "apple"))
))]
use waterkit_video_core::CicpColor;

/// `EAGAIN` as `rav1d` reports it: "no picture yet, send more data".
///
/// `rav1d` defines its own `EAGAIN` as `libc::EAGAIN`, so this is the same
/// constant it returns — 11 on Linux and Windows, 35 on Apple platforms. Reading
/// the returned code through `std::io::Error::from_raw_os_error` instead is
/// wrong on Windows, where that constructor interprets its argument as a Win32
/// error code rather than a CRT `errno`: 11 becomes `ERROR_BAD_FORMAT`, never
/// matches `ErrorKind::WouldBlock`, and a request for more data is reported as
/// a hard decode failure. Hardcoding a number instead is wrong on Apple.
const DAV1D_EAGAIN: i32 = libc::EAGAIN;

/// CPU-side frame data for software codec output (NV12 or P010 format).
pub struct CpuFrame {
    /// Bi-planar data: Y plane followed by interleaved UV plane.
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub timestamp_ns: u64,
    pub layout: DecodedPixelLayout,
    /// CICP color description carried by the decoded AV1 sequence header.
    #[cfg(all(
        not(any(target_os = "android", target_arch = "wasm32")),
        any(test, not(target_vendor = "apple"))
    ))]
    pub color: CicpColor,
}

/// AV1 software encoder using rav1e.
#[cfg(waterkit_av1_software_encode)]
pub struct Av1Encoder {
    ctx: Context<u8>,
    width: usize,
    height: usize,
    frame_rate: u32,
    frame_count: u64,
    submitted_pts: BTreeMap<u64, Duration>,
}

#[cfg(waterkit_av1_software_encode)]
impl fmt::Debug for Av1Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av1Encoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

#[cfg(waterkit_av1_software_encode)]
impl Av1Encoder {
    pub fn new(config: &CrateEncoderConfig) -> Result<Self, CodecError> {
        if config.pixel_format != InputPixelFormat::Nv12 {
            return Err(CodecError::Unsupported(
                "10-bit P010 encoding is not supported by the AV1 encoder".into(),
            ));
        }
        if config.enable_ltr {
            return Err(CodecError::Unsupported(
                "long-term reference frames are not supported by the AV1 encoder".into(),
            ));
        }
        let fast = matches!(
            config.latency_mode,
            LatencyMode::Realtime | LatencyMode::LowLatency
        );
        let color = config.color;
        if color.dolby_vision {
            return Err(CodecError::Unsupported(
                "AV1 encoder cannot preserve Dolby Vision metadata".into(),
            ));
        }
        let cicp = color.cicp();
        let color_description = ColorDescription {
            color_primaries: ColorPrimaries::from_u8(cicp.primaries).ok_or_else(|| {
                CodecError::Unsupported(format!(
                    "rav1e does not represent CICP color primaries {}",
                    cicp.primaries
                ))
            })?,
            transfer_characteristics: TransferCharacteristics::from_u8(cicp.transfer).ok_or_else(
                || {
                    CodecError::Unsupported(format!(
                        "rav1e does not represent CICP transfer characteristics {}",
                        cicp.transfer
                    ))
                },
            )?,
            matrix_coefficients: MatrixCoefficients::from_u8(cicp.matrix).ok_or_else(|| {
                CodecError::Unsupported(format!(
                    "rav1e does not represent CICP matrix coefficients {}",
                    cicp.matrix
                ))
            })?,
        };
        let frame_rate = config.frame_rate.unwrap_or(DEFAULT_FRAME_RATE);
        let bitrate = match config.bitrate {
            Some(bps) => i32::try_from(bps)
                .map_err(|_| CodecError::InitializationFailed("AV1 bitrate exceeds i32".into()))?,
            None => 0,
        };
        let mut enc_cfg = EncoderConfig {
            width: config.width as usize,
            height: config.height as usize,
            bit_depth: 8,
            chroma_sampling: ChromaSampling::Cs420,
            time_base: Rational::new(1, u64::from(frame_rate)),
            bitrate,
            // Realtime/LowLatency capture trades compression efficiency for speed;
            // Quality encoding keeps the balanced preset.
            speed_settings: SpeedSettings::from_preset(if fast { 10 } else { 6 }),
            low_latency: true,
            pixel_range: if cicp.full_range {
                PixelRange::Full
            } else {
                PixelRange::Limited
            },
            color_description: Some(color_description),
            content_light: color.content_light_level.map(|level| ContentLight {
                max_content_light_level: level.max_content_light_level(),
                max_frame_average_light_level: level.max_frame_average_light_level(),
            }),
            mastering_display: None,
            ..Default::default()
        };
        if let Some(interval) = config.keyframe_interval {
            enc_cfg.max_key_frame_interval = u64::from(interval);
        } else if config.latency_mode == LatencyMode::LowLatency {
            enc_cfg.max_key_frame_interval = u64::from(u32::MAX);
        }

        let cfg = Config::new()
            .with_encoder_config(enc_cfg)
            .with_threads(if fast {
                std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get)
            } else {
                4
            });

        let ctx = cfg
            .new_context()
            .map_err(|e| CodecError::InitializationFailed(e.to_string()))?;

        Ok(Self {
            ctx,
            width: config.width as usize,
            height: config.height as usize,
            frame_rate,
            frame_count: 0,
            submitted_pts: BTreeMap::new(),
        })
    }

    /// Encode NV12 data to AV1.
    pub fn encode_nv12(
        &mut self,
        nv12: &[u8],
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        let y_size = self.width * self.height;
        let uv_size = y_size / 2; // Interleaved UV
        let expected_size = y_size + uv_size;

        if nv12.len() != expected_size {
            return Err(CodecError::EncodingFailed(format!(
                "Data size {} doesn't match expected {} for {}x{} NV12",
                nv12.len(),
                expected_size,
                self.width,
                self.height
            )));
        }

        let mut f = self.ctx.new_frame();

        // Copy Y plane
        let y_data = &nv12[..y_size];
        for (row_idx, row) in f.planes[0].rows_iter_mut().take(self.height).enumerate() {
            let src_start = row_idx * self.width;
            let src_end = src_start + self.width;
            row[..self.width].copy_from_slice(&y_data[src_start..src_end]);
        }

        // De-interleave UV and copy to U/V planes
        let uv_data = &nv12[y_size..];
        let uv_width = self.width / 2;
        let uv_height = self.height / 2;

        // First copy U plane
        for (row_idx, u_row) in f.planes[1].rows_iter_mut().take(uv_height).enumerate() {
            for (col_idx, pixel) in u_row.iter_mut().enumerate().take(uv_width) {
                let src_idx = row_idx * self.width + col_idx * 2;
                *pixel = uv_data[src_idx];
            }
        }

        // Then copy V plane
        for (row_idx, v_row) in f.planes[2].rows_iter_mut().take(uv_height).enumerate() {
            for (col_idx, pixel) in v_row.iter_mut().enumerate().take(uv_width) {
                let src_idx = row_idx * self.width + col_idx * 2 + 1;
                *pixel = uv_data[src_idx];
            }
        }

        let pts = opts
            .pts
            .unwrap_or_else(|| crate::default_frame_pts(self.frame_count, self.frame_rate));
        self.submitted_pts.insert(self.frame_count, pts);
        self.frame_count += 1;

        if opts.force_keyframe {
            let params = FrameParameters {
                frame_type_override: FrameTypeOverride::Key,
                ..Default::default()
            };
            self.ctx
                .send_frame((f, params))
                .map_err(|e| CodecError::EncodingFailed(e.to_string()))?;
        } else {
            self.ctx
                .send_frame(f)
                .map_err(|e| CodecError::EncodingFailed(e.to_string()))?;
        }

        let mut output = Vec::new();
        loop {
            match self.ctx.receive_packet() {
                Ok(pkt) => output.push(self.packet_from_rav1e(pkt)),
                Err(
                    EncoderStatus::Encoded
                    | EncoderStatus::NeedMoreData
                    | EncoderStatus::LimitReached,
                ) => break,
                Err(e) => return Err(CodecError::EncodingFailed(e.to_string())),
            }
        }

        Ok(output)
    }

    /// The `av1C` (`AV1CodecConfigurationRecord`) payload for this stream.
    ///
    /// rav1e knows the sequence-level fields at construction, so the record
    /// is available before the first encoded packet; the container gets the
    /// sequence header OBU itself inside the first keyframe sample.
    pub fn codec_config(&self) -> Vec<u8> {
        self.ctx.container_sequence_header()
    }

    /// Signal end of input and drain every packet the encoder still holds.
    ///
    /// rav1e keeps submitted frames queued internally; `encode_nv12` only
    /// returns packets once the encoder decides to emit, so a recording must
    /// call `flush` to receive the frames it already submitted. Each element
    /// is one encoded frame.
    pub fn flush(&mut self) -> Result<Vec<EncodedPacket>, CodecError> {
        self.ctx.flush();

        let mut packets = Vec::new();
        loop {
            match self.ctx.receive_packet() {
                Ok(pkt) => packets.push(self.packet_from_rav1e(pkt)),
                Err(EncoderStatus::Encoded | EncoderStatus::NeedMoreData) => {}
                Err(EncoderStatus::LimitReached) => break,
                Err(e) => return Err(CodecError::EncodingFailed(e.to_string())),
            }
        }
        self.submitted_pts.clear();

        Ok(packets)
    }

    fn packet_from_rav1e(&mut self, pkt: Packet<u8>) -> EncodedPacket {
        let pts = self
            .submitted_pts
            .remove(&pkt.input_frameno)
            .unwrap_or_else(|| crate::default_frame_pts(pkt.input_frameno, self.frame_rate));
        EncodedPacket {
            data: pkt.data,
            is_keyframe: pkt.frame_type == FrameType::KEY,
            pts,
            dts: pts,
        }
    }
}

/// AV1 software decoder using rav1d.
pub struct Av1Decoder {
    ctx: Option<Dav1dContext>,
}

impl fmt::Debug for Av1Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av1Decoder").finish()
    }
}

struct PictureLayout {
    width: usize,
    height: usize,
    width_u32: u32,
    height_u32: u32,
    bit_depth: usize,
    y_stride: usize,
    uv_stride: usize,
    source_uv_width: usize,
    source_uv_height: usize,
    uv_width: usize,
    uv_height: usize,
    has_chroma: bool,
    y_size: usize,
    uv_size: usize,
}

trait Av1Sample {
    const BYTES: usize;
    const NEUTRAL_CHROMA: u16;

    unsafe fn read(ptr: *const u8, byte_offset: usize) -> u16;
    fn append(value: u16, output: &mut Vec<u8>);
    fn append_luma(row: &[u8], output: &mut Vec<u8>);
    fn interleave(u: &[u8], v: &[u8], output: &mut Vec<u8>);
}

struct EightBitSample;

impl Av1Sample for EightBitSample {
    const BYTES: usize = 1;
    const NEUTRAL_CHROMA: u16 = 128;

    fn append_luma(row: &[u8], output: &mut Vec<u8>) {
        output.extend_from_slice(row);
    }

    fn interleave(u: &[u8], v: &[u8], output: &mut Vec<u8>) {
        output.extend(u.iter().zip(v).flat_map(|(&u, &v)| [u, v]));
    }

    unsafe fn read(ptr: *const u8, byte_offset: usize) -> u16 {
        u16::from(unsafe { *ptr.add(byte_offset) })
    }

    fn append(value: u16, output: &mut Vec<u8>) {
        output.push(u8::try_from(value).expect("8-bit AV1 sample exceeds u8"));
    }
}

struct TenBitSample;

impl Av1Sample for TenBitSample {
    const BYTES: usize = 2;
    const NEUTRAL_CHROMA: u16 = 512;

    fn append_luma(row: &[u8], output: &mut Vec<u8>) {
        for &sample in row.as_chunks::<2>().0 {
            Self::append(u16::from_ne_bytes(sample), output);
        }
    }

    fn interleave(u: &[u8], v: &[u8], output: &mut Vec<u8>) {
        for (&u, &v) in u.as_chunks::<2>().0.iter().zip(v.as_chunks::<2>().0) {
            Self::append(u16::from_ne_bytes(u), output);
            Self::append(u16::from_ne_bytes(v), output);
        }
    }

    unsafe fn read(ptr: *const u8, byte_offset: usize) -> u16 {
        let bytes = unsafe { slice::from_raw_parts(ptr.add(byte_offset), Self::BYTES) };
        u16::from_ne_bytes([bytes[0], bytes[1]])
    }

    fn append(value: u16, output: &mut Vec<u8>) {
        output.extend_from_slice(&(value << 6).to_le_bytes());
    }
}

impl Av1Decoder {
    fn settings(real_time: bool) -> Dav1dSettings {
        let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
        unsafe {
            rav1d_lib::dav1d_default_settings(NonNull::from(&mut settings).cast());
        }
        let mut settings = unsafe { settings.assume_init() };
        if real_time {
            // One frame context avoids waiting for later packets. Tile and row
            // workers still use the parallelism selected by rav1d.
            settings.max_frame_delay = 1;
        }
        settings
    }

    pub fn new(real_time: bool) -> Result<Self, CodecError> {
        let mut settings = Self::settings(real_time);
        let mut ctx = None;
        let status = unsafe {
            rav1d_lib::dav1d_open(
                Some(NonNull::from(&mut ctx)),
                Some(NonNull::from(&mut settings)),
            )
        };
        if status.0 != 0 {
            return Err(CodecError::InitializationFailed(format!(
                "rav1d open failed with code {}",
                status.0
            )));
        }
        Ok(Self { ctx })
    }

    /// Decode AV1 data to NV12 or P010 frames without discarding source precision.
    pub fn decode(&mut self, packet: DecodePacket<'_>) -> Result<Vec<CpuFrame>, CodecError> {
        let data = packet.data();
        let mut input = Dav1dData::default();
        let input_ptr =
            unsafe { rav1d_lib::dav1d_data_create(Some(NonNull::from(&mut input)), data.len()) };
        if input_ptr.is_null() {
            return Err(CodecError::DecodingFailed(
                "rav1d data_create returned null".to_string(),
            ));
        }
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), input_ptr, data.len());
        }
        input.m.timestamp = i64::try_from(packet.presentation_time().as_nanos())
            .map_err(|_| CodecError::DecodingFailed("presentation timestamp exceeds i64".into()))?;
        let send_status =
            unsafe { rav1d_lib::dav1d_send_data(self.ctx, Some(NonNull::from(&mut input))) };
        if send_status.0 != 0 {
            unsafe { rav1d_lib::dav1d_data_unref(Some(NonNull::from(&mut input))) };
            return Err(CodecError::DecodingFailed(format!(
                "rav1d send_data failed with code {}",
                send_status.0
            )));
        }

        self.collect_pictures()
    }

    /// Returns every delayed rav1d output frame.
    pub fn drain(&mut self) -> Result<Vec<CpuFrame>, CodecError> {
        self.collect_pictures()
    }

    fn collect_pictures(&mut self) -> Result<Vec<CpuFrame>, CodecError> {
        let mut frames = Vec::new();
        let mut saw_would_block_once = false;
        loop {
            let mut picture = Dav1dPicture::default();
            let status = unsafe {
                rav1d_lib::dav1d_get_picture(self.ctx, Some(NonNull::from(&mut picture)))
            };
            if status.0 == 0 {
                let frame = Self::picture_to_cpu_frame(&picture);
                unsafe { rav1d_lib::dav1d_picture_unref(Some(NonNull::from(&mut picture))) };
                frames.push(frame?);
                saw_would_block_once = false;
                continue;
            }
            if status.0 == -DAV1D_EAGAIN {
                if saw_would_block_once {
                    break;
                }
                // `dav1d` may require one extra poll after the first EAGAIN to drain
                // frames that became available during internal scheduling.
                saw_would_block_once = true;
                continue;
            }
            return Err(CodecError::DecodingFailed(format!(
                "rav1d get_picture failed with code {}",
                status.0
            )));
        }

        Ok(frames)
    }

    fn picture_to_cpu_frame(picture: &Dav1dPicture) -> Result<CpuFrame, CodecError> {
        let layout = Self::picture_layout(picture)?;
        let y_ptr = Self::plane_ptr(picture, 0, "Y")?;
        let chroma_ptrs = if layout.has_chroma {
            Some((
                Self::plane_ptr(picture, 1, "U")?,
                Self::plane_ptr(picture, 2, "V")?,
            ))
        } else {
            None
        };

        let pixel_layout = match layout.bit_depth {
            8 => DecodedPixelLayout::Nv12,
            10 => DecodedPixelLayout::P010,
            bit_depth => {
                return Err(CodecError::Unsupported(format!(
                    "AV1 {bit_depth}-bit output has no supported bi-planar GPU layout"
                )));
            }
        };
        let mut biplanar = Vec::with_capacity(layout.y_size + layout.uv_size);
        #[cfg(all(
            not(any(target_os = "android", target_arch = "wasm32")),
            any(test, not(target_vendor = "apple"))
        ))]
        let sequence_header = unsafe {
            picture
                .seq_hdr
                .ok_or_else(|| {
                    CodecError::DecodingFailed("rav1d returned no AV1 sequence header".into())
                })?
                .as_ref()
        };
        #[cfg(all(
            not(any(target_os = "android", target_arch = "wasm32")),
            any(test, not(target_vendor = "apple"))
        ))]
        let color = CicpColor {
            primaries: u8::try_from(sequence_header.pri).map_err(|_| {
                CodecError::DecodingFailed("AV1 color primaries exceed CICP range".into())
            })?,
            transfer: u8::try_from(sequence_header.trc).map_err(|_| {
                CodecError::DecodingFailed("AV1 transfer characteristics exceed CICP range".into())
            })?,
            matrix: u8::try_from(sequence_header.mtrx).map_err(|_| {
                CodecError::DecodingFailed("AV1 matrix coefficients exceed CICP range".into())
            })?,
            full_range: sequence_header.color_range != 0,
        };

        match layout.bit_depth {
            8 => {
                Self::copy_to_biplanar::<EightBitSample>(
                    &layout,
                    y_ptr,
                    chroma_ptrs,
                    &mut biplanar,
                );
            }
            10 => {
                Self::copy_to_biplanar::<TenBitSample>(&layout, y_ptr, chroma_ptrs, &mut biplanar);
            }
            _ => unreachable!("pixel layout rejects unsupported AV1 bit depths"),
        }

        Ok(CpuFrame {
            data: biplanar,
            width: layout.width_u32,
            height: layout.height_u32,
            timestamp_ns: u64::try_from(picture.m.timestamp).map_err(|_| {
                CodecError::DecodingFailed(format!(
                    "rav1d returned invalid timestamp {}",
                    picture.m.timestamp
                ))
            })?,
            layout: pixel_layout,
            #[cfg(all(
                not(any(target_os = "android", target_arch = "wasm32")),
                any(test, not(target_vendor = "apple"))
            ))]
            color,
        })
    }

    fn picture_layout(picture: &Dav1dPicture) -> Result<PictureLayout, CodecError> {
        let width = usize::try_from(picture.p.w).map_err(|_| {
            CodecError::DecodingFailed(format!("rav1d returned invalid width {}", picture.p.w))
        })?;
        let width_u32 = u32::try_from(width).map_err(|_| {
            CodecError::DecodingFailed(format!("rav1d width {width} exceeds supported range"))
        })?;
        let height = usize::try_from(picture.p.h).map_err(|_| {
            CodecError::DecodingFailed(format!("rav1d returned invalid height {}", picture.p.h))
        })?;
        let height_u32 = u32::try_from(height).map_err(|_| {
            CodecError::DecodingFailed(format!("rav1d height {height} exceeds supported range"))
        })?;
        let (source_uv_width, source_uv_height, has_chroma) = match picture.p.layout {
            DAV1D_PIXEL_LAYOUT_I400 => (0, 0, false),
            DAV1D_PIXEL_LAYOUT_I420 => (width.div_ceil(2), height.div_ceil(2), true),
            DAV1D_PIXEL_LAYOUT_I422 => (width.div_ceil(2), height, true),
            DAV1D_PIXEL_LAYOUT_I444 => (width, height, true),
            layout => {
                return Err(CodecError::DecodingFailed(format!(
                    "rav1d returned unknown pixel layout {layout}"
                )));
            }
        };
        let bit_depth = usize::try_from(picture.p.bpc).map_err(|_| {
            CodecError::DecodingFailed(format!(
                "rav1d returned invalid bit depth {}",
                picture.p.bpc
            ))
        })?;
        if !matches!(bit_depth, 8 | 10 | 12) {
            return Err(CodecError::DecodingFailed(format!(
                "rav1d returned unsupported bit depth {}",
                picture.p.bpc
            )));
        }
        let y_stride = usize::try_from(picture.stride[0]).map_err(|_| {
            CodecError::DecodingFailed(format!(
                "rav1d returned invalid Y stride {}",
                picture.stride[0]
            ))
        })?;
        let uv_stride = if has_chroma {
            usize::try_from(picture.stride[1]).map_err(|_| {
                CodecError::DecodingFailed(format!(
                    "rav1d returned invalid UV stride {}",
                    picture.stride[1]
                ))
            })?
        } else {
            0
        };

        let sample_bytes = if bit_depth <= 8 { 1 } else { 2 };
        let uv_width = width.div_ceil(2);
        let uv_height = height.div_ceil(2);
        let y_size = width * height * sample_bytes;
        let uv_size = uv_width * uv_height * 2 * sample_bytes;
        let y_min_stride = width
            .checked_mul(sample_bytes)
            .ok_or_else(|| CodecError::DecodingFailed("rav1d Y stride overflow".to_string()))?;
        if y_stride < y_min_stride {
            return Err(CodecError::DecodingFailed(format!(
                "rav1d Y stride {y_stride} is smaller than required {y_min_stride}"
            )));
        }
        let uv_min_stride = source_uv_width
            .checked_mul(sample_bytes)
            .ok_or_else(|| CodecError::DecodingFailed("rav1d UV stride overflow".to_string()))?;
        if has_chroma && uv_stride < uv_min_stride {
            return Err(CodecError::DecodingFailed(format!(
                "rav1d UV stride {uv_stride} is smaller than required {uv_min_stride}"
            )));
        }

        Ok(PictureLayout {
            width,
            height,
            width_u32,
            height_u32,
            bit_depth,
            y_stride,
            uv_stride,
            source_uv_width,
            source_uv_height,
            uv_width,
            uv_height,
            has_chroma,
            y_size,
            uv_size,
        })
    }

    fn copy_to_biplanar<S: Av1Sample>(
        layout: &PictureLayout,
        y_ptr: *const u8,
        chroma_ptrs: Option<(*const u8, *const u8)>,
        output: &mut Vec<u8>,
    ) {
        for row in 0..layout.height {
            // picture_layout validates the stride. Padding after the visible
            // samples need not be readable, even on the last row.
            let y = unsafe {
                slice::from_raw_parts(y_ptr.add(row * layout.y_stride), layout.width * S::BYTES)
            };
            S::append_luma(y, output);
        }

        let Some((u_ptr, v_ptr)) = chroma_ptrs else {
            for _ in 0..layout.uv_size / S::BYTES {
                S::append(S::NEUTRAL_CHROMA, output);
            }
            return;
        };
        if (layout.source_uv_width, layout.source_uv_height) == (layout.uv_width, layout.uv_height)
        {
            let bytes = layout.uv_width * S::BYTES;
            for row in 0..layout.uv_height {
                let offset = row * layout.uv_stride;
                // Both chroma planes use the same validated stride.
                let u = unsafe { slice::from_raw_parts(u_ptr.add(offset), bytes) };
                let v = unsafe { slice::from_raw_parts(v_ptr.add(offset), bytes) };
                S::interleave(u, v, output);
            }
            return;
        }

        for row in 0..layout.uv_height {
            for column in 0..layout.uv_width {
                for plane in [u_ptr, v_ptr] {
                    S::append(
                        Self::downsample_chroma::<S>(layout, plane, column, row),
                        output,
                    );
                }
            }
        }
    }

    fn downsample_chroma<S: Av1Sample>(
        layout: &PictureLayout,
        plane: *const u8,
        output_column: usize,
        output_row: usize,
    ) -> u16 {
        let horizontal_samples = layout.source_uv_width.div_ceil(layout.uv_width);
        let vertical_samples = layout.source_uv_height.div_ceil(layout.uv_height);
        let source_column = output_column * horizontal_samples;
        let source_row = output_row * vertical_samples;
        let end_column = (source_column + horizontal_samples).min(layout.source_uv_width);
        let end_row = (source_row + vertical_samples).min(layout.source_uv_height);
        let mut sum = 0_u32;
        let mut count = 0_u32;
        for row in source_row..end_row {
            for column in source_column..end_column {
                let offset = row * layout.uv_stride + column * S::BYTES;
                sum += u32::from(unsafe { S::read(plane, offset) });
                count += 1;
            }
        }
        u16::try_from((sum + count / 2) / count).expect("averaged AV1 chroma exceeds u16")
    }

    fn plane_ptr(
        picture: &Dav1dPicture,
        index: usize,
        name: &'static str,
    ) -> Result<*const u8, CodecError> {
        let plane = picture.data[index].ok_or_else(|| {
            CodecError::DecodingFailed(format!("rav1d returned missing {name} plane"))
        })?;
        Ok(plane.cast::<u8>().as_ptr().cast_const())
    }
}

impl Drop for Av1Decoder {
    fn drop(&mut self) {
        unsafe { rav1d_lib::dav1d_close(Some(NonNull::from(&mut self.ctx))) };
    }
}

#[cfg(test)]
mod tests {
    use super::{Av1Decoder, EightBitSample, PictureLayout, TenBitSample};

    #[test]
    fn real_time_limits_frame_delay_without_limiting_workers() {
        let offline = Av1Decoder::settings(false);
        let live = Av1Decoder::settings(true);
        assert_eq!(offline.max_frame_delay, 0, "automatic frame delay");
        assert_eq!(live.max_frame_delay, 1);
        assert_eq!(live.n_threads, offline.n_threads);
    }

    #[test]
    fn odd_nv12_rows_skip_padding_and_keep_the_last_chroma_pair() {
        let y = [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9];
        let u = [10, 12, 255, 14, 16];
        let v = [11, 13, 255, 15, 17];
        let layout = PictureLayout {
            width: 3,
            height: 3,
            width_u32: 3,
            height_u32: 3,
            bit_depth: 8,
            y_stride: 4,
            uv_stride: 3,
            source_uv_width: 2,
            source_uv_height: 2,
            uv_width: 2,
            uv_height: 2,
            has_chroma: true,
            y_size: 9,
            uv_size: 8,
        };
        let mut output = Vec::new();
        Av1Decoder::copy_to_biplanar::<EightBitSample>(
            &layout,
            y.as_ptr(),
            Some((u.as_ptr(), v.as_ptr())),
            &mut output,
        );
        assert_eq!(output, (1..=17).collect::<Vec<_>>());
        output.clear();
        let gray = PictureLayout {
            has_chroma: false,
            source_uv_width: 0,
            source_uv_height: 0,
            uv_stride: 0,
            ..layout
        };
        Av1Decoder::copy_to_biplanar::<EightBitSample>(&gray, y.as_ptr(), None, &mut output);
        assert_eq!(output[..9], [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(output[9..], [128; 8]);
    }

    #[test]
    fn ten_bit_chroma_is_interleaved_or_downsampled_to_p010() {
        let y = [0_u16, 256, 512, 1023];
        let u = [0_u16, 100, 200, 300];
        let v = [400_u16, 500, 600, 700];
        let layout = PictureLayout {
            width: 2,
            height: 2,
            width_u32: 2,
            height_u32: 2,
            bit_depth: 10,
            y_stride: 4,
            uv_stride: 4,
            source_uv_width: 2,
            source_uv_height: 2,
            uv_width: 1,
            uv_height: 1,
            has_chroma: true,
            y_size: 8,
            uv_size: 4,
        };
        let subsampled = PictureLayout {
            source_uv_width: 1,
            source_uv_height: 1,
            ..layout
        };
        for (input, expected_uv) in [(&subsampled, [0, 400]), (&layout, [150, 550])] {
            let mut output = Vec::new();
            Av1Decoder::copy_to_biplanar::<TenBitSample>(
                input,
                y.as_ptr().cast(),
                Some((u.as_ptr().cast(), v.as_ptr().cast())),
                &mut output,
            );
            let expected: Vec<_> = y
                .into_iter()
                .chain(expected_uv)
                .flat_map(|sample| (sample << 6).to_le_bytes())
                .collect();
            assert_eq!(output, expected);
        }
    }
}
