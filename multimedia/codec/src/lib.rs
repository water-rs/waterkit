//! Hardware-aware video codec with deterministic timing and GPU texture output.
//!
//! This crate provides hardware-accelerated video encoding and decoding with
//! lazy GPU texture creation. Decoded frames are returned as an iterator of
//! opaque [`DecodedFrame`] types that can be converted to GPU textures when needed.
//!
//! # Features
//!
//! - `gpu` (default): uploads decoded frames to `wgpu` textures and converts
//!   them to linear RGBA on the GPU. Without it the crate decodes to CPU memory
//!   only, [`DecodedFrame::copy_to_buffer`] is the way out, and no `wgpu` is
//!   linked at all.
//! - `software-decode` and `software-encode` (default; implies decode): the
//!   desktop platforms.
//!
//! # Example
//!
//! ```ignore
//! // Create decoder without wgpu device
//! let mut decoder = Decoder::open(
//!     DecoderConfig::new(CodecType::H265, 1920, 1080).codec_config(config),
//! )?;
//!
//! // Decode returns a streaming iterator (no GPU allocation yet)
//! let packet = DecodePacket::new(compressed_data, presentation_time);
//! for frame in decoder.decode(packet) {
//!     let frame = frame?;
//!     let gpu_frame = frame.to_gpu_frame(&my_device, &my_queue);
//!
//!     // Use YUV textures directly in shader
//!     let y = gpu_frame.y_texture();
//!     let uv = gpu_frame.uv_texture();
//!
//!     // Or convert to RGBA on GPU
//!     let rgba = gpu_frame.to_linear_rgba(&my_device, &my_queue, color_info);
//! }
//! ```
//!
//! # Mapped Buffer Path
//!
//! Use [`Decoder::decode_into`] when a caller needs tightly packed decoded planes
//! in a mapped buffer. This path performs a copy from native decoder storage and
//! needs no GPU device, so it is available without the `gpu` feature.
//!
//! ```ignore
//! let buffer = device.create_buffer(&BufferDescriptor {
//!     size: frame_size,
//!     usage: BufferUsages::MAP_WRITE | BufferUsages::COPY_SRC,
//!     mapped_at_creation: true,
//! });
//!
//! let mut slice = buffer.slice(..).get_mapped_range_mut()?;
//! for info in decoder.decode_into(data, &mut slice) {
//!     let info = info?;
//!     // Process frame info...
//! }
//! drop(slice);
//! buffer.unmap();
//! ```

#![warn(missing_docs)]

#[cfg(any(
    test,
    waterkit_hw_codec_android,
    target_os = "linux",
    waterkit_hw_codec_windows
))]
mod bitstream;
mod color;
#[cfg(any(
    test,
    waterkit_hw_codec_apple,
    waterkit_hw_codec_android,
    waterkit_hw_codec_windows
))]
mod config;
mod frame;
mod image;
#[cfg(target_os = "android")]
pub(crate) mod image_android;
#[cfg(target_vendor = "apple")]
mod image_apple;
mod software;
mod sys;

#[cfg(any(
    test,
    waterkit_hw_codec_android,
    target_os = "linux",
    waterkit_hw_codec_windows
))]
pub use bitstream::{ConvertedProtectedSample, NalStreamConverter, annex_b_to_length_prefixed};
pub use color::{
    ColorOutputTarget, SDR_REFERENCE_WHITE_NITS, VideoColorUniform, YUV_COLOR_SHADER_WGSL,
    video_color_uniform,
};
pub use frame::{DecodedFrame, DecodedPixelLayout};
#[cfg(feature = "gpu")]
pub use frame::{DecodedFrameUploader, GpuFrame, LinearRgbaConverter};
pub use image::{DecodedImage, DecodedPixelFormat, decode_image, decode_image_platform};
pub use waterkit_video_core::CicpColor;

use std::{time::Duration, vec::IntoIter};
use thiserror::Error;
use waterkit_video_core::{
    ColorPrimaries, ColorRange, MatrixCoefficients, TransferFunction, VideoColorInfo,
};

#[cfg(any(waterkit_hw_codec, waterkit_av1_software_encode))]
pub(crate) const DEFAULT_FRAME_RATE: u32 = 30;

#[cfg(any(
    waterkit_hw_codec_android,
    waterkit_hw_codec_windows,
    waterkit_av1_software_encode
))]
pub(crate) fn default_frame_pts(frame_index: u64, fps: u32) -> Duration {
    let fps = u128::from(fps.max(1));
    let nanos = u128::from(frame_index).saturating_mul(1_000_000_000) / fps;
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[cfg(waterkit_hw_codec_windows)]
pub(crate) fn default_frame_duration(fps: u32) -> Duration {
    let fps = u64::from(fps.max(1));
    Duration::from_nanos(1_000_000_000 / fps)
}

/// Codec error type.
#[derive(Debug, Clone, Error)]
pub enum CodecError {
    /// The codec or format is not supported.
    #[error("unsupported codec or format: {0}")]
    Unsupported(String),
    /// Initialization failed.
    #[error("initialization failed: {0}")]
    InitializationFailed(String),
    /// Encoding failed.
    #[error("encoding failed: {0}")]
    EncodingFailed(String),
    /// Decoding failed.
    #[error("decoding failed: {0}")]
    DecodingFailed(String),
}

/// Supported codec types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodecType {
    /// H.264 (AVC) - hardware only
    H264,
    /// H.265 (HEVC) - hardware only
    H265,
    /// AV1 - software fallback available
    Av1,
}

