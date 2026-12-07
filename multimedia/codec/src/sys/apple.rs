//! Apple `VideoToolbox` hardware encoding and decoding.

use crate::{
    CodecError, DEFAULT_FRAME_RATE, DecodePacket, DecodedPixelLayout, DecoderConfig,
    EncodeFrameOptions, EncodedPacket, EncoderConfig, InputPixelFormat, LatencyMode,
    config::{decoded_pixel_layout, strip_box_header},
};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMSampleBuffer, CMSampleTimingInfo, CMTime, CMTimeFlags, kCMSampleAttachmentKey_NotSync,
    kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
};
use objc2_io_surface::IOSurfaceRef;
use objc2_video_toolbox::{
    VTCompressionSession, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTEncodeInfoFlags, VTSession, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_EnableLTR,
    kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_HDRMetadataInsertionMode,
    kVTCompressionPropertyKey_MaxKeyFrameInterval, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTCompressionPropertyKey_TransferFunction,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTDecompressionPropertyKey_RealTime,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTHDRMetadataInsertionMode_Auto,
    kVTProfileLevel_HEVC_Main10_AutoLevel,
    kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
    kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};
use std::ffi::c_void;
use std::fmt;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use waterkit_video_core::{
    ColorPrimaries, ColorRange, MatrixCoefficients, TransferFunction, VideoColorInfo,
};

/// Internal codec type for Apple implementations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecType {
    H264,
    H265,
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {}
#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {}
#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {}

unsafe extern "C" {
    static kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms: *const c_void;
    static kCFAllocatorDefault: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCVImageBufferColorPrimaries_ITU_R_709_2: &'static CFString;
    static kCVImageBufferColorPrimaries_SMPTE_C: &'static CFString;
    static kCVImageBufferColorPrimaries_ITU_R_2020: &'static CFString;
    static kCVImageBufferColorPrimaries_P3_D65: &'static CFString;
    static kCVImageBufferTransferFunction_ITU_R_709_2: &'static CFString;
    static kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ: &'static CFString;
    static kCVImageBufferTransferFunction_ITU_R_2100_HLG: &'static CFString;
    static kCVImageBufferYCbCrMatrix_ITU_R_601_4: &'static CFString;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: &'static CFString;
    static kCVImageBufferYCbCrMatrix_ITU_R_2020: &'static CFString;

    fn CMSampleBufferGetFormatDescription(sbuf: *mut CMSampleBuffer) -> *const c_void;
    fn CMFormatDescriptionGetExtension(desc: *const c_void, key: *const c_void) -> *const c_void;

    fn CFDictionaryGetValue(theDict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFDataGetBytePtr(theData: *const c_void) -> *const u8;
    fn CFDataGetLength(theData: *const c_void) -> isize;

    fn CFStringCreateWithCString(
        alloc: *const c_void,
        cStr: *const i8,
        encoding: u32,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);

    fn CMVideoFormatDescriptionCreate(
        allocator: *const c_void,
        codec_type: u32,
        width: i32,
        height: i32,
        extensions: *const c_void,
        format_description_out: *mut *const c_void,
    ) -> i32;

    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        numValues: isize,
        keyCallBacks: *const c_void,
        valueCallBacks: *const c_void,
    ) -> *const c_void;

    fn CFDataCreate(allocator: *const c_void, bytes: *const u8, length: isize) -> *const c_void;

    fn VTDecompressionSessionCreate(
        allocator: *const c_void,
        format_description: *const c_void,
        decoder_specification: *const c_void,
        image_buffer_attributes: *const c_void,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut *mut c_void,
    ) -> i32;

    fn VTDecompressionSessionDecodeFrame(
        session: *mut c_void,
        sample_buffer: *mut CMSampleBuffer,
        flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> i32;

    fn VTDecompressionSessionWaitForAsynchronousFrames(session: *mut c_void) -> i32;
    fn VTDecompressionSessionFinishDelayedFrames(session: *mut c_void) -> i32;
    fn VTDecompressionSessionInvalidate(session: *mut c_void);

    fn CMSampleBufferCreate(
        allocator: *const c_void,
        data_buffer: *const c_void,
        data_ready: u8,
        make_data_ready_callback: *const c_void,
        make_data_ready_ref_con: *mut c_void,
        format_description: *const c_void,
        sample_count: isize,
        sample_timing_entry_count: isize,
        sample_timing_array: *const c_void,
        sample_size_entry_count: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut *mut CMSampleBuffer,
    ) -> i32;

    fn CMBlockBufferCreateWithMemoryBlock(
        structureAllocator: *const c_void,
        memoryBlock: *mut c_void,
        blockLength: usize,
        blockAllocator: *const c_void,
        customBlockSource: *const c_void,
        offsetToData: usize,
        dataLength: usize,
        flags: u32,
        blockBufferOut: *mut *const c_void,
    ) -> i32;

    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        videoDesc: *const c_void,
        parameterSetIndex: usize,
        parameterSetPointerOut: *mut *const u8,
        parameterSetSizeOut: *mut usize,
        parameterSetCountOut: *mut usize,
        nalUnitHeaderLengthOut: *mut i32,
    ) -> i32;

    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        videoDesc: *const c_void,
        parameterSetIndex: usize,
        parameterSetPointerOut: *mut *const u8,
        parameterSetSizeOut: *mut usize,
        parameterSetCountOut: *mut usize,
        nalUnitHeaderLengthOut: *mut i32,
    ) -> i32;

    fn CVPixelBufferCreateWithIOSurface(
        allocator: *const c_void,
        surface: *const c_void,
        pixel_buffer_attributes: *const c_void,
        pixel_buffer_out: *mut *mut CVPixelBuffer,
    ) -> i32;

    fn CVPixelBufferGetIOSurface(pixelBuffer: *const CVPixelBuffer) -> *const IOSurfaceRef;

    fn CFNumberCreate(
        allocator: *const c_void,
        theType: i32,
        valuePtr: *const c_void,
    ) -> *const c_void;

    fn CMBlockBufferReplaceDataBytes(
        sourceBytes: *const c_void,
        destinationBuffer: *const c_void,
        offsetIntoDestination: usize,
        dataLength: usize,
    ) -> i32;
}

const fn invalid_cm_time() -> CMTime {
    CMTime {
        value: 0,
        timescale: 0,
        flags: CMTimeFlags(0),
        epoch: 0,
    }
}

fn duration_to_cm_time(duration: Duration) -> Result<CMTime, CodecError> {
    let nanos = i64::try_from(duration.as_nanos())
        .map_err(|_| CodecError::EncodingFailed("timestamp or duration exceeds CMTime".into()))?;
    Ok(CMTime {
        value: nanos,
        timescale: 1_000_000_000,
        flags: CMTimeFlags::Valid,
        epoch: 0,
    })
}

fn cm_time_to_timestamp_ns(time: CMTime) -> Option<u64> {
    if !time.flags.contains(CMTimeFlags::Valid) {
        return None;
    }
    let value = u128::try_from(time.value).ok()?;
    let timescale = u128::try_from(time.timescale).ok()?;
    if timescale == 0 {
        return None;
    }
    let nanoseconds = value.checked_mul(1_000_000_000)? / timescale;
    u64::try_from(nanoseconds).ok()
}

fn set_session_property(
    session: &VTSession,
    key: &CFString,
    value: &CFType,
    label: &str,
) -> Result<(), CodecError> {
    let status = unsafe { VTSessionSetProperty(session, key, Some(value)) };
    if status != 0 {
        return Err(CodecError::InitializationFailed(format!(
            "VTSessionSetProperty {label} failed: {status}"
        )));
    }
    Ok(())
}