/// One compressed access unit and its presentation timestamp.
///
/// Keeping timing attached to the bytes prevents platform decoders from
/// silently inventing timestamps, which breaks B-frame reordering and A/V sync.
#[derive(Debug, Clone, Copy)]
pub struct DecodePacket<'a> {
    data: &'a [u8],
    presentation_time: Duration,
}

impl<'a> DecodePacket<'a> {
    /// Creates a compressed access unit with deterministic media timing.
    #[must_use]
    pub const fn new(data: &'a [u8], presentation_time: Duration) -> Self {
        Self {
            data,
            presentation_time,
        }
    }

    /// Returns the compressed access-unit bytes.
    #[must_use]
    pub const fn data(self) -> &'a [u8] {
        self.data
    }

    /// Returns the intended presentation timestamp.
    #[must_use]
    pub const fn presentation_time(self) -> Duration {
        self.presentation_time
    }
}

/// Frame info returned when decoding into a mapped buffer.
///
/// Use this with [`Decoder::decode_into`] to locate copied planes in a caller buffer.
#[derive(Debug, Clone, Copy)]
pub struct FrameInfo {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Presentation timestamp.
    pub timestamp: std::time::Duration,
    /// Offset in buffer for Y plane data.
    pub y_offset: usize,
    /// Offset in buffer for UV plane data.
    pub uv_offset: usize,
    /// Total bytes used for this frame (Y + UV).
    pub total_bytes: usize,
}

/// Streaming iterator over decoded frames.
///
/// Created by [`Decoder::decode`]. Yields frames one at a time.
pub struct DecodeStream {
    inner: DecodeStreamInner,
}

enum DecodeStreamInner {
    /// Successful decode - yields frames from the iterator.
    Frames(IntoIter<DecodedFrame>),
    /// Decode error - yields the error once, then empty.
    Error(Option<CodecError>),
}

impl Iterator for DecodeStream {
    type Item = Result<DecodedFrame, CodecError>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            DecodeStreamInner::Frames(iter) => iter.next().map(Ok),
            DecodeStreamInner::Error(err) => err.take().map(Err),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.inner {
            DecodeStreamInner::Frames(iter) => iter.size_hint(),
            DecodeStreamInner::Error(Some(_)) => (1, Some(1)),
            DecodeStreamInner::Error(None) => (0, Some(0)),
        }
    }
}

impl std::fmt::Debug for DecodeStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodeStream").finish_non_exhaustive()
    }
}

/// Streaming iterator over frame info when decoding into a buffer.
///
/// Created by [`Decoder::decode_into`]. Yields frame info one at a time.
pub struct DecodeIntoStream {
    inner: DecodeIntoStreamInner,
}

enum DecodeIntoStreamInner {
    /// Successful decode - yields frame infos from the iterator.
    Infos(IntoIter<FrameInfo>),
    /// Decode error - yields the error once, then empty.
    Error(Option<CodecError>),
}

impl Iterator for DecodeIntoStream {
    type Item = Result<FrameInfo, CodecError>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            DecodeIntoStreamInner::Infos(iter) => iter.next().map(Ok),
            DecodeIntoStreamInner::Error(err) => err.take().map(Err),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.inner {
            DecodeIntoStreamInner::Infos(iter) => iter.size_hint(),
            DecodeIntoStreamInner::Error(Some(_)) => (1, Some(1)),
            DecodeIntoStreamInner::Error(None) => (0, Some(0)),
        }
    }
}

impl std::fmt::Debug for DecodeIntoStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodeIntoStream").finish_non_exhaustive()
    }
}

/// Configuration for opening a [`Decoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecoderConfig<'a> {
    pub(crate) codec: CodecType,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) codec_config: Option<&'a [u8]>,
    pub(crate) real_time: bool,
}

impl<'a> DecoderConfig<'a> {
    /// Creates a decoder configuration for `codec` and coded `width` x `height` dimensions.
    #[must_use]
    pub const fn new(codec: CodecType, width: u32, height: u32) -> Self {
        Self {
            codec,
            width,
            height,
            codec_config: None,
            real_time: false,
        }
    }

    /// Supplies codec-specific configuration bytes (`avcC` for H.264, `hvcC` for H.265).
    #[must_use]
    pub const fn codec_config(mut self, bytes: &'a [u8]) -> Self {
        self.codec_config = Some(bytes);
        self
    }

    /// Requests real-time, hardware-prioritized decoding when `real_time` is `true`.
    #[must_use]
    pub const fn real_time(mut self, real_time: bool) -> Self {
        self.real_time = real_time;
        self
    }

    /// Returns the configured codec.
    #[must_use]
    pub const fn codec(&self) -> CodecType {
        self.codec
    }

    /// Returns the coded frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the coded frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns the configured codec-specific bytes (`avcC`/`hvcC`), if set.
    #[must_use]
    pub const fn config_bytes(&self) -> Option<&'a [u8]> {
        self.codec_config
    }

    /// Returns whether real-time decoding was requested.
    #[must_use]
    pub const fn is_real_time(&self) -> bool {
        self.real_time
    }
}

/// Unified video decoder with automatic hardware/software selection.
///
/// Tries hardware acceleration first, falls back to software if unavailable.
/// No GPU device is required until a decoded frame is uploaded to one.
pub struct Decoder {
    inner: DecoderInner,
}

enum DecoderInner {
    #[cfg(target_arch = "wasm32")]
    Unsupported,
    #[cfg(waterkit_hw_codec_apple)]
    Apple(sys::apple::AppleDecoder),
    #[cfg(waterkit_hw_codec_android)]
    Android(sys::android::AndroidDecoder),
    #[cfg(waterkit_hw_codec_windows)]
    Windows(sys::windows::WindowsDecoder),
    #[cfg(waterkit_av1_software)]
    Av1(software::av1::Av1Decoder),
}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder").finish_non_exhaustive()
    }
}