fn set_session_average_bitrate(
    session: &VTSession,
    bits_per_second: u64,
    as_encoding_error: bool,
) -> Result<(), CodecError> {
    let bitrate = i64::try_from(bits_per_second).map_err(|_| {
        let msg = "encoder bitrate exceeds i64".to_string();
        if as_encoding_error {
            CodecError::EncodingFailed(msg)
        } else {
            CodecError::InitializationFailed(msg)
        }
    })?;
    let number = CFNumber::new_i64(bitrate);
    let status = unsafe {
        VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_AverageBitRate,
            Some(number.as_ref()),
        )
    };
    if status != 0 {
        let msg = format!("VTSessionSetProperty AverageBitRate failed: {status}");
        return Err(if as_encoding_error {
            CodecError::EncodingFailed(msg)
        } else {
            CodecError::InitializationFailed(msg)
        });
    }
    Ok(())
}

/// Apple `VideoToolbox` hardware encoder.
pub struct AppleEncoder {
    session: CFRetained<VTCompressionSession>,
    context: Arc<EncoderContext>,
    width: u32,
    height: u32,
    frame_count: i64,
    frame_rate: u32,
    color: VideoColorInfo,
    pixel_layout: DecodedPixelLayout,
    latency_mode: LatencyMode,
}

// SAFETY: VTCompressionSession is thread-safe for serialized access through `&mut self`,
// and `Drop` invalidates the session before `context` is released.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for AppleEncoder {}

impl Drop for AppleEncoder {
    fn drop(&mut self) {
        unsafe {
            self.session.invalidate();
        }
    }
}

impl fmt::Debug for AppleEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppleEncoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("frame_count", &self.frame_count)
            .field("latency_mode", &self.latency_mode)
            .finish_non_exhaustive()
    }
}

struct EncoderContext {
    packets: Mutex<Vec<EncodedPacket>>,
    codec_config: Mutex<Option<Vec<u8>>>,
    last_error: Mutex<Option<i32>>,
    bit_depth_minus8: u8,
    codec: CodecType,
}

unsafe fn is_sample_keyframe(sample_buffer: &CMSampleBuffer) -> bool {
    let Some(attachments) = (unsafe { sample_buffer.sample_attachments_array(false) }) else {
        return true;
    };
    if attachments.count() == 0 {
        return true;
    }
    let dict_ptr = unsafe { attachments.value_at_index(0) };
    if dict_ptr.is_null() {
        return true;
    }
    let dict = unsafe { &*dict_ptr.cast::<CFDictionary>() };
    let not_sync_key: *const c_void =
        ptr::from_ref(unsafe { kCMSampleAttachmentKey_NotSync }).cast::<c_void>();
    let not_sync_val = unsafe { dict.value(not_sync_key) };
    if not_sync_val.is_null() {
        return true;
    }
    let not_sync_bool = unsafe { &*not_sync_val.cast::<CFBoolean>() };
    !not_sync_bool.value()
}

unsafe fn construct_hevc_config(
    format_desc: *const c_void,
    bit_depth_minus8: u8,
) -> Option<Vec<u8>> {
    let mut vps_list = Vec::new();
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();

    let mut index = 0;
    loop {
        let mut ptr: *const u8 = ptr::null();
        let mut size: usize = 0;
        let mut header_len: i32 = 0;

        let status = unsafe {
            CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                format_desc,
                index,
                &raw mut ptr,
                &raw mut size,
                ptr::null_mut(),
                &raw mut header_len,
            )
        };

        if status != 0 {
            break;
        }

        let data = unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec();
        if data.len() > 2 {
            let nal_type = (data[0] >> 1) & 0x3F;
            match nal_type {
                32 => vps_list.push(data),
                33 => sps_list.push(data),
                34 => pps_list.push(data),
                _ => {}
            }
        }

        index += 1;
    }

    if vps_list.is_empty() && sps_list.is_empty() && pps_list.is_empty() {
        return None;
    }

    // ISO/IEC 14496-15 HEVCDecoderConfigurationRecord (`hvcC`).
    let mut config = Vec::new();
    config.push(1); // configurationVersion

    if let Some(sps) = sps_list.first() {
        if sps.len() > 15 {
            let payload = &sps[2..];
            config.extend_from_slice(&payload[1..13]);
        } else {
            config.extend_from_slice(&[0; 12]);
        }
    } else {
        config.extend_from_slice(&[0; 12]);
    }

    config.push(0xF0); // reserved(4) + min_spatial_segmentation_idc(upper 4)
    config.push(0); // min_spatial_segmentation_idc(lower 8)
    config.push(0xFC); // reserved(6) + parallelismType(2)
    config.push(0xFC | 1); // reserved(6) + chromaFormat (4:2:0 = 1)
    config.push(0xF8 | (bit_depth_minus8 & 0x07)); // reserved(5) + bitDepthLumaMinus8(3)
    config.push(0xF8 | (bit_depth_minus8 & 0x07)); // reserved(5) + bitDepthChromaMinus8(3)
    config.push(0); // avgFrameRate (upper)
    config.push(0); // avgFrameRate (lower)
    config.push(0x83); // constantFrameRate=0, numTemporalLayers=0, temporalIdNested=1, lengthSizeMinusOne=3

    let num_arrays = u8::from(!vps_list.is_empty())
        + u8::from(!sps_list.is_empty())
        + u8::from(!pps_list.is_empty());
    config.push(num_arrays);

    let mut write_array = |nal_type: u8, list: &Vec<Vec<u8>>| {
        if list.is_empty() {
            return;
        }
        config.push(0x80 | (nal_type & 0x3F));
        let count = u16::try_from(list.len()).unwrap_or(0);
        config.push((count >> 8) as u8);
        config.push((count & 0xFF) as u8);

        for nal in list {
            let len = u16::try_from(nal.len()).unwrap_or(0);
            config.push((len >> 8) as u8);
            config.push((len & 0xFF) as u8);
            config.extend_from_slice(nal);
        }
    };

    write_array(32, &vps_list);
    write_array(33, &sps_list);
    write_array(34, &pps_list);

    Some(config)
}

unsafe fn construct_avc_config(format_desc: *const c_void) -> Option<Vec<u8>> {
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();

    let mut index = 0;
    loop {
        let mut ptr: *const u8 = ptr::null();
        let mut size: usize = 0;
        let mut header_len: i32 = 0;

        let status = unsafe {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format_desc,
                index,
                &raw mut ptr,
                &raw mut size,
                ptr::null_mut(),
                &raw mut header_len,
            )
        };

        if status != 0 {
            break;
        }

        let data = unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec();
        if data.len() > 1 {
            let nal_type = data[0] & 0x1F;
            match nal_type {
                7 => sps_list.push(data),
                8 => pps_list.push(data),
                _ => {}
            }
        }
        index += 1;
    }

    if sps_list.is_empty() && pps_list.is_empty() {
        return None;
    }

    let mut config = Vec::new();
    config.push(1); // configurationVersion

    if let Some(sps) = sps_list.first() {
        if sps.len() > 3 {
            config.push(sps[1]);
            config.push(sps[2]);
            config.push(sps[3]);
        } else {
            config.extend_from_slice(&[0, 0, 0]);
        }
    } else {
        config.extend_from_slice(&[0, 0, 0]);
    }

    config.push(0xFF); // reserved(6) + lengthSizeMinusOne(3)
    config.push(0xE0 | (u8::try_from(sps_list.len()).unwrap_or(0) & 0x1F));
    for sps in &sps_list {
        let len = u16::try_from(sps.len()).unwrap_or(0);
        config.push((len >> 8) as u8);
        config.push((len & 0xFF) as u8);
        config.extend_from_slice(sps);
    }

    config.push(u8::try_from(pps_list.len()).unwrap_or(0));
    for pps in &pps_list {
        let len = u16::try_from(pps.len()).unwrap_or(0);
        config.push((len >> 8) as u8);
        config.push((len & 0xFF) as u8);
        config.extend_from_slice(pps);
    }

    Some(config)
}

unsafe fn extract_codec_config(
    sample_buffer: *mut CMSampleBuffer,
    codec: CodecType,
    bit_depth_minus8: u8,
) -> Option<Vec<u8>> {
    let format_desc = unsafe { CMSampleBufferGetFormatDescription(sample_buffer) };
    if format_desc.is_null() {
        return None;
    }

    let atoms_key = unsafe { kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms };
    let atoms = unsafe { CMFormatDescriptionGetExtension(format_desc, atoms_key) };
    if !atoms.is_null() {
        let (atom_name, min_len): (&[u8], isize) = match codec {
            CodecType::H265 => (b"hvcC\0", 21),
            CodecType::H264 => (b"avcC\0", 7),
        };
        let key_str = unsafe {
            CFStringCreateWithCString(
                kCFAllocatorDefault,
                atom_name.as_ptr().cast::<i8>(),
                0x0800_0100,
            )
        };
        if !key_str.is_null() {
            let atom_data = unsafe { CFDictionaryGetValue(atoms, key_str) };
            let extracted = if atom_data.is_null() {
                None
            } else {
                let len = unsafe { CFDataGetLength(atom_data) };
                let ptr = unsafe { CFDataGetBytePtr(atom_data) };
                if len >= min_len && !ptr.is_null() {
                    Some(unsafe { std::slice::from_raw_parts(ptr, len.cast_unsigned()) }.to_vec())
                } else {
                    tracing::debug!(len, ?codec, "ignored short codec configuration atom");
                    None
                }
            };
            unsafe { CFRelease(key_str) };
            if extracted.is_some() {
                return extracted;
            }
        }
    }

    match codec {
        CodecType::H265 => unsafe { construct_hevc_config(format_desc, bit_depth_minus8) },
        CodecType::H264 => unsafe { construct_avc_config(format_desc) },
    }
}

// C-callback for VideoToolbox - receives encoded access units.
unsafe extern "C-unwind" fn encode_callback(
    output_callback_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: i32,
    _info_flags: VTEncodeInfoFlags,
    sample_buffer: *mut CMSampleBuffer,
) {
    let context = unsafe { &*(output_callback_ref_con as *const EncoderContext) };

    if status != 0 {
        tracing::error!(status, "VTCompressionSession callback failed");
        if let Ok(mut err) = context.last_error.lock() {
            *err = Some(status);
        }
        return;
    }

    if sample_buffer.is_null() {
        return;
    }

    unsafe {
        let sample_buf_ref = &*sample_buffer;

        // Extract codec config on the first emitted sample.
        let need_config = context.codec_config.lock().is_ok_and(|lock| lock.is_none());
        if need_config
            && let Some(config) =
                extract_codec_config(sample_buffer, context.codec, context.bit_depth_minus8)
            && let Ok(mut lock) = context.codec_config.lock()
        {
            *lock = Some(config);
        }

        if let Some(data_buffer) = sample_buf_ref.data_buffer() {
            let data_len = data_buffer.data_length();
            if data_len > 0 {
                let mut encoded_data = vec![0u8; data_len];
                let dest_ptr = NonNull::new(encoded_data.as_mut_ptr().cast::<c_void>())
                    .expect("non-empty Vec has non-null pointer");
                let copy_status = data_buffer.copy_data_bytes(0, data_len, dest_ptr);
                if copy_status != 0 {
                    tracing::error!(copy_status, "CMBlockBuffer copy_data_bytes failed");
                    if let Ok(mut err) = context.last_error.lock() {
                        *err = Some(copy_status);
                    }
                    return;
                }

                let pts_cm = sample_buf_ref.presentation_time_stamp();
                let dts_cm = sample_buf_ref.decode_time_stamp();
                let pts =
                    cm_time_to_timestamp_ns(pts_cm).map_or(Duration::ZERO, Duration::from_nanos);
                let dts = if dts_cm.flags.contains(CMTimeFlags::Valid) {
                    if dts_cm.value < 0 {
                        Duration::ZERO
                    } else {
                        cm_time_to_timestamp_ns(dts_cm).map_or(pts, Duration::from_nanos)
                    }
                } else {
                    pts
                };
                let is_keyframe = is_sample_keyframe(sample_buf_ref);

                if let Ok(mut lock) = context.packets.lock() {
                    lock.push(EncodedPacket {
                        data: encoded_data,
                        is_keyframe,
                        pts,
                        dts,
                    });
                }
            }
        }
    }
}

impl AppleEncoder {
    /// Open an Apple `VideoToolbox` hardware encoder from [`EncoderConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::Unsupported`] for unsupported format combinations or
    /// [`CodecError::InitializationFailed`] if session creation or property setup fails.
    #[allow(clippy::too_many_lines)]
    pub fn open(config: &EncoderConfig) -> Result<Self, CodecError> {
        let codec = match config.codec {
            crate::CodecType::H264 => CodecType::H264,
            crate::CodecType::H265 => CodecType::H265,
            crate::CodecType::Av1 => {
                return Err(CodecError::Unsupported(
                    "AV1 is not handled by Apple VideoToolbox encoder".into(),
                ));
            }
        };
        let (pixel_layout, bit_depth_minus8) = match config.pixel_format {
            InputPixelFormat::Nv12 => (DecodedPixelLayout::Nv12, 0),
            InputPixelFormat::P010 => {
                if codec != CodecType::H265 {
                    return Err(CodecError::Unsupported(
                        "10-bit P010 hardware encoding requires H.265 (HEVC Main10)".into(),
                    ));
                }
                (DecodedPixelLayout::P010, 2)
            }
        };

        let codec_type = match codec {
            CodecType::H264 => kCMVideoCodecType_H264,
            CodecType::H265 => kCMVideoCodecType_HEVC,
        };

        let encoder_spec = if config.latency_mode == LatencyMode::LowLatency {
            let cf_true: &CFType = CFBoolean::new(true).as_ref();
            let keys = unsafe {
                [
                    kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
                    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
                ]
            };
            Some(CFDictionary::<CFString, CFType>::from_slices(
                &keys,
                &[cf_true, cf_true],
            ))
        } else {
            None
        };

        let context = Arc::new(EncoderContext {
            packets: Mutex::new(Vec::new()),
            codec_config: Mutex::new(None),
            last_error: Mutex::new(None),
            bit_depth_minus8,
            codec,
        });
        let context_ptr = Arc::as_ptr(&context) as *mut c_void;

        let mut session_ptr: *mut VTCompressionSession = ptr::null_mut();
        let status = unsafe {
            VTCompressionSession::create(
                None,
                config.width.cast_signed(),
                config.height.cast_signed(),
                codec_type,
                encoder_spec.as_deref().map(CFDictionary::as_opaque),
                None,
                None,
                Some(encode_callback),
                context_ptr,
                NonNull::from(&mut session_ptr),
            )
        };
        if status != 0 {
            return Err(CodecError::InitializationFailed(format!(
                "VTCompressionSessionCreate failed: {status}"
            )));
        }

        let session_nonnull = NonNull::new(session_ptr).ok_or_else(|| {
            CodecError::InitializationFailed("VTCompressionSessionCreate returned null".into())
        })?;
        // SAFETY: VTCompressionSessionCreate follows the CoreFoundation Create Rule (+1 retained).
        let session = unsafe { CFRetained::from_raw(session_nonnull) };
        let vt_session: &VTSession = session.as_ref();

        if pixel_layout == DecodedPixelLayout::P010 {
            unsafe {
                set_session_property(
                    vt_session,
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_HEVC_Main10_AutoLevel.as_ref(),
                    "HEVC Main10 ProfileLevel",
                )?;
                if matches!(
                    config.color.transfer,
                    TransferFunction::Pq | TransferFunction::Hlg
                ) {
                    set_session_property(
                        vt_session,
                        kVTCompressionPropertyKey_HDRMetadataInsertionMode,
                        kVTHDRMetadataInsertionMode_Auto.as_ref(),
                        "HDRMetadataInsertionMode",
                    )?;
                }
            }
        }

        set_video_toolbox_color(vt_session, config.color)?;

        let cf_true: &CFType = CFBoolean::new(true).as_ref();
        let cf_false: &CFType = CFBoolean::new(false).as_ref();
        match config.latency_mode {
            LatencyMode::LowLatency => unsafe {
                set_session_property(
                    vt_session,
                    kVTCompressionPropertyKey_RealTime,
                    cf_true,
                    "RealTime",
                )?;
                set_session_property(
                    vt_session,
                    kVTCompressionPropertyKey_AllowFrameReordering,
                    cf_false,
                    "AllowFrameReordering",
                )?;
            },
            LatencyMode::Realtime => unsafe {
                set_session_property(
                    vt_session,
                    kVTCompressionPropertyKey_RealTime,
                    cf_true,
                    "RealTime",
                )?;
            },
            LatencyMode::Quality => unsafe {
                set_session_property(
                    vt_session,
                    kVTCompressionPropertyKey_RealTime,
                    cf_false,
                    "RealTime",
                )?;
            },
        }

        if config.enable_ltr {
            unsafe {
                set_session_property(
                    vt_session,
                    kVTCompressionPropertyKey_EnableLTR,
                    cf_true,
                    "EnableLTR",
                )?;
            }
        }

        if let Some(bitrate) = config.bitrate {
            set_session_average_bitrate(vt_session, bitrate, false)?;
        }

        if let Some(fps) = config.frame_rate {
            let fps_num = CFNumber::new_f64(f64::from(fps));
            unsafe {
                set_session_property(
                    vt_session,
                    kVTCompressionPropertyKey_ExpectedFrameRate,
                    fps_num.as_ref(),
                    "ExpectedFrameRate",
                )?;
            }
        }

        if let Some(interval) = config.keyframe_interval {
            let interval_i32 = i32::try_from(interval).map_err(|_| {
                CodecError::InitializationFailed("keyframe_interval exceeds i32".into())
            })?;
            let interval_num = CFNumber::new_i32(interval_i32);
            unsafe {
                set_session_property(
                    vt_session,
                    kVTCompressionPropertyKey_MaxKeyFrameInterval,
                    interval_num.as_ref(),
                    "MaxKeyFrameInterval",
                )?;
            }
        }

        let prepare_status = unsafe { session.prepare_to_encode_frames() };
        if prepare_status != 0 {
            return Err(CodecError::InitializationFailed(format!(
                "VTCompressionSessionPrepareToEncodeFrames failed: {prepare_status}"
            )));
        }

        Ok(Self {
            session,
            context,
            width: config.width,
            height: config.height,
            frame_count: 0,
            frame_rate: config.frame_rate.unwrap_or(DEFAULT_FRAME_RATE),
            color: config.color,
            pixel_layout,
            latency_mode: config.latency_mode,
        })
    }