impl Decoder {
    /// Open a video decoder with the given [`DecoderConfig`].
    ///
    /// For H.264/H.265, [`DecoderConfig::codec_config`] should carry the `avcC`/`hvcC`
    /// atom. For AV1, codec configuration is read from the bitstream and may be omitted.
    ///
    /// No GPU device is required - decoded frames can be converted to GPU textures
    /// later when the `gpu` feature is enabled.
    ///
    /// # Errors
    ///
    /// Returns an error if no suitable decoder is available or initialization fails.
    pub fn open(config: DecoderConfig<'_>) -> Result<Self, CodecError> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = DecoderInner::Unsupported;
            Err(CodecError::Unsupported(format!(
                "{:?} decoding is not supported by waterkit-codec on WebAssembly",
                config.codec
            )))
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            match config.codec {
                #[cfg(waterkit_hw_codec_apple)]
                CodecType::H264 | CodecType::H265 => Ok(Self {
                    inner: sys::apple::open_decoder(&config)?,
                }),

                #[cfg(waterkit_hw_codec_android)]
                CodecType::H264 | CodecType::H265 => Ok(Self {
                    inner: sys::android::open_decoder(&config)?,
                }),

                #[cfg(waterkit_hw_codec_windows)]
                CodecType::H264 | CodecType::H265 => Ok(Self {
                    inner: sys::windows::open_decoder(&config)?,
                }),

                #[cfg(not(waterkit_hw_codec))]
                CodecType::H264 | CodecType::H265 => Err(CodecError::Unsupported(format!(
                    "{:?} hardware decoding not available on this platform",
                    config.codec
                ))),

                #[cfg(waterkit_av1_software)]
                CodecType::Av1 => Ok(Self {
                    inner: DecoderInner::Av1(software::av1::Av1Decoder::new(
                        config.is_real_time(),
                    )?),
                }),

                #[cfg(not(waterkit_av1_software))]
                CodecType::Av1 => Err(CodecError::Unsupported(
                    "AV1 software decoding not available on this platform".into(),
                )),
            }
        }
    }

    /// Decode compressed video data.
    ///
    /// Returns a streaming iterator yielding decoded frames as opaque [`DecodedFrame`] types.
    /// With the `gpu` feature, convert them to GPU textures on your device;
    /// otherwise read them out with [`DecodedFrame::copy_to_buffer`].
    pub fn decode(&mut self, packet: DecodePacket<'_>) -> DecodeStream {
        let result = self.decode_inner(packet);
        match result {
            Ok(frames) => DecodeStream {
                inner: DecodeStreamInner::Frames(frames.into_iter()),
            },
            Err(e) => DecodeStream {
                inner: DecodeStreamInner::Error(Some(e)),
            },
        }
    }

    #[cfg(not(waterkit_any_codec))]
    fn decode_inner(&self, packet: DecodePacket<'_>) -> Result<Vec<DecodedFrame>, CodecError> {
        let _ = packet;
        match self.inner {
            #[cfg(target_arch = "wasm32")]
            DecoderInner::Unsupported => Err(CodecError::Unsupported(String::from(
                "video decoding is not supported by waterkit-codec on WebAssembly",
            ))),
        }
    }

    #[cfg(waterkit_any_codec)]
    fn decode_inner(&mut self, packet: DecodePacket<'_>) -> Result<Vec<DecodedFrame>, CodecError> {
        match self.inner {
            #[cfg(waterkit_hw_codec_apple)]
            DecoderInner::Apple(ref mut dec) => Ok(dec
                .decode_to_iosurface(packet)?
                .iter()
                .map(DecodedFrame::from_iosurface)
                .collect()),

            #[cfg(waterkit_hw_codec_android)]
            DecoderInner::Android(ref mut dec) => {
                let android_frames = dec.decode(packet)?;
                let mut frames = Vec::with_capacity(android_frames.len());
                for android_frame in android_frames {
                    let frame = DecodedFrame::from_biplanar_data(
                        android_frame.data,
                        android_frame.width,
                        android_frame.height,
                        android_frame.timestamp_ns,
                        android_frame.layout,
                        None,
                    );
                    frames.push(frame);
                }
                Ok(frames)
            }

            #[cfg(waterkit_hw_codec_windows)]
            DecoderInner::Windows(ref mut dec) => {
                let windows_frames = dec.decode(packet)?;
                let mut frames = Vec::with_capacity(windows_frames.len());
                for windows_frame in windows_frames {
                    let frame = DecodedFrame::from_biplanar_data(
                        windows_frame.data,
                        windows_frame.width,
                        windows_frame.height,
                        windows_frame.timestamp_ns,
                        windows_frame.layout,
                        None,
                    );
                    frames.push(frame);
                }
                Ok(frames)
            }

            #[cfg(waterkit_av1_software)]
            DecoderInner::Av1(ref mut dec) => {
                let cpu_frames = dec.decode(packet)?;
                let mut frames = Vec::with_capacity(cpu_frames.len());
                for cpu_frame in cpu_frames {
                    #[cfg(all(
                        not(any(target_os = "android", target_arch = "wasm32")),
                        any(test, not(target_vendor = "apple"))
                    ))]
                    let color = Some(cpu_frame.color);
                    #[cfg(not(all(
                        not(any(target_os = "android", target_arch = "wasm32")),
                        any(test, not(target_vendor = "apple"))
                    )))]
                    let color = None;
                    let frame = DecodedFrame::from_biplanar_data(
                        cpu_frame.data,
                        cpu_frame.width,
                        cpu_frame.height,
                        cpu_frame.timestamp_ns,
                        cpu_frame.layout,
                        color,
                    );
                    frames.push(frame);
                }
                Ok(frames)
            }
        }
    }

    /// Signals end of stream and yields every delayed decoder output frame.
    ///
    /// A decoder must be rebuilt before submitting more packets after this call.
    pub fn drain(&mut self) -> DecodeStream {
        match self.drain_inner() {
            Ok(frames) => DecodeStream {
                inner: DecodeStreamInner::Frames(frames.into_iter()),
            },
            Err(error) => DecodeStream {
                inner: DecodeStreamInner::Error(Some(error)),
            },
        }
    }

    #[cfg(not(waterkit_any_codec))]
    fn drain_inner(&self) -> Result<Vec<DecodedFrame>, CodecError> {
        match self.inner {
            #[cfg(target_arch = "wasm32")]
            DecoderInner::Unsupported => Err(CodecError::Unsupported(String::from(
                "video decoding is not supported by waterkit-codec on WebAssembly",
            ))),
        }
    }

    #[cfg(waterkit_any_codec)]
    fn drain_inner(&mut self) -> Result<Vec<DecodedFrame>, CodecError> {
        match self.inner {
            #[cfg(waterkit_hw_codec_apple)]
            DecoderInner::Apple(ref mut decoder) => Ok(decoder
                .drain()?
                .iter()
                .map(DecodedFrame::from_iosurface)
                .collect()),
            #[cfg(waterkit_hw_codec_android)]
            DecoderInner::Android(ref mut decoder) => Ok(decoder
                .drain()?
                .into_iter()
                .map(|frame| {
                    DecodedFrame::from_biplanar_data(
                        frame.data,
                        frame.width,
                        frame.height,
                        frame.timestamp_ns,
                        frame.layout,
                        None,
                    )
                })
                .collect()),
            #[cfg(waterkit_hw_codec_windows)]
            DecoderInner::Windows(ref mut decoder) => Ok(decoder
                .drain()?
                .into_iter()
                .map(|frame| {
                    DecodedFrame::from_biplanar_data(
                        frame.data,
                        frame.width,
                        frame.height,
                        frame.timestamp_ns,
                        frame.layout,
                        None,
                    )
                })
                .collect()),
            #[cfg(waterkit_av1_software)]
            DecoderInner::Av1(ref mut decoder) => Ok(decoder
                .drain()?
                .into_iter()
                .map(|frame| {
                    #[cfg(all(
                        not(any(target_os = "android", target_arch = "wasm32")),
                        any(test, not(target_vendor = "apple"))
                    ))]
                    let color = Some(frame.color);
                    #[cfg(not(all(
                        not(any(target_os = "android", target_arch = "wasm32")),
                        any(test, not(target_vendor = "apple"))
                    )))]
                    let color = None;
                    DecodedFrame::from_biplanar_data(
                        frame.data,
                        frame.width,
                        frame.height,
                        frame.timestamp_ns,
                        frame.layout,
                        color,
                    )
                })
                .collect()),
        }
    }

    /// Decode compressed video data directly into a provided buffer.
    ///
    /// The buffer may be a mapped wgpu buffer slice. Native decoder storage is
    /// copied into it, and the returned frame info locates each plane.
    pub fn decode_into(&mut self, packet: DecodePacket<'_>, output: &mut [u8]) -> DecodeIntoStream {
        let result = self.decode_into_inner(packet, output);
        match result {
            Ok(infos) => DecodeIntoStream {
                inner: DecodeIntoStreamInner::Infos(infos.into_iter()),
            },
            Err(e) => DecodeIntoStream {
                inner: DecodeIntoStreamInner::Error(Some(e)),
            },
        }
    }

    #[cfg(not(waterkit_any_codec))]
    fn decode_into_inner(
        &self,
        packet: DecodePacket<'_>,
        output: &mut [u8],
    ) -> Result<Vec<FrameInfo>, CodecError> {
        let _ = (packet, output);
        match self.inner {
            #[cfg(target_arch = "wasm32")]
            DecoderInner::Unsupported => Err(CodecError::Unsupported(String::from(
                "video decoding is not supported by waterkit-codec on WebAssembly",
            ))),
        }
    }

    #[cfg(waterkit_any_codec)]
    fn decode_into_inner(
        &mut self,
        packet: DecodePacket<'_>,
        output: &mut [u8],
    ) -> Result<Vec<FrameInfo>, CodecError> {
        match self.inner {
            #[cfg(waterkit_hw_codec_apple)]
            DecoderInner::Apple(ref mut dec) => {
                let surfaces = dec.decode_to_iosurface(packet)?;
                let mut infos = Vec::with_capacity(surfaces.len());
                let mut offset = 0;

                for surface in &surfaces {
                    let width = surface.width;
                    let height = surface.height;
                    let y_size = surface.layout.bytes_per_row(width) * height as usize;
                    let total_bytes = surface.layout.packed_len(width, height);

                    if offset + total_bytes > output.len() {
                        return Err(CodecError::DecodingFailed(format!(
                            "buffer too small: need {total_bytes} more bytes at offset {offset}"
                        )));
                    }

                    // Copy IOSurface to buffer using DecodedFrame helper
                    let frame = DecodedFrame::from_iosurface(surface);
                    frame.copy_to_buffer(&mut output[offset..offset + total_bytes]);

                    infos.push(FrameInfo {
                        width,
                        height,
                        timestamp: std::time::Duration::from_nanos(surface.timestamp_ns),
                        y_offset: offset,
                        uv_offset: offset + y_size,
                        total_bytes,
                    });

                    offset += total_bytes;
                }

                Ok(infos)
            }

            #[cfg(waterkit_hw_codec_android)]
            DecoderInner::Android(ref mut dec) => {
                let android_frames = dec.decode(packet)?;
                copy_frames_to_buffer(
                    android_frames
                        .into_iter()
                        .map(|f| (f.data, f.width, f.height, f.timestamp_ns, f.layout)),
                    output,
                )
            }

            #[cfg(waterkit_hw_codec_windows)]
            DecoderInner::Windows(ref mut dec) => {
                let windows_frames = dec.decode(packet)?;
                copy_frames_to_buffer(
                    windows_frames
                        .into_iter()
                        .map(|f| (f.data, f.width, f.height, f.timestamp_ns, f.layout)),
                    output,
                )
            }

            #[cfg(waterkit_av1_software)]
            DecoderInner::Av1(ref mut dec) => {
                let cpu_frames = dec.decode(packet)?;
                copy_frames_to_buffer(
                    cpu_frames
                        .into_iter()
                        .map(|f| (f.data, f.width, f.height, f.timestamp_ns, f.layout)),
                    output,
                )
            }
        }
    }
}

/// Helper to copy decoded frames to an output buffer.
#[cfg(waterkit_software_frames)]
fn copy_frames_to_buffer(
    frames: impl Iterator<Item = (Vec<u8>, u32, u32, u64, DecodedPixelLayout)>,
    output: &mut [u8],
) -> Result<Vec<FrameInfo>, CodecError> {
    let mut infos = Vec::new();
    let mut offset = 0;

    for (data, width, height, timestamp_ns, layout) in frames {
        let y_size = layout.bytes_per_row(width) * height as usize;
        let total_bytes = data.len();

        if offset + total_bytes > output.len() {
            return Err(CodecError::DecodingFailed(format!(
                "buffer too small: need {total_bytes} more bytes at offset {offset}"
            )));
        }

        output[offset..offset + total_bytes].copy_from_slice(&data);

        infos.push(FrameInfo {
            width,
            height,
            timestamp: std::time::Duration::from_nanos(timestamp_ns),
            y_offset: offset,
            uv_offset: offset + y_size,
            total_bytes,
        });

        offset += total_bytes;
    }

    Ok(infos)
}

/// Input pixel format submitted to an [`Encoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum InputPixelFormat {
    /// 8-bit bi-planar 4:2:0 YUV (`NV12`).
    #[default]
    Nv12,
    /// 10-bit bi-planar 4:2:0 YUV in 16-bit little-endian lanes (`P010`).
    P010,
}