    /// Dynamically updates target average bitrate without recreating the session.
    pub fn set_bitrate(&self, bits_per_second: u64) -> Result<(), CodecError> {
        set_session_average_bitrate(self.session.as_ref(), bits_per_second, true)
    }

    /// Encode directly from a Core Video `CVPixelBuffer` (zero-copy).
    pub fn encode_pixel_buffer(
        &mut self,
        buffer: &CVPixelBuffer,
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        self.clear_last_error()?;

        let fps_i32 = i32::try_from(self.frame_rate).unwrap_or(30);
        let presentation_time = match opts.pts {
            Some(pts) => duration_to_cm_time(pts)?,
            None => CMTime {
                value: self.frame_count,
                timescale: fps_i32,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            },
        };
        self.frame_count += 1;

        let duration = match opts.duration {
            Some(dur) => duration_to_cm_time(dur)?,
            None => CMTime {
                value: 1,
                timescale: fps_i32,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            },
        };

        let frame_properties = opts.force_keyframe.then(|| {
            let key = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            let val: &CFType = CFBoolean::new(true).as_ref();
            CFDictionary::<CFString, CFType>::from_slices(&[key], &[val])
        });

        let mut info_flags = VTEncodeInfoFlags(0);
        let status = unsafe {
            self.session.encode_frame(
                buffer,
                presentation_time,
                duration,
                frame_properties.as_deref().map(CFDictionary::as_opaque),
                ptr::null_mut(),
                &raw mut info_flags,
            )
        };
        if status != 0 {
            return Err(CodecError::EncodingFailed(format!(
                "VTCompressionSessionEncodeFrame failed: {status}"
            )));
        }

        self.check_last_error()?;

        // In LowLatency mode, `hevc.rtvc` / low-latency rate control typically delivers
        // output synchronously inside `encode_frame`; skip `complete_frames` when output
        // already arrived to avoid per-frame pipeline stalls.
        let need_complete = self.latency_mode != LatencyMode::LowLatency
            || self
                .context
                .packets
                .lock()
                .map_err(|_| CodecError::EncodingFailed("encoder packet lock poisoned".into()))?
                .is_empty();

        if need_complete {
            let complete_status = unsafe { self.session.complete_frames(invalid_cm_time()) };
            if complete_status != 0 {
                return Err(CodecError::EncodingFailed(format!(
                    "VTCompressionSessionCompleteFrames failed: {complete_status}"
                )));
            }
            self.check_last_error()?;
        }

        self.take_encoded_packets()
    }

    /// Encode directly from an `IOSurface` (zero-copy).
    pub fn encode_io_surface(
        &mut self,
        surface: &IOSurfaceRef,
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        let mut pixel_buffer_ptr: *mut CVPixelBuffer = ptr::null_mut();
        let pixel_buffer = unsafe {
            let status = CVPixelBufferCreateWithIOSurface(
                ptr::null(),
                ptr::from_ref(surface).cast::<c_void>(),
                ptr::null(),
                &raw mut pixel_buffer_ptr,
            );
            if status != 0 || pixel_buffer_ptr.is_null() {
                return Err(CodecError::EncodingFailed(format!(
                    "CVPixelBufferCreateWithIOSurface failed: {status}"
                )));
            }
            // SAFETY: CVPixelBufferCreateWithIOSurface follows the CoreFoundation Create Rule (+1).
            CFRetained::from_raw(NonNull::new_unchecked(pixel_buffer_ptr))
        };

        self.encode_pixel_buffer(&pixel_buffer, opts)
    }

    /// Encode NV12 data.
    pub fn encode_nv12(
        &mut self,
        nv12: &[u8],
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        self.encode_biplanar(nv12, DecodedPixelLayout::Nv12, opts)
    }

    /// Encode 10-bit P010 data.
    pub fn encode_p010(
        &mut self,
        p010: &[u8],
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        self.encode_biplanar(p010, DecodedPixelLayout::P010, opts)
    }

    /// Flush all pending frames from `VideoToolbox`.
    pub fn flush(&mut self) -> Result<Vec<EncodedPacket>, CodecError> {
        self.clear_last_error()?;
        let status = unsafe { self.session.complete_frames(invalid_cm_time()) };
        if status != 0 {
            return Err(CodecError::EncodingFailed(format!(
                "VTCompressionSessionCompleteFrames failed: {status}"
            )));
        }
        self.check_last_error()?;
        self.take_encoded_packets()
    }

    /// Get the codec configuration data (`hvcC` or `avcC` atom) if available.
    #[must_use]
    pub fn get_codec_config(&self) -> Option<Vec<u8>> {
        self.context
            .codec_config
            .lock()
            .map_or(None, |lock| lock.clone())
    }