/// Latency and rate-control profile for an [`Encoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum LatencyMode {
    /// Compression-first encoding for offline jobs (balanced presets, non-realtime).
    Quality,
    /// Fast live capture and recording with periodic keyframes for seekable containers.
    #[default]
    Realtime,
    /// Interactive ultra-low-latency streaming with no frame reordering and endless GOP
    /// unless [`EncoderConfig::keyframe_interval`] is explicitly configured.
    LowLatency,
}

/// Configuration for opening an [`Encoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub(crate) codec: CodecType,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixel_format: InputPixelFormat,
    pub(crate) color: VideoColorInfo,
    pub(crate) latency_mode: LatencyMode,
    pub(crate) bitrate: Option<u64>,
    pub(crate) frame_rate: Option<u32>,
    pub(crate) keyframe_interval: Option<u32>,
    pub(crate) enable_ltr: bool,
}

impl EncoderConfig {
    /// Creates an encoder configuration with default [`InputPixelFormat::Nv12`],
    /// [`LatencyMode::Realtime`], and BT.709 limited-range SDR colorimetry.
    #[must_use]
    pub const fn new(codec: CodecType, width: u32, height: u32) -> Self {
        Self {
            codec,
            width,
            height,
            pixel_format: InputPixelFormat::Nv12,
            color: VideoColorInfo {
                matrix: MatrixCoefficients::Bt709,
                primaries: ColorPrimaries::Bt709,
                transfer: TransferFunction::Sdr,
                range: ColorRange::Limited,
                content_light_level: None,
                dolby_vision: false,
            },
            latency_mode: LatencyMode::Realtime,
            bitrate: None,
            frame_rate: None,
            keyframe_interval: None,
            enable_ltr: false,
        }
    }

    /// Selects the input pixel format expected by the encoder.
    #[must_use]
    pub const fn pixel_format(mut self, format: InputPixelFormat) -> Self {
        self.pixel_format = format;
        self
    }

    /// Sets the colorimetry signaled on the encoded bitstream and expected on input frames.
    #[must_use]
    pub const fn color(mut self, color: VideoColorInfo) -> Self {
        self.color = color;
        self
    }

    /// Sets the latency and rate-control mode.
    #[must_use]
    pub const fn latency_mode(mut self, mode: LatencyMode) -> Self {
        self.latency_mode = mode;
        self
    }

    /// Sets the target average bitrate in bits per second.
    #[must_use]
    pub const fn bitrate(mut self, bits_per_second: u64) -> Self {
        self.bitrate = Some(bits_per_second);
        self
    }

    /// Sets the expected input frame rate in frames per second.
    #[must_use]
    pub const fn frame_rate(mut self, fps: u32) -> Self {
        self.frame_rate = Some(fps);
        self
    }