    fn encode_biplanar(
        &mut self,
        data: &[u8],
        expected_layout: DecodedPixelLayout,
        opts: EncodeFrameOptions,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        if self.pixel_layout != expected_layout {
            return Err(CodecError::EncodingFailed(format!(
                "encoder expects {:?} frames, got {:?}",
                self.pixel_layout, expected_layout
            )));
        }

        let row_bytes = expected_layout.bytes_per_row(self.width);
        let y_size = row_bytes * self.height as usize;
        let expected_size = expected_layout.packed_len(self.width, self.height);

        if data.len() != expected_size {
            return Err(CodecError::EncodingFailed(format!(
                "{expected_layout:?} data size {} doesn't match expected {} for {}x{}",
                data.len(),
                expected_size,
                self.width,
                self.height
            )));
        }

        let pixel_format = match (expected_layout, self.color.range) {
            (DecodedPixelLayout::Nv12, ColorRange::Full) => {
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            }
            (DecodedPixelLayout::Nv12, ColorRange::Limited) => {
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            }
            (DecodedPixelLayout::P010, ColorRange::Full) => {
                kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
            }
            (DecodedPixelLayout::P010, ColorRange::Limited) => {
                kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
            }
        };

        let mut pixel_buffer_ptr: *mut CVPixelBuffer = ptr::null_mut();
        let pixel_buffer = unsafe {
            let status = CVPixelBufferCreate(
                None,
                self.width as usize,
                self.height as usize,
                pixel_format,
                None,
                NonNull::from(&mut pixel_buffer_ptr),
            );
            if status != 0 || pixel_buffer_ptr.is_null() {
                return Err(CodecError::EncodingFailed(format!(
                    "CVPixelBufferCreate failed: {status}"
                )));
            }
            CFRetained::from_raw(NonNull::new_unchecked(pixel_buffer_ptr))
        };

        unsafe {
            let lock_status =
                CVPixelBufferLockBaseAddress(&pixel_buffer, CVPixelBufferLockFlags(0));
            if lock_status != 0 {
                return Err(CodecError::EncodingFailed(format!(
                    "CVPixelBufferLockBaseAddress failed: {lock_status}"
                )));
            }

            let y_base = CVPixelBufferGetBaseAddressOfPlane(&pixel_buffer, 0);
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&pixel_buffer, 0);
            for row in 0..self.height as usize {
                ptr::copy_nonoverlapping(
                    data.as_ptr().add(row * row_bytes),
                    y_base.cast::<u8>().add(row * y_stride),
                    row_bytes,
                );
            }

            let uv_base = CVPixelBufferGetBaseAddressOfPlane(&pixel_buffer, 1);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&pixel_buffer, 1);
            let uv_height = self.height as usize / 2;
            for row in 0..uv_height {
                ptr::copy_nonoverlapping(
                    data.as_ptr().add(y_size + row * row_bytes),
                    uv_base.cast::<u8>().add(row * uv_stride),
                    row_bytes,
                );
            }

            CVPixelBufferUnlockBaseAddress(&pixel_buffer, CVPixelBufferLockFlags(0));
        }

        self.encode_pixel_buffer(&pixel_buffer, opts)
    }

    fn clear_last_error(&self) -> Result<(), CodecError> {
        *self
            .context
            .last_error
            .lock()
            .map_err(|_| CodecError::EncodingFailed("encoder error lock poisoned".into()))? = None;
        Ok(())
    }

    fn check_last_error(&self) -> Result<(), CodecError> {
        let err = self
            .context
            .last_error
            .lock()
            .map_err(|_| CodecError::EncodingFailed("encoder error lock poisoned".into()))?
            .take();
        if let Some(status) = err {
            return Err(CodecError::EncodingFailed(format!(
                "VTCompressionSession callback failed: {status}"
            )));
        }
        Ok(())
    }

    fn take_encoded_packets(&self) -> Result<Vec<EncodedPacket>, CodecError> {
        let mut guard = self
            .context
            .packets
            .lock()
            .map_err(|_| CodecError::EncodingFailed("encoder packet lock poisoned".into()))?;
        Ok(std::mem::take(&mut *guard))
    }
}

fn set_video_toolbox_color(session: &VTSession, color: VideoColorInfo) -> Result<(), CodecError> {
    if color.dolby_vision {
        return Err(CodecError::Unsupported(
            "VideoToolbox cannot signal Dolby Vision metadata".into(),
        ));
    }
    let primaries: &CFString = unsafe {
        match color.primaries {
            ColorPrimaries::Bt709 => kCVImageBufferColorPrimaries_ITU_R_709_2,
            ColorPrimaries::Bt601 => kCVImageBufferColorPrimaries_SMPTE_C,
            ColorPrimaries::Bt2020 => kCVImageBufferColorPrimaries_ITU_R_2020,
            ColorPrimaries::DisplayP3 => kCVImageBufferColorPrimaries_P3_D65,
        }
    };
    let transfer: &CFString = unsafe {
        match color.transfer {
            TransferFunction::Sdr => kCVImageBufferTransferFunction_ITU_R_709_2,
            TransferFunction::Pq => kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ,
            TransferFunction::Hlg => kCVImageBufferTransferFunction_ITU_R_2100_HLG,
        }
    };
    let matrix: &CFString = match color.matrix {
        MatrixCoefficients::Bt601 => unsafe { kCVImageBufferYCbCrMatrix_ITU_R_601_4 },
        MatrixCoefficients::Bt709 => unsafe { kCVImageBufferYCbCrMatrix_ITU_R_709_2 },
        MatrixCoefficients::Bt2020NonConstantLuminance => unsafe {
            kCVImageBufferYCbCrMatrix_ITU_R_2020
        },
        MatrixCoefficients::Bt2020ConstantLuminance => {
            return Err(CodecError::Unsupported(
                "VideoToolbox cannot represent BT.2020 constant-luminance matrix coefficients"
                    .into(),
            ));
        }
    };
    unsafe {
        set_session_property(
            session,
            kVTCompressionPropertyKey_ColorPrimaries,
            primaries.as_ref(),
            "ColorPrimaries",
        )?;
        set_session_property(
            session,
            kVTCompressionPropertyKey_TransferFunction,
            transfer.as_ref(),
            "TransferFunction",
        )?;
        set_session_property(
            session,
            kVTCompressionPropertyKey_YCbCrMatrix,
            matrix.as_ref(),
            "YCbCrMatrix",
        )?;
    }
    Ok(())
}

struct DecoderContext {
    decoded_surfaces: Mutex<Vec<IOSurfaceFrame>>,
    output_layout: DecodedPixelLayout,
}

/// Apple `VideoToolbox` hardware decoder.
pub struct AppleDecoder {
    codec: CodecType,
    session: *mut c_void,
    context: Arc<DecoderContext>,
    format_desc: *const c_void,
}

impl fmt::Debug for AppleDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppleDecoder")
            .field("codec", &self.codec)
            .finish_non_exhaustive()
    }
}

/// Zero-copy decoded frame backed by an `IOSurface` and `CVPixelBuffer` in NV12 or P010 format.
#[derive(Clone)]
pub struct IOSurfaceFrame {
    /// The underlying `IOSurface`.
    pub surface: CFRetained<IOSurfaceRef>,
    /// Retained Core Video buffer for zero-copy Metal and Core Video interop.
    pub pixel_buffer: CFRetained<CVPixelBuffer>,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Presentation timestamp in nanoseconds.
    pub timestamp_ns: u64,
    /// Native pixel layout retained by `VideoToolbox`.
    pub layout: DecodedPixelLayout,
}

#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for IOSurfaceFrame {}

impl fmt::Debug for IOSurfaceFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IOSurfaceFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("timestamp_ns", &self.timestamp_ns)
            .finish_non_exhaustive()
    }
}

unsafe extern "C-unwind" fn decode_callback(
    decompression_output_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: i32,
    _info_flags: VTDecodeInfoFlags,
    image_buffer: *mut CVPixelBuffer,
    presentation_time_stamp: CMTime,
    _presentation_duration: CMTime,
) {
    if status != 0 || image_buffer.is_null() {
        return;
    }

    let context = unsafe { &*(decompression_output_ref_con as *const DecoderContext) };
    let image_buffer_ref = unsafe { &*image_buffer };

    unsafe {
        let width =
            u32::try_from(objc2_core_video::CVPixelBufferGetWidth(image_buffer_ref)).unwrap_or(0);
        let height =
            u32::try_from(objc2_core_video::CVPixelBufferGetHeight(image_buffer_ref)).unwrap_or(0);

        let surface_raw = CVPixelBufferGetIOSurface(image_buffer_ref);
        if !surface_raw.is_null() {
            let surface = CFRetained::retain(NonNull::new_unchecked(surface_raw.cast_mut()));
            let pixel_buffer = CFRetained::retain(NonNull::new_unchecked(image_buffer));
            let timestamp_ns = cm_time_to_timestamp_ns(presentation_time_stamp)
                .expect("VideoToolbox returned a decoded frame without a valid non-negative PTS");
            let frame = IOSurfaceFrame {
                surface,
                pixel_buffer,
                width,
                height,
                timestamp_ns,
                layout: context.output_layout,
            };
            context
                .decoded_surfaces
                .lock()
                .expect("VideoToolbox decoded-frame queue is poisoned")
                .push(frame);
        }
    }
}