    /// Sets the maximum interval between keyframes in frames.
    #[must_use]
    pub const fn keyframe_interval(mut self, frames: u32) -> Self {
        self.keyframe_interval = Some(frames);
        self
    }

    /// Enables long-term reference (LTR) frames when supported by the backend.
    #[must_use]
    pub const fn enable_ltr(mut self, enable: bool) -> Self {
        self.enable_ltr = enable;
        self
    }

    /// Returns the configured codec.
    #[must_use]
    pub const fn codec(&self) -> CodecType {
        self.codec
    }

    /// Returns the coded frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the coded frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns the configured input pixel format.
    #[must_use]
    pub const fn input_pixel_format(&self) -> InputPixelFormat {
        self.pixel_format
    }

    /// Returns the configured input and output colorimetry.
    #[must_use]
    pub const fn color_info(&self) -> VideoColorInfo {
        self.color
    }

    /// Returns the configured latency mode.
    #[must_use]
    pub const fn latency(&self) -> LatencyMode {
        self.latency_mode
    }

    /// Returns the configured target average bitrate in bits per second, if set.
    #[must_use]
    pub const fn target_bitrate(&self) -> Option<u64> {
        self.bitrate
    }

    /// Returns the configured expected frame rate in frames per second, if set.
    #[must_use]
    pub const fn target_frame_rate(&self) -> Option<u32> {
        self.frame_rate
    }

    /// Returns the configured maximum keyframe interval in frames, if set.
    #[must_use]
    pub const fn max_keyframe_interval(&self) -> Option<u32> {
        self.keyframe_interval
    }

    /// Returns whether long-term reference frames were requested.
    #[must_use]
    pub const fn ltr_enabled(&self) -> bool {
        self.enable_ltr
    }
}

/// Per-frame options submitted with an input frame to [`Encoder`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeFrameOptions {
    /// Presentation timestamp for this frame, or `None` to synthesize one from
    /// the frame counter and configured frame rate (defaulting to 30 fps).
    pub pts: Option<Duration>,
    /// Frame duration, or `None` to synthesize one from the configured frame rate
    /// (defaulting to 30 fps).
    pub duration: Option<Duration>,
    /// Requests that this frame be encoded as an immediate keyframe (sync sample).
    pub force_keyframe: bool,
}

/// One encoded video access unit produced by [`Encoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPacket {
    /// Compressed bitstream bytes for this access unit.
    pub data: Vec<u8>,
    /// Whether this access unit is a random-access keyframe (sync sample).
    pub is_keyframe: bool,
    /// Presentation timestamp of this access unit.
    pub pts: Duration,
    /// Decode timestamp of this access unit.
    pub dts: Duration,
}

/// Unified video encoder with automatic hardware/software selection.
pub struct Encoder {
    inner: EncoderInner,
}

enum EncoderInner {
    #[cfg(target_arch = "wasm32")]
    Unsupported,
    #[cfg(waterkit_hw_codec_apple)]
    Apple(sys::apple::AppleEncoder),
    #[cfg(waterkit_hw_codec_android)]
    Android(sys::android::AndroidEncoder),
    #[cfg(waterkit_hw_codec_windows)]
    Windows(sys::windows::WindowsEncoder),
    #[cfg(waterkit_av1_software_encode)]
    Av1(Box<software::av1::Av1Encoder>),
}

impl std::fmt::Debug for Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Encoder").finish_non_exhaustive()
    }
}

impl Encoder {
    /// Open a video encoder with the given [`EncoderConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::InitializationFailed`] for invalid configuration values or
    /// platform initialization failure, or [`CodecError::Unsupported`] if the requested
    /// codec, pixel format, or feature is unavailable on this platform.
    pub fn open(config: EncoderConfig) -> Result<Self, CodecError> {
        if config.width == 0 || config.height == 0 {
            return Err(CodecError::InitializationFailed(
                "encoder width and height must be non-zero".into(),
            ));
        }
        if config.bitrate == Some(0) {
            return Err(CodecError::InitializationFailed(
                "encoder bitrate must be non-zero".into(),
            ));
        }
        if config.frame_rate == Some(0) {
            return Err(CodecError::InitializationFailed(
                "encoder frame_rate must be non-zero".into(),
            ));
        }
        if config.keyframe_interval == Some(0) {
            return Err(CodecError::InitializationFailed(
                "encoder keyframe_interval must be non-zero".into(),
            ));
        }

        #[cfg(target_arch = "wasm32")]
        {
            let _ = EncoderInner::Unsupported;
            Err(CodecError::Unsupported(format!(
                "{:?} encoding is not supported by waterkit-codec on WebAssembly",
                config.codec
            )))
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            if config.pixel_format == InputPixelFormat::P010 && config.codec != CodecType::H265 {
                return Err(CodecError::Unsupported(format!(
                    "10-bit P010 hardware encoding requires H.265, not {:?}",
                    config.codec
                )));
            }

            match config.codec {
                #[cfg(waterkit_hw_codec_apple)]
                CodecType::H264 | CodecType::H265 => Ok(Self {
                    inner: sys::apple::open_encoder(&config)?,
                }),

                #[cfg(waterkit_hw_codec_android)]
                CodecType::H264 | CodecType::H265 => Ok(Self {
                    inner: sys::android::open_encoder(&config)?,
                }),

                #[cfg(waterkit_hw_codec_windows)]
                CodecType::H264 | CodecType::H265 => Ok(Self {
                    inner: sys::windows::open_encoder(&config)?,
                }),

                #[cfg(not(waterkit_hw_codec))]
                CodecType::H264 | CodecType::H265 => Err(CodecError::Unsupported(format!(
                    "{:?} hardware encoding not available on this platform",
                    config.codec
                ))),

                #[cfg(waterkit_av1_software_encode)]
                CodecType::Av1 => Ok(Self {
                    inner: EncoderInner::Av1(Box::new(software::av1::Av1Encoder::new(&config)?)),
                }),

                #[cfg(not(waterkit_av1_software_encode))]
                CodecType::Av1 => Err(CodecError::Unsupported(
                    "AV1 software encoding not available on this platform".into(),
                )),
            }
        }
    }

    /// Dynamically updates the target average bitrate in bits per second without
    /// recreating the encoder session.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::Unsupported`] on backends that do not support live bitrate
    /// updates, or [`CodecError::EncodingFailed`] if the bitrate is zero or rejected.
    pub fn set_bitrate(&mut self, bits_per_second: u64) -> Result<(), CodecError> {
        if bits_per_second == 0 {
            return Err(CodecError::EncodingFailed(
                "encoder bitrate must be non-zero".into(),
            ));
        }

        #[cfg(not(any(
            target_arch = "wasm32",
            waterkit_hw_codec,
            waterkit_av1_software_encode
        )))]
        let _ = bits_per_second;

        match self.inner {
            #[cfg(target_arch = "wasm32")]
            EncoderInner::Unsupported => Err(CodecError::Unsupported(String::from(
                "video encoding is not supported by waterkit-codec on WebAssembly",
            ))),
            #[cfg(waterkit_hw_codec_apple)]
            EncoderInner::Apple(ref enc) => enc.set_bitrate(bits_per_second),
            #[cfg(waterkit_hw_codec_android)]
            EncoderInner::Android(ref enc) => enc.set_bitrate(bits_per_second),
            #[cfg(waterkit_hw_codec_windows)]
            EncoderInner::Windows(ref enc) => enc.set_bitrate(bits_per_second),
            #[cfg(waterkit_av1_software_encode)]
            EncoderInner::Av1(_) => Err(CodecError::Unsupported(
                "dynamic bitrate change is not supported by the AV1 encoder".into(),
            )),
        }
    }

    /// Encode a frame from tightly packed 8-bit NV12 data.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::EncodingFailed`] if the buffer size or configured pixel format
    /// does not match, or if encoding fails.
    pub fn encode_nv12(
        &mut self,
        data: &[u8],
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        #[cfg(not(any(
            target_arch = "wasm32",
            waterkit_hw_codec,
            waterkit_av1_software_encode
        )))]
        let _ = (data, opts);

        match self.inner {
            #[cfg(target_arch = "wasm32")]
            EncoderInner::Unsupported => {
                let _ = (data, opts);
                Err(CodecError::Unsupported(String::from(
                    "video encoding is not supported by waterkit-codec on WebAssembly",
                )))
            }
            #[cfg(waterkit_hw_codec_apple)]
            EncoderInner::Apple(ref mut enc) => enc.encode_nv12(data, opts),
            #[cfg(waterkit_hw_codec_android)]
            EncoderInner::Android(ref mut enc) => enc.encode_nv12(data, opts),
            #[cfg(waterkit_hw_codec_windows)]
            EncoderInner::Windows(ref mut enc) => enc.encode_nv12(data, opts),
            #[cfg(waterkit_av1_software_encode)]
            EncoderInner::Av1(ref mut enc) => enc.encode_nv12(data, opts),
        }
    }

    /// Encode a frame from tightly packed 10-bit P010 data (`width * height * 2` bytes Y plane
    /// followed by `width * (height / 2) * 2` bytes interleaved UV plane, little-endian
    /// 16-bit elements with 10-bit codes in the high bits).
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::Unsupported`] on backends without P010 support, or
    /// [`CodecError::EncodingFailed`] if the buffer size or configured pixel format does
    /// not match, or if encoding fails.
    pub fn encode_p010(
        &mut self,
        data: &[u8],
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        #[cfg(not(any(waterkit_hw_codec_apple, waterkit_hw_codec_windows)))]
        {
            let _ = (data, opts);
            Err(CodecError::Unsupported(String::from(
                "10-bit P010 hardware encoding is not available on this platform",
            )))
        }

        #[cfg(any(waterkit_hw_codec_apple, waterkit_hw_codec_windows))]
        match self.inner {
            #[cfg(waterkit_hw_codec_apple)]
            EncoderInner::Apple(ref mut enc) => enc.encode_p010(data, opts),
            #[cfg(waterkit_hw_codec_windows)]
            EncoderInner::Windows(ref mut enc) => enc.encode_p010(data, opts),
            #[cfg(waterkit_av1_software_encode)]
            EncoderInner::Av1(_) => Err(CodecError::Unsupported(
                "10-bit P010 encoding is not supported by the AV1 encoder".into(),
            )),
        }
    }

    /// Encode directly from a Core Video `CVPixelBuffer` (zero-copy, Apple only).
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::Unsupported`] for software encoders, or
    /// [`CodecError::EncodingFailed`] if `VideoToolbox` fails to encode the buffer.
    #[cfg(waterkit_hw_codec_apple)]
    pub fn encode_pixel_buffer(
        &mut self,
        buffer: &objc2_core_video::CVPixelBuffer,
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        match self.inner {
            EncoderInner::Apple(ref mut enc) => enc.encode_pixel_buffer(buffer, opts),
            #[cfg(waterkit_av1_software_encode)]
            EncoderInner::Av1(_) => Err(CodecError::Unsupported(
                "CVPixelBuffer encoding is not supported for AV1".into(),
            )),
        }
    }

    /// Encode directly from an `IOSurface` (zero-copy, Apple only).
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::Unsupported`] for software encoders, or
    /// [`CodecError::EncodingFailed`] if wrapping or encoding the surface fails.
    #[cfg(waterkit_hw_codec_apple)]
    pub fn encode_io_surface(
        &mut self,
        surface: &objc2_io_surface::IOSurfaceRef,
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        match self.inner {
            EncoderInner::Apple(ref mut enc) => enc.encode_io_surface(surface, opts),
            #[cfg(waterkit_av1_software_encode)]
            EncoderInner::Av1(_) => Err(CodecError::Unsupported(
                "IOSurface encoding is not supported for AV1".into(),
            )),
        }
    }

    /// Drain frames the encoder still holds after the last submitted frame.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::EncodingFailed`] when draining fails.
    #[cfg_attr(
        not(any(
            waterkit_hw_codec_apple,
            waterkit_hw_codec_windows,
            waterkit_av1_software_encode,
            target_arch = "wasm32"
        )),
        expect(
            clippy::missing_const_for_fn,
            reason = "only Apple, Windows, software AV1 and wasm32 arms are non-const; Android reduces to `Ok(Vec::new())`"
        )
    )]
    pub fn flush(&mut self) -> Result<Vec<EncodedPacket>, CodecError> {
        match self.inner {
            #[cfg(target_arch = "wasm32")]
            EncoderInner::Unsupported => Err(CodecError::Unsupported(String::from(
                "video encoding is not supported by waterkit-codec on WebAssembly",
            ))),
            #[cfg(waterkit_hw_codec_apple)]
            EncoderInner::Apple(ref mut enc) => enc.flush(),
            #[cfg(waterkit_hw_codec_android)]
            EncoderInner::Android(_) => Ok(Vec::new()),
            #[cfg(waterkit_hw_codec_windows)]
            EncoderInner::Windows(ref mut enc) => enc.drain(),
            #[cfg(waterkit_av1_software_encode)]
            EncoderInner::Av1(ref mut enc) => enc.flush(),
        }
    }

    /// Get codec configuration data (`avcC`/`hvcC`/`av1C` atom) if available.
    #[must_use]
    #[allow(
        clippy::missing_const_for_fn,
        reason = "non-const on backends that call through to a platform encoder; only the reduced build without a hardware backend is const-eligible"
    )]
    pub fn codec_config(&self) -> Option<Vec<u8>> {
        match self.inner {
            #[cfg(target_arch = "wasm32")]
            EncoderInner::Unsupported => None,
            #[cfg(waterkit_hw_codec_apple)]
            EncoderInner::Apple(ref enc) => enc.get_codec_config(),

            #[cfg(waterkit_hw_codec_android)]
            EncoderInner::Android(ref enc) => enc.get_codec_config(),

            #[cfg(waterkit_hw_codec_windows)]
            EncoderInner::Windows(ref enc) => enc.get_codec_config(),

            #[cfg(waterkit_av1_software_encode)]
            EncoderInner::Av1(ref enc) => Some(enc.codec_config()),
        }
    }
}