impl AppleDecoder {
    /// Create a new Apple hardware decoder from [`DecoderConfig`].
    #[allow(clippy::too_many_lines)]
    pub fn open(config: &DecoderConfig<'_>) -> Result<Self, CodecError> {
        let codec = match config.codec {
            crate::CodecType::H264 => CodecType::H264,
            crate::CodecType::H265 => CodecType::H265,
            crate::CodecType::Av1 => {
                return Err(CodecError::Unsupported(
                    "AV1 is not handled by Apple VideoToolbox decoder".into(),
                ));
            }
        };
        let Some(config_bytes) = config.codec_config else {
            return Err(CodecError::InitializationFailed(
                "Codec config (hvcC/avcC) required".into(),
            ));
        };

        let codec_type = match codec {
            CodecType::H264 => kCMVideoCodecType_H264,
            CodecType::H265 => kCMVideoCodecType_HEVC,
        };

        let atom_key = match codec {
            CodecType::H264 => *b"avcC",
            CodecType::H265 => *b"hvcC",
        };
        let final_config = strip_box_header(config_bytes, atom_key);
        let output_layout = decoded_pixel_layout(codec == CodecType::H265, Some(config_bytes))?;
        let context = Arc::new(DecoderContext {
            decoded_surfaces: Mutex::new(Vec::new()),
            output_layout,
        });

        unsafe {
            let atom_key_str = if codec == CodecType::H265 {
                b"hvcC\0"
            } else {
                b"avcC\0"
            };
            let key_cf = CFStringCreateWithCString(
                kCFAllocatorDefault,
                atom_key_str.as_ptr().cast(),
                0x0800_0100,
            );

            let data_cf = CFDataCreate(
                kCFAllocatorDefault,
                final_config.as_ptr(),
                final_config.len().cast_signed(),
            );

            let keys = [key_cf];
            let values = [data_cf];
            let atoms_dict = CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            );

            let ext_key_str = b"SampleDescriptionExtensionAtoms\0";
            let ext_key_cf = CFStringCreateWithCString(
                kCFAllocatorDefault,
                ext_key_str.as_ptr().cast(),
                0x0800_0100,
            );

            let ext_keys = [ext_key_cf];
            let ext_values = [atoms_dict];
            let extensions = CFDictionaryCreate(
                kCFAllocatorDefault,
                ext_keys.as_ptr(),
                ext_values.as_ptr(),
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            );

            let mut format_desc: *const c_void = ptr::null();
            let status = CMVideoFormatDescriptionCreate(
                kCFAllocatorDefault,
                codec_type,
                config.width.cast_signed(),
                config.height.cast_signed(),
                extensions,
                &raw mut format_desc,
            );

            CFRelease(key_cf);
            CFRelease(data_cf);
            CFRelease(atoms_dict);
            CFRelease(ext_key_cf);
            CFRelease(extensions);

            if status != 0 {
                return Err(CodecError::InitializationFailed(format!(
                    "CMVideoFormatDescriptionCreate failed: {status}"
                )));
            }

            let callback_record = VTDecompressionOutputCallbackRecord {
                decompressionOutputCallback: Some(decode_callback),
                decompressionOutputRefCon: Arc::as_ptr(&context) as *mut c_void,
            };

            let decoder_spec = config.real_time.then(|| {
                let key = kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder;
                let val: &CFType = CFBoolean::new(true).as_ref();
                CFDictionary::<CFString, CFType>::from_slices(&[key], &[val])
            });

            let pixel_format: u32 = match output_layout {
                DecodedPixelLayout::Nv12 => 0x3432_3076, // '420v'
                DecodedPixelLayout::P010 => 0x7834_3230, // 'x420'
            };
            let pixel_format_number = CFNumberCreate(
                kCFAllocatorDefault,
                3,
                ptr::from_ref(&pixel_format).cast::<c_void>(),
            );

            let pixel_format_key: *const c_void =
                ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast::<c_void>();

            let attr_keys = [pixel_format_key];
            let attr_values = [pixel_format_number];
            let image_buffer_attrs = CFDictionaryCreate(
                kCFAllocatorDefault,
                attr_keys.as_ptr(),
                attr_values.as_ptr(),
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            );

            let decoder_spec_ptr = decoder_spec.as_deref().map_or(ptr::null(), |dict| {
                ptr::from_ref(dict.as_opaque()).cast::<c_void>()
            });

            let mut session: *mut c_void = ptr::null_mut();
            let status = VTDecompressionSessionCreate(
                kCFAllocatorDefault,
                format_desc,
                decoder_spec_ptr,
                image_buffer_attrs,
                ptr::from_ref(&callback_record),
                &raw mut session,
            );

            CFRelease(pixel_format_number);
            CFRelease(image_buffer_attrs);

            if status != 0 {
                CFRelease(format_desc);
                return Err(CodecError::InitializationFailed(format!(
                    "VTDecompressionSessionCreate failed: {status}"
                )));
            }

            if config.real_time {
                let vt_session = &*(session as *const VTSession);
                if let Err(error) = set_session_property(
                    vt_session,
                    kVTDecompressionPropertyKey_RealTime,
                    CFBoolean::new(true).as_ref(),
                    "Decompression RealTime",
                ) {
                    VTDecompressionSessionInvalidate(session);
                    CFRelease(session);
                    CFRelease(format_desc);
                    return Err(error);
                }
            }

            Ok(Self {
                codec,
                session,
                context,
                format_desc,
            })
        }
    }
}

impl Drop for AppleDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session);
            }
            if !self.format_desc.is_null() {
                CFRelease(self.format_desc);
            }
        }
    }
}

impl AppleDecoder {
    /// Decode compressed video data to `IOSurface` frames.
    #[allow(clippy::too_many_lines)]
    pub fn decode_to_iosurface(
        &mut self,
        packet: DecodePacket<'_>,
    ) -> Result<Vec<IOSurfaceFrame>, CodecError> {
        let data = packet.data();
        if data.len() < 4 {
            return Err(CodecError::DecodingFailed("Data too short".into()));
        }

        unsafe {
            let mut block_buffer: *const c_void = ptr::null();
            let status = CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault,
                ptr::null_mut(),
                data.len(),
                kCFAllocatorDefault,
                ptr::null(),
                0,
                data.len(),
                0,
                &raw mut block_buffer,
            );

            if status != 0 {
                return Err(CodecError::DecodingFailed(format!(
                    "CMBlockBufferCreate failed: {status}"
                )));
            }

            let status = CMBlockBufferReplaceDataBytes(
                data.as_ptr().cast::<c_void>(),
                block_buffer,
                0,
                data.len(),
            );

            if status != 0 {
                CFRelease(block_buffer);
                return Err(CodecError::DecodingFailed(format!(
                    "CMBlockBufferReplaceDataBytes failed: {status}"
                )));
            }

            let mut sample_buffer: *mut CMSampleBuffer = ptr::null_mut();
            let invalid_time = invalid_cm_time();

            let presentation_value =
                i64::try_from(packet.presentation_time().as_nanos()).map_err(|_| {
                    CodecError::DecodingFailed("presentation timestamp exceeds CMTime".into())
                })?;
            let presentation_time = CMTime {
                value: presentation_value,
                timescale: 1_000_000_000,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            };
            let timing_info = CMSampleTimingInfo {
                duration: invalid_time,
                presentationTimeStamp: presentation_time,
                decodeTimeStamp: invalid_time,
            };

            let status = CMSampleBufferCreate(
                kCFAllocatorDefault,
                block_buffer,
                1,
                ptr::null(),
                ptr::null_mut(),
                self.format_desc,
                1,
                1,
                ptr::from_ref(&timing_info).cast::<c_void>(),
                0,
                ptr::null(),
                &raw mut sample_buffer,
            );

            CFRelease(block_buffer);

            if status != 0 {
                return Err(CodecError::DecodingFailed(format!(
                    "CMSampleBufferCreate failed: {status}"
                )));
            }

            let mut info_flags = 0;
            let status = VTDecompressionSessionDecodeFrame(
                self.session,
                sample_buffer,
                0,
                ptr::null_mut(),
                &raw mut info_flags,
            );

            CFRelease(sample_buffer.cast::<c_void>());

            if status != 0 {
                return Err(CodecError::DecodingFailed(format!(
                    "Decode failed: {status}"
                )));
            }

            let wait_status = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            if wait_status != 0 {
                return Err(CodecError::DecodingFailed(format!(
                    "Wait failed: {wait_status}"
                )));
            }
        }