#[cfg(test)]
mod config_api_tests {
    use super::{CodecType, DecoderConfig, Encoder, EncoderConfig, InputPixelFormat, LatencyMode};
    use waterkit_video_core::VideoColorInfo;

    #[test]
    fn encoder_and_decoder_config_builders_and_getters() {
        let enc = EncoderConfig::new(CodecType::H265, 1920, 1080)
            .pixel_format(InputPixelFormat::P010)
            .color(VideoColorInfo::default())
            .latency_mode(LatencyMode::LowLatency)
            .bitrate(8_000_000)
            .frame_rate(60)
            .keyframe_interval(120)
            .enable_ltr(true);

        assert_eq!(enc.codec(), CodecType::H265);
        assert_eq!(enc.width(), 1920);
        assert_eq!(enc.height(), 1080);
        assert_eq!(enc.input_pixel_format(), InputPixelFormat::P010);
        assert_eq!(enc.color_info(), VideoColorInfo::default());
        assert_eq!(enc.latency(), LatencyMode::LowLatency);
        assert_eq!(enc.target_bitrate(), Some(8_000_000));
        assert_eq!(enc.target_frame_rate(), Some(60));
        assert_eq!(enc.max_keyframe_interval(), Some(120));
        assert!(enc.ltr_enabled());

        let bytes = [1u8, 2, 3];
        let dec = DecoderConfig::new(CodecType::H264, 1280, 720)
            .codec_config(&bytes)
            .real_time(true);
        assert_eq!(dec.codec(), CodecType::H264);
        assert_eq!(dec.width(), 1280);
        assert_eq!(dec.height(), 720);
        assert_eq!(dec.config_bytes(), Some(bytes.as_slice()));
        assert!(dec.is_real_time());
    }

    #[test]
    fn encoder_open_rejects_zero_parameters() {
        assert!(Encoder::open(EncoderConfig::new(CodecType::H265, 0, 1080)).is_err());
        assert!(Encoder::open(EncoderConfig::new(CodecType::H265, 1920, 0)).is_err());
        assert!(Encoder::open(EncoderConfig::new(CodecType::H265, 320, 240).bitrate(0)).is_err());
        assert!(
            Encoder::open(EncoderConfig::new(CodecType::H265, 320, 240).frame_rate(0)).is_err()
        );
        assert!(
            Encoder::open(EncoderConfig::new(CodecType::H265, 320, 240).keyframe_interval(0))
                .is_err()
        );
    }
}