        Ok(self.take_decoded_surfaces())
    }

    /// Finishes delayed `VideoToolbox` frames at end of stream.
    pub fn drain(&mut self) -> Result<Vec<IOSurfaceFrame>, CodecError> {
        unsafe {
            let finish_status = VTDecompressionSessionFinishDelayedFrames(self.session);
            if finish_status != 0 {
                return Err(CodecError::DecodingFailed(format!(
                    "finish delayed frames failed: {finish_status}"
                )));
            }
            let wait_status = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            if wait_status != 0 {
                return Err(CodecError::DecodingFailed(format!(
                    "wait for delayed frames failed: {wait_status}"
                )));
            }
        }
        Ok(self.take_decoded_surfaces())
    }

    fn take_decoded_surfaces(&self) -> Vec<IOSurfaceFrame> {
        std::mem::take(
            &mut *self
                .context
                .decoded_surfaces
                .lock()
                .expect("VideoToolbox decoded-frame queue is poisoned"),
        )
    }
}

/// Open a hardware decoder for a crate-level [`DecoderConfig`].
pub fn open_decoder(config: &DecoderConfig<'_>) -> Result<crate::DecoderInner, CodecError> {
    AppleDecoder::open(config).map(crate::DecoderInner::Apple)
}

/// Open a hardware encoder for a crate-level [`EncoderConfig`].
pub fn open_encoder(config: &EncoderConfig) -> Result<crate::EncoderInner, CodecError> {
    AppleEncoder::open(config).map(crate::EncoderInner::Apple)
}

#[cfg(test)]
mod tests {
    use super::{
        AppleDecoder, AppleEncoder, CVPixelBuffer, CVPixelBufferCreate,
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
        CVPixelBufferGetIOSurface, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
        CVPixelBufferUnlockBaseAddress, ColorPrimaries, ColorRange, DecodedPixelLayout,
        MatrixCoefficients, TransferFunction, VideoColorInfo, decoded_pixel_layout,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    };
    use crate::{
        CodecType, DecodePacket, Decoder, DecoderConfig, EncodeFrameOptions, Encoder,
        EncoderConfig, InputPixelFormat, LatencyMode,
    };
    use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
    use objc2_core_video::kCVPixelBufferIOSurfacePropertiesKey;
    use std::ptr::{self, NonNull};
    use std::time::Duration;

    // Big Buck Bunny H.264 avcC from ffprobe.
    const AVC_CONFIG: &[u8] = &[
        0x01, 0x64, 0x00, 0x32, 0xFF, 0xE1, 0x00, 0x1B, 0x67, 0x64, 0x00, 0x32, 0xAC, 0x72, 0x84,
        0x40, 0x50, 0x05, 0xBB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03,
        0xC0, 0xF1, 0x83, 0x18, 0x46, 0x01, 0x00, 0x07, 0x68, 0xE8, 0x43, 0x87, 0x4B, 0x22, 0xC0,
    ];

    fn synthetic_nv12(width: u32, height: u32, frame_idx: u8) -> Vec<u8> {
        let y_len = (width * height) as usize;
        let uv_len = y_len / 2;
        let mut data = Vec::with_capacity(y_len + uv_len);
        for y in 0..height {
            for x in 0..width {
                let offset = u8::try_from((x + y + u32::from(frame_idx) * 11) % 219)
                    .expect("modulo 219 fits in u8");
                data.push(16u8 + offset);
            }
        }
        data.resize(y_len + uv_len, 128);
        data
    }

    fn synthetic_p010(width: u32, height: u32) -> Vec<u8> {
        let y_count = (width * height) as usize;
        let uv_count = y_count / 2;
        let mut p010 = Vec::with_capacity((y_count + uv_count) * 2);
        // Limited-range 10-bit mid-bright luma (code 600 << 6) and neutral chroma (512 << 6).
        for _ in 0..y_count {
            p010.extend_from_slice(&(600_u16 << 6).to_le_bytes());
        }
        for _ in 0..uv_count {
            p010.extend_from_slice(&(512_u16 << 6).to_le_bytes());
        }
        p010
    }

    fn create_iosurface_backed_nv12_pixel_buffer(
        width: u32,
        height: u32,
        frame_idx: u8,
    ) -> CFRetained<CVPixelBuffer> {
        let nv12 = synthetic_nv12(width, height, frame_idx);
        let empty_dict = CFDictionary::<CFString, CFType>::empty();
        let attrs = CFDictionary::<CFString, CFType>::from_slices(
            &[unsafe { kCVPixelBufferIOSurfacePropertiesKey }],
            &[empty_dict.as_ref()],
        );
        let mut pb_ptr: *mut CVPixelBuffer = ptr::null_mut();
        let pb = unsafe {
            let status = CVPixelBufferCreate(
                None,
                width as usize,
                height as usize,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                Some(attrs.as_opaque()),
                NonNull::from(&mut pb_ptr),
            );
            assert_eq!(status, 0, "CVPixelBufferCreate failed: {status}");
            CFRetained::from_raw(NonNull::new(pb_ptr).expect("non-null CVPixelBuffer"))
        };
        let row_bytes = width as usize;
        let y_size = row_bytes * height as usize;
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags(0)),
                0
            );
            let y_base = CVPixelBufferGetBaseAddressOfPlane(&pb, 0);
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb, 0);
            for row in 0..height as usize {
                ptr::copy_nonoverlapping(
                    nv12.as_ptr().add(row * row_bytes),
                    y_base.cast::<u8>().add(row * y_stride),
                    row_bytes,
                );
            }
            let uv_base = CVPixelBufferGetBaseAddressOfPlane(&pb, 1);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb, 1);
            for row in 0..(height as usize / 2) {
                ptr::copy_nonoverlapping(
                    nv12.as_ptr().add(y_size + row * row_bytes),
                    uv_base.cast::<u8>().add(row * uv_stride),
                    row_bytes,
                );
            }
            CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0));
        }
        pb
    }

    #[test]
    fn decoder_init_h264_smoke() {
        let config = DecoderConfig::new(CodecType::H264, 1280, 720).codec_config(AVC_CONFIG);
        let decoder = AppleDecoder::open(&config);
        assert!(decoder.is_ok(), "decoder init failed: {decoder:?}");
    }

    #[test]
    fn encoder_hevc_p010_hdr_pq_produces_main10_config() {
        let color = VideoColorInfo {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferFunction::Pq,
            matrix: MatrixCoefficients::Bt2020NonConstantLuminance,
            range: ColorRange::Limited,
            content_light_level: None,
            dolby_vision: false,
        };
        assert!(
            AppleEncoder::open(
                &EncoderConfig::new(CodecType::H264, 160, 120)
                    .pixel_format(InputPixelFormat::P010)
                    .color(color),
            )
            .is_err(),
            "H.264 must reject 10-bit P010"
        );
        let mut encoder = Encoder::open(
            EncoderConfig::new(CodecType::H265, 160, 120)
                .pixel_format(InputPixelFormat::P010)
                .color(color),
        )
        .expect("macOS VideoToolbox must open 10-bit HEVC Main10 encoder");
        let p010 = synthetic_p010(160, 120);
        let packets = encoder
            .encode_p010(&p010, EncodeFrameOptions::default())
            .expect("encode 10-bit P010 frame");
        assert!(
            !packets.is_empty() && !packets[0].data.is_empty(),
            "encoded HEVC Main10 packet must be non-empty"
        );
        assert!(
            packets[0].is_keyframe,
            "first encoded packet must be a keyframe"
        );
        let config = encoder
            .codec_config()
            .expect("VideoToolbox must emit hvcC configuration");
        assert_eq!(
            decoded_pixel_layout(true, Some(&config)).expect("parse Main10 hvcC"),
            DecodedPixelLayout::P010,
            "hvcC must declare 10-bit luma/chroma (Main10)"
        );
    }

    #[test]
    fn low_latency_hevc_force_keyframe_set_bitrate_and_realtime_decode_zero_copy() {
        let width = 320;
        let height = 240;
        let config = EncoderConfig::new(CodecType::H265, width, height)
            .latency_mode(LatencyMode::LowLatency)
            .bitrate(2_000_000)
            .frame_rate(60);
        let mut encoder = Encoder::open(config).expect("open LowLatency HEVC encoder");

        let mut all_packets = Vec::new();
        for idx in 0..5u8 {
            let nv12 = synthetic_nv12(width, height, idx);
            let pts = Duration::from_millis(u64::from(idx) * 16);
            let opts = EncodeFrameOptions {
                pts: Some(pts),
                duration: Some(Duration::from_millis(16)),
                force_keyframe: idx == 3,
            };
            if idx == 2 {
                encoder
                    .set_bitrate(4_000_000)
                    .expect("dynamic set_bitrate must succeed on VideoToolbox");
            }
            let packets = encoder
                .encode_nv12(&nv12, opts)
                .expect("low-latency encode frame");
            assert_eq!(
                packets.len(),
                1,
                "LowLatency must emit one packet immediately per frame"
            );
            let pkt = &packets[0];
            assert_ne!(pkt.data, [] as [u8; 0]);
            assert_eq!(pkt.pts, pts);
            assert_eq!(pkt.dts, pts);
            if idx == 0 || idx == 3 {
                assert!(
                    pkt.is_keyframe,
                    "frame {idx} must be a keyframe (first or forced)"
                );
            } else {
                assert!(
                    !pkt.is_keyframe,
                    "frame {idx} in endless GOP must be a P-frame"
                );
            }
            all_packets.extend(packets);
        }

        let hvcc = encoder
            .codec_config()
            .expect("LowLatency HEVC must expose hvcC");
        let mut decoder = Decoder::open(
            DecoderConfig::new(CodecType::H265, width, height)
                .codec_config(&hvcc)
                .real_time(true),
        )
        .expect("open real_time VideoToolbox HEVC decoder");

        let mut decoded_count = 0usize;
        for pkt in &all_packets {
            for frame in decoder.decode(DecodePacket::new(&pkt.data, pkt.pts)) {
                let frame = frame.expect("decode low-latency HEVC packet");
                assert_eq!(frame.width(), width);
                assert_eq!(frame.height(), height);
                assert_eq!(frame.timestamp(), pkt.pts);
                assert!(
                    frame.cv_pixel_buffer().is_some(),
                    "Apple hardware decoded frame must expose CVPixelBuffer"
                );
                assert!(
                    frame.io_surface().is_some(),
                    "Apple hardware decoded frame must expose IOSurface"
                );
                decoded_count += 1;
            }
        }
        for frame in decoder.drain() {
            let _ = frame.expect("drain real_time decoder");
            decoded_count += 1;
        }
        assert_eq!(decoded_count, all_packets.len());
    }

    #[test]
    fn zero_copy_encode_pixel_buffer_and_io_surface() {
        let width = 320;
        let height = 240;
        let mut encoder = Encoder::open(
            EncoderConfig::new(CodecType::H265, width, height)
                .latency_mode(LatencyMode::LowLatency)
                .bitrate(2_000_000)
                .frame_rate(60),
        )
        .expect("open HEVC encoder for zero-copy input");

        let pb0 = create_iosurface_backed_nv12_pixel_buffer(width, height, 0);
        let packets0 = encoder
            .encode_pixel_buffer(
                &pb0,
                EncodeFrameOptions {
                    pts: Some(Duration::ZERO),
                    duration: Some(Duration::from_millis(16)),
                    force_keyframe: false,
                },
            )
            .expect("encode CVPixelBuffer");
        assert_eq!(packets0.len(), 1);
        assert!(packets0[0].is_keyframe);
        assert_ne!(packets0[0].data, [] as [u8; 0]);

        let pb1 = create_iosurface_backed_nv12_pixel_buffer(width, height, 1);
        let surface_ptr = unsafe { CVPixelBufferGetIOSurface(&raw const *pb1) };
        assert!(
            !surface_ptr.is_null(),
            "pixel buffer must have backing IOSurface"
        );
        let surface_ref = unsafe { &*surface_ptr };
        let packets1 = encoder
            .encode_io_surface(
                surface_ref,
                EncodeFrameOptions {
                    pts: Some(Duration::from_millis(16)),
                    duration: Some(Duration::from_millis(16)),
                    force_keyframe: false,
                },
            )
            .expect("encode IOSurfaceRef");
        assert_eq!(packets1.len(), 1);
        assert!(!packets1[0].is_keyframe);
        assert_eq!(packets1[0].pts, Duration::from_millis(16));
        assert_ne!(packets1[0].data, [] as [u8; 0]);
    }

    #[test]
    fn low_latency_h264_and_ltr_and_flush() {
        let width = 320;
        let height = 240;
        let mut encoder = Encoder::open(
            EncoderConfig::new(CodecType::H264, width, height)
                .latency_mode(LatencyMode::LowLatency)
                .bitrate(1_500_000)
                .frame_rate(30)
                .keyframe_interval(4)
                .enable_ltr(true),
        )
        .expect("open LowLatency H.264 encoder with LTR");

        for idx in 0..5u8 {
            let nv12 = synthetic_nv12(width, height, idx);
            let packets = encoder
                .encode_nv12(&nv12, EncodeFrameOptions::default())
                .expect("encode LowLatency H.264 frame");
            assert_eq!(packets.len(), 1);
            assert_ne!(packets[0].data, [] as [u8; 0]);
            if idx == 0 {
                assert!(packets[0].is_keyframe);
            }
        }
        assert!(encoder.codec_config().is_some(), "H.264 must emit avcC");
        let tail = encoder.flush().expect("flush H.264 encoder");
        assert_eq!(tail, Vec::new());
    }

    #[test]
    fn low_latency_p010_hevc_main10_and_config_fallback_bit_depth() {
        let width = 320;
        let height = 240;
        let color = VideoColorInfo {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferFunction::Pq,
            matrix: MatrixCoefficients::Bt2020NonConstantLuminance,
            range: ColorRange::Limited,
            content_light_level: None,
            dolby_vision: false,
        };
        let mut encoder = Encoder::open(
            EncoderConfig::new(CodecType::H265, width, height)
                .pixel_format(InputPixelFormat::P010)
                .color(color)
                .latency_mode(LatencyMode::LowLatency)
                .bitrate(4_000_000)
                .frame_rate(60),
        )
        .expect("open LowLatency P010 HEVC Main10 encoder");

        let p010 = synthetic_p010(width, height);
        let packets = encoder
            .encode_p010(&p010, EncodeFrameOptions::default())
            .expect("encode LowLatency P010 frame");
        assert_eq!(packets.len(), 1);
        assert!(packets[0].is_keyframe);
        let hvcc = encoder
            .codec_config()
            .expect("LowLatency P010 HEVC must emit hvcC");
        assert_eq!(
            decoded_pixel_layout(true, Some(&hvcc)).expect("parse Main10 hvcC"),
            DecodedPixelLayout::P010
        );
    }
}
