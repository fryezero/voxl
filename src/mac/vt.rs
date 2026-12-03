//! Apple VideoToolbox hardware H.264 / HEVC encoder for macOS.
//!
//! Feeds ScreenCaptureKit's GPU-backed NV12 `CVPixelBuffer` directly into
//! `VTCompressionSession` with zero CPU pixel copies, zero NV12->I420 conversion,
//! real-time low-latency mode (no B-frames), and Annex-B output matching `voxl`'s
//! wire protocol.

#![allow(non_upper_case_globals, non_snake_case, dead_code)]

use crate::encoder::{Codec, Encoded, EncoderConfig, Planes};
use crate::mac::ffi::{
    CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef, CFDictionaryGetValue, CFDictionaryRef,
    CFRelease, CFRetain, CFStringRef, CFTypeRef, CMSampleBufferGetSampleAttachmentsArray,
    CMSampleBufferRef, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferRef, CVPixelBufferRelease, CVPixelBufferRetain,
    CVPixelBufferUnlockBaseAddress, OSStatus, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use parking_lot::{Condvar, Mutex};
use std::ffi::c_void;
use std::ptr;

type VTCompressionSessionRef = *mut c_void;
type CMFormatDescriptionRef = *const c_void;
type CMBlockBufferRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFNumberRef = *const c_void;

const kCMVideoCodecType_H264: u32 = u32::from_be_bytes(*b"avc1");
const kCMVideoCodecType_HEVC: u32 = u32::from_be_bytes(*b"hvc1");
const kCFNumberSInt32Type: isize = 3;
const kCFNumberFloat64Type: isize = 6;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

const kCMTimeFlags_Valid: u32 = 1;
const kCMTimeInvalid: CMTime = CMTime {
    value: 0,
    timescale: 0,
    flags: 0,
    epoch: 0,
};

type VTCompressionOutputCallback = extern "C" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample_buffer: CMSampleBufferRef,
);

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFTypeArrayCallBacks: c_void;
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
    fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const c_void,
    ) -> CFArrayRef;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVPixelBufferCreate(
        allocator: CFAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> i32;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMBlockBufferGetDataLength(the_buffer: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(
        the_source_buffer: CMBlockBufferRef,
        offset_to_data: usize,
        data_length: usize,
        destination: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_AllowTemporalCompression: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTProfileLevel_H264_High_AutoLevel: CFStringRef;
    static kVTProfileLevel_HEVC_Main_AutoLevel: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxFrameDelayCount: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

    fn VTCompressionSessionCreate(
        allocator: CFAllocatorRef,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFAllocatorRef,
        output_callback: VTCompressionOutputCallback,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTSessionSetProperty(
        session: VTCompressionSessionRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVPixelBufferRef,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        complete_until_presentation_time_stamp: CMTime,
    ) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
}

/// Retained `CVPixelBufferRef` passed zero-copy from ScreenCaptureKit to VideoToolbox.
pub struct RetainedPixelBuffer(pub CVPixelBufferRef);

unsafe impl Send for RetainedPixelBuffer {}

impl RetainedPixelBuffer {
    pub fn retain(pb: CVPixelBufferRef) -> Self {
        unsafe { CVPixelBufferRetain(pb) };
        RetainedPixelBuffer(pb)
    }
}

impl Drop for RetainedPixelBuffer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CVPixelBufferRelease(self.0) };
        }
    }
}

struct CallbackOutput {
    status: OSStatus,
    keyframe: bool,
    annex_b: Vec<u8>,
}

struct CallbackState {
    codec: Codec,
    out: Mutex<Option<CallbackOutput>>,
    ready: Condvar,
}

const START_CODE: &[u8; 4] = &[0, 0, 0, 1];

// ---- H.264 SPS VUI zero-reorder-delay patcher ----
// Apple VideoToolbox H.264 High Profile emits SPS with `vui_parameters_present_flag = 0`
// and `pic_order_cnt_type = 0`. Without `bitstream_restriction_flag = 1` +
// `max_num_reorder_frames = 0`, WebCodecs hardware decoders (especially Windows D3D11 /
// MediaFoundation) buffer 4-16 frames waiting for B-frames that never arrive, deadlocking
// low-latency ack-based flow control. Patching the VUI into the SPS makes every decoder
// output each frame immediately with zero reorder delay and exact sRGB/BT.601 colorimetry.

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }
    fn read_bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.bit / 8)?;
        let shift = 7 - (self.bit % 8);
        self.bit += 1;
        Some(((byte >> shift) & 1) as u32)
    }
    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()?;
        }
        Some(v)
    }
    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let suffix = if zeros > 0 { self.read_bits(zeros)? } else { 0 };
        Some(((1u32 << zeros) - 1).checked_add(suffix)?)
    }
    fn read_se(&mut self) -> Option<i32> {
        let k = self.read_ue()?;
        let mag = k.div_ceil(2) as i32;
        Some(if k % 2 == 1 { mag } else { -mag })
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    nbits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(32),
            cur: 0,
            nbits: 0,
        }
    }
    fn write_bit(&mut self, b: u32) {
        self.cur = (self.cur << 1) | ((b & 1) as u8);
        self.nbits += 1;
        if self.nbits == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.nbits = 0;
        }
    }
    fn write_bits(&mut self, val: u32, n: usize) {
        for i in (0..n).rev() {
            self.write_bit((val >> i) & 1);
        }
    }
    fn write_ue(&mut self, val: u32) {
        let code = val + 1;
        let bits = 32 - code.leading_zeros() as usize;
        for _ in 0..(bits - 1) {
            self.write_bit(0);
        }
        self.write_bits(code, bits);
    }
    fn finish_rbsp(mut self) -> Vec<u8> {
        self.write_bit(1);
        if self.nbits > 0 {
            self.cur <<= 8 - self.nbits;
            self.bytes.push(self.cur);
        }
        self.bytes
    }
}

fn strip_epb(nal_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal_payload.len());
    let mut zeros = 0u8;
    for &b in nal_payload {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
    out
}

fn insert_epb(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 4);
    let mut zeros = 0u8;
    for &b in rbsp {
        if zeros == 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
    out
}

/// If `nal` is an H.264 SPS with `vui_parameters_present_flag == 0`, returns a patched
/// SPS with `bitstream_restriction_flag = 1`, `max_num_reorder_frames = 0`,
/// `max_dec_frame_buffering = max_ref`, and BT.709/sRGB/BT.601 colorimetry.
fn patch_h264_sps_zero_reorder(nal: &[u8]) -> Option<Vec<u8>> {
    if nal.len() < 4 || (nal[0] & 0x1f) != 7 {
        return None;
    }
    let rbsp = strip_epb(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let profile_idc = r.read_bits(8)?;
    let _constraint = r.read_bits(8)?;
    let _level_idc = r.read_bits(8)?;
    let _sps_id = r.read_ue()?;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = r.read_ue()?;
        if chroma == 3 {
            r.read_bit()?;
        }
        let _bd_luma = r.read_ue()?;
        let _bd_chroma = r.read_ue()?;
        let _qpprime = r.read_bit()?;
        if r.read_bit()? == 1 {
            let count = if chroma != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.read_bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let mut last = 8i32;
                    let mut next = 8i32;
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.read_se()? + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    let _log2_max_fn = r.read_ue()?;
    let poc_type = r.read_ue()?;
    if poc_type == 0 {
        let _log2_max_poc = r.read_ue()?;
    } else if poc_type == 1 {
        r.read_bit()?;
        let _ = r.read_se()?;
        let _ = r.read_se()?;
        let n = r.read_ue()?;
        for _ in 0..n {
            let _ = r.read_se()?;
        }
    }
    let max_ref = r.read_ue()?;
    let _gaps = r.read_bit()?;
    let _w_mbs = r.read_ue()?;
    let _h_mbs = r.read_ue()?;
    if r.read_bit()? == 0 {
        r.read_bit()?; // mb_adaptive_frame_field_flag
    }
    let _direct_8x8 = r.read_bit()?;
    if r.read_bit()? == 1 {
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
    }
    let vui_flag_bit = r.bit;
    if r.read_bit()? != 0 {
        // VUI already present; leave untouched.
        return None;
    }

    // Copy all original bits up to `vui_parameters_present_flag`.
    let mut w = BitWriter::new();
    for i in 0..vui_flag_bit {
        let b = (rbsp[i / 8] >> (7 - (i % 8))) & 1;
        w.write_bit(b as u32);
    }
    // vui_parameters_present_flag = 1
    w.write_bit(1);
    // aspect_ratio_info_present_flag = 0, overscan_info_present_flag = 0
    w.write_bit(0);
    w.write_bit(0);
    // video_signal_type_present_flag = 1
    w.write_bit(1);
    w.write_bits(5, 3); // video_format = unspecified
    w.write_bit(0); // video_full_range_flag = 0 (limited)
    w.write_bit(1); // colour_description_present_flag = 1
    w.write_bits(1, 8); // colour_primaries = BT.709
    w.write_bits(13, 8); // transfer_characteristics = sRGB (IEC 61966-2-1)
    w.write_bits(6, 8); // matrix_coefficients = BT.601
    // chroma_loc=0, timing_info=0, nal_hrd=0, vcl_hrd=0, pic_struct=0
    w.write_bits(0, 5);
    // bitstream_restriction_flag = 1
    w.write_bit(1);
    w.write_bit(1); // motion_vectors_over_pic_boundaries_flag = 1
    w.write_ue(0); // max_bytes_per_pic_denom
    w.write_ue(0); // max_bits_per_mb_denom
    w.write_ue(11); // log2_max_mv_length_horizontal
    w.write_ue(11); // log2_max_mv_length_vertical
    w.write_ue(0); // max_num_reorder_frames = 0 (zero decode delay!)
    w.write_ue(max_ref.max(1)); // max_dec_frame_buffering

    let new_rbsp = w.finish_rbsp();
    let mut out = Vec::with_capacity(1 + new_rbsp.len() + 4);
    out.push(nal[0]);
    out.extend_from_slice(&insert_epb(&new_rbsp));
    Some(out)
}

unsafe fn is_keyframe(sbuf: CMSampleBufferRef) -> bool {
    let arr = CMSampleBufferGetSampleAttachmentsArray(sbuf, false);
    if arr.is_null() || CFArrayGetCount(arr) == 0 {
        return true;
    }
    let dict = CFArrayGetValueAtIndex(arr, 0) as CFDictionaryRef;
    if dict.is_null() {
        return true;
    }
    let not_sync = CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync as *const c_void);
    if not_sync.is_null() {
        return true;
    }
    not_sync != (kCFBooleanTrue as *const c_void)
}

extern "C" fn output_callback(
    ref_con: *mut c_void,
    _frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    sample_buffer: CMSampleBufferRef,
) {
    let state = unsafe { &*(ref_con as *const CallbackState) };
    let mut annex_b = Vec::new();
    let mut keyframe = false;

    if status == 0 && !sample_buffer.is_null() {
        unsafe {
            keyframe = is_keyframe(sample_buffer);
            let fmt = CMSampleBufferGetFormatDescription(sample_buffer);
            let mut nal_len_size: i32 = 4;

            if !fmt.is_null() {
                if state.codec == Codec::Hevc {
                    let mut count: usize = 0;
                    let mut p: *const u8 = ptr::null();
                    let mut sz: usize = 0;
                    if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        fmt,
                        0,
                        &mut p,
                        &mut sz,
                        &mut count,
                        &mut nal_len_size,
                    ) == 0
                        && keyframe
                    {
                        for i in 0..count {
                            let mut pp: *const u8 = ptr::null();
                            let mut ps: usize = 0;
                            if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                                fmt,
                                i,
                                &mut pp,
                                &mut ps,
                                ptr::null_mut(),
                                ptr::null_mut(),
                            ) == 0
                                && !pp.is_null()
                                && ps > 0
                            {
                                annex_b.extend_from_slice(START_CODE);
                                annex_b.extend_from_slice(std::slice::from_raw_parts(pp, ps));
                            }
                        }
                    }
                } else {
                    let mut count: usize = 0;
                    let mut p: *const u8 = ptr::null();
                    let mut sz: usize = 0;
                    if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmt,
                        0,
                        &mut p,
                        &mut sz,
                        &mut count,
                        &mut nal_len_size,
                    ) == 0
                        && keyframe
                    {
                        for i in 0..count {
                            let mut pp: *const u8 = ptr::null();
                            let mut ps: usize = 0;
                            if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                                fmt,
                                i,
                                &mut pp,
                                &mut ps,
                                ptr::null_mut(),
                                ptr::null_mut(),
                            ) == 0
                                && !pp.is_null()
                                && ps > 0
                            {
                                let slice = std::slice::from_raw_parts(pp, ps);
                                annex_b.extend_from_slice(START_CODE);
                                if let Some(patched) = patch_h264_sps_zero_reorder(slice) {
                                    annex_b.extend_from_slice(&patched);
                                } else {
                                    annex_b.extend_from_slice(slice);
                                }
                            }
                        }
                    }
                }
            }

            let data_buf = CMSampleBufferGetDataBuffer(sample_buffer);
            if !data_buf.is_null() {
                let total = CMBlockBufferGetDataLength(data_buf);
                if total > 0 {
                    let mut raw = vec![0u8; total];
                    if CMBlockBufferCopyDataBytes(
                        data_buf,
                        0,
                        total,
                        raw.as_mut_ptr() as *mut c_void,
                    ) == 0
                    {
                        let len_bytes = (nal_len_size as usize).clamp(1, 4);
                        let mut pos = 0usize;
                        while pos + len_bytes <= raw.len() {
                            let mut nalu_len: usize = 0;
                            for b in &raw[pos..pos + len_bytes] {
                                nalu_len = (nalu_len << 8) | (*b as usize);
                            }
                            pos += len_bytes;
                            if nalu_len == 0 || pos + nalu_len > raw.len() {
                                break;
                            }
                            annex_b.extend_from_slice(START_CODE);
                            annex_b.extend_from_slice(&raw[pos..pos + nalu_len]);
                            pos += nalu_len;
                        }
                    }
                }
            }
        }
    }

    let mut guard = state.out.lock();
    *guard = Some(CallbackOutput {
        status,
        keyframe,
        annex_b,
    });
    state.ready.notify_one();
}

unsafe fn set_bool(session: VTCompressionSessionRef, key: CFStringRef, val: bool) {
    let v = if val { kCFBooleanTrue } else { kCFBooleanFalse };
    let _ = VTSessionSetProperty(session, key, v as CFTypeRef);
}

unsafe fn set_i32(session: VTCompressionSessionRef, key: CFStringRef, val: i32) {
    let n = CFNumberCreate(
        ptr::null(),
        kCFNumberSInt32Type,
        &val as *const i32 as *const c_void,
    );
    if !n.is_null() {
        let _ = VTSessionSetProperty(session, key, n as CFTypeRef);
        CFRelease(n as CFTypeRef);
    }
}

unsafe fn set_data_rate_limits(session: VTCompressionSessionRef, bytes_per_sec: i32, window_s: f64) {
    let b = CFNumberCreate(
        ptr::null(),
        kCFNumberSInt32Type,
        &bytes_per_sec as *const i32 as *const c_void,
    );
    let w = CFNumberCreate(
        ptr::null(),
        kCFNumberFloat64Type,
        &window_s as *const f64 as *const c_void,
    );
    if !b.is_null() && !w.is_null() {
        let vals = [b as *const c_void, w as *const c_void];
        let arr = CFArrayCreate(ptr::null(), vals.as_ptr(), 2, &kCFTypeArrayCallBacks);
        if !arr.is_null() {
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_DataRateLimits,
                arr as CFTypeRef,
            );
            CFRelease(arr as CFTypeRef);
        }
    }
    if !b.is_null() {
        CFRelease(b as CFTypeRef);
    }
    if !w.is_null() {
        CFRelease(w as CFTypeRef);
    }
}

pub struct VtEncoder {
    session: VTCompressionSessionRef,
    state: Box<CallbackState>,
    codec: Codec,
    pub width: u32,
    pub height: u32,
    fps: u32,
    pts: i64,
    force_kf_dict: CFDictionaryRef,
    scratch_pb: CVPixelBufferRef,
}

unsafe impl Send for VtEncoder {}

impl VtEncoder {
    pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
        let codec = match cfg.codec {
            Codec::Hevc => Codec::Hevc,
            Codec::H264 => Codec::H264,
            Codec::H264_444 => {
                return Err("VideoToolbox does not support H.264 4:4:4; use x264".into())
            }
        };
        let codec_type = match codec {
            Codec::Hevc => kCMVideoCodecType_HEVC,
            _ => kCMVideoCodecType_H264,
        };
        let mut state = Box::new(CallbackState {
            codec,
            out: Mutex::new(None),
            ready: Condvar::new(),
        });
        let ref_con = (&mut *state as *mut CallbackState) as *mut c_void;

        unsafe {
            // Request hardware acceleration.
            let spec_keys =
                [kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder as *const c_void];
            let spec_vals = [kCFBooleanTrue as *const c_void];
            let spec = CFDictionaryCreate(
                ptr::null(),
                spec_keys.as_ptr(),
                spec_vals.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );

            let mut session: VTCompressionSessionRef = ptr::null_mut();
            let status = VTCompressionSessionCreate(
                ptr::null(),
                cfg.width as i32,
                cfg.height as i32,
                codec_type,
                spec,
                ptr::null(),
                ptr::null(),
                output_callback,
                ref_con,
                &mut session,
            );
            if !spec.is_null() {
                CFRelease(spec as CFTypeRef);
            }
            if status != 0 || session.is_null() {
                return Err(format!(
                    "VTCompressionSessionCreate ({}) failed: OSStatus {status}",
                    codec.as_str()
                ));
            }

            set_bool(session, kVTCompressionPropertyKey_RealTime, true);
            set_bool(session, kVTCompressionPropertyKey_AllowFrameReordering, false);
            set_bool(
                session,
                kVTCompressionPropertyKey_AllowTemporalCompression,
                true,
            );
            set_i32(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, 0);
            set_i32(session, kVTCompressionPropertyKey_MaxFrameDelayCount, 1);
            set_i32(
                session,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                cfg.fps.max(1) as i32,
            );
            let profile = match codec {
                Codec::Hevc => kVTProfileLevel_HEVC_Main_AutoLevel,
                _ => kVTProfileLevel_H264_High_AutoLevel,
            };
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_ProfileLevel,
                profile as CFTypeRef,
            );

            let bitrate_bps = (cfg.max_kbps.max(500) as i64 * 1000).min(i32::MAX as i64) as i32;
            set_i32(session, kVTCompressionPropertyKey_AverageBitRate, bitrate_bps);
            set_data_rate_limits(session, (bitrate_bps / 8).max(65_536), 1.0);

            let prep = VTCompressionSessionPrepareToEncodeFrames(session);
            if prep != 0 {
                VTCompressionSessionInvalidate(session);
                CFRelease(session as CFTypeRef);
                return Err(format!(
                    "VTCompressionSessionPrepareToEncodeFrames failed: OSStatus {prep}"
                ));
            }

            let kf_keys = [kVTEncodeFrameOptionKey_ForceKeyFrame as *const c_void];
            let kf_vals = [kCFBooleanTrue as *const c_void];
            let force_kf_dict = CFDictionaryCreate(
                ptr::null(),
                kf_keys.as_ptr(),
                kf_vals.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );

            log::info!(
                "VideoToolbox hardware encoder ready ({}, {}x{} @ {} fps)",
                codec.as_str(),
                cfg.width,
                cfg.height,
                cfg.fps
            );

            Ok(VtEncoder {
                session,
                state,
                codec,
                width: cfg.width,
                height: cfg.height,
                fps: cfg.fps.max(1),
                pts: 0,
                force_kf_dict,
                scratch_pb: ptr::null_mut(),
            })
        }
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn set_rate(&mut self, crf: f32, max_kbps: u32) {
        // Scale target bitrate gently with CRF so "Crisp Text" vs "Low Bandwidth" presets
        // visibly shift VideoToolbox's bit allocation within the ceiling.
        let crf_factor = match crf {
            c if c <= 18.0 => 1.0,
            c if c <= 22.0 => 0.85,
            c if c <= 26.0 => 0.70,
            _ => 0.55,
        };
        let target_kbps = ((max_kbps as f64) * crf_factor).max(500.0) as i64;
        let bitrate_bps = (target_kbps * 1000).min(i32::MAX as i64) as i32;
        let burst_bytes = ((max_kbps.max(500) as i64 * 1250 / 8).min(i32::MAX as i64)) as i32;
        unsafe {
            set_i32(
                self.session,
                kVTCompressionPropertyKey_AverageBitRate,
                bitrate_bps,
            );
            set_data_rate_limits(self.session, burst_bytes.max(65_536), 1.0);
        }
    }

    /// Zero-copy encode directly from ScreenCaptureKit's `CVPixelBufferRef`.
    pub fn encode_pixel_buffer(
        &mut self,
        pb: CVPixelBufferRef,
        ts_ms: i64,
        force_idr: bool,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        if pb.is_null() {
            return Err("null CVPixelBufferRef".into());
        }
        self.pts = ts_ms.max(self.pts + 1);
        let pts = CMTime {
            value: self.pts,
            timescale: 1000,
            flags: kCMTimeFlags_Valid,
            epoch: 0,
        };
        let dur = CMTime {
            value: (1000 / self.fps.max(1)) as i64,
            timescale: 1000,
            flags: kCMTimeFlags_Valid,
            epoch: 0,
        };
        let props = if force_idr {
            self.force_kf_dict
        } else {
            ptr::null()
        };

        // Clear any stale slot before submitting.
        *self.state.out.lock() = None;

        unsafe {
            let mut info_flags: u32 = 0;
            let status = VTCompressionSessionEncodeFrame(
                self.session,
                pb,
                pts,
                dur,
                props,
                ptr::null_mut(),
                &mut info_flags,
            );
            if status != 0 {
                return Err(format!(
                    "VTCompressionSessionEncodeFrame failed: OSStatus {status}"
                ));
            }
            let comp = VTCompressionSessionCompleteFrames(self.session, kCMTimeInvalid);
            if comp != 0 {
                return Err(format!(
                    "VTCompressionSessionCompleteFrames failed: OSStatus {comp}"
                ));
            }
        }

        let mut guard = self.state.out.lock();
        if guard.is_none() {
            let _ = self
                .state
                .ready
                .wait_for(&mut guard, std::time::Duration::from_millis(200));
        }
        let Some(res) = guard.take() else {
            return Ok(Encoded {
                keyframe: false,
                qp: None,
                crf_avg: 0.0,
            });
        };
        if res.status != 0 {
            return Err(format!("VideoToolbox callback error: OSStatus {}", res.status));
        }
        out.extend_from_slice(&res.annex_b);
        Ok(Encoded {
            keyframe: res.keyframe,
            qp: None,
            crf_avg: 0.0,
        })
    }

    /// Fallback encode from CPU I420 planes (used by unit tests or multi-stripe fallback).
    pub fn encode_i420(
        &mut self,
        p: &Planes,
        ts_ms: i64,
        force_idr: bool,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        unsafe {
            if self.scratch_pb.is_null() {
                let r = CVPixelBufferCreate(
                    ptr::null(),
                    self.width as usize,
                    self.height as usize,
                    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                    ptr::null(),
                    &mut self.scratch_pb,
                );
                if r != 0 || self.scratch_pb.is_null() {
                    return Err(format!("CVPixelBufferCreate failed: {r}"));
                }
            }
            CVPixelBufferLockBaseAddress(self.scratch_pb, 0);
            let dst_y = CVPixelBufferGetBaseAddressOfPlane(self.scratch_pb, 0) as *mut u8;
            let dst_ys = CVPixelBufferGetBytesPerRowOfPlane(self.scratch_pb, 0);
            let dst_uv = CVPixelBufferGetBaseAddressOfPlane(self.scratch_pb, 1) as *mut u8;
            let dst_uvs = CVPixelBufferGetBytesPerRowOfPlane(self.scratch_pb, 1);
            let w = self.width as usize;
            let h = self.height as usize;
            for r in 0..h {
                ptr::copy_nonoverlapping(
                    p.y.as_ptr().add(r * p.stride_y),
                    dst_y.add(r * dst_ys),
                    w,
                );
            }
            let cw = w.div_ceil(2);
            let ch = h.div_ceil(2);
            for r in 0..ch {
                let u_row = &p.u[r * p.stride_uv..r * p.stride_uv + cw];
                let v_row = &p.v[r * p.stride_uv..r * p.stride_uv + cw];
                let out_uv = std::slice::from_raw_parts_mut(dst_uv.add(r * dst_uvs), cw * 2);
                for x in 0..cw {
                    out_uv[x * 2] = u_row[x];
                    out_uv[x * 2 + 1] = v_row[x];
                }
            }
            CVPixelBufferUnlockBaseAddress(self.scratch_pb, 0);
            let pb = self.scratch_pb;
            CFRetain(pb as CFTypeRef);
            let res = self.encode_pixel_buffer(pb, ts_ms, force_idr, out);
            CVPixelBufferRelease(pb);
            res
        }
    }
}

impl Drop for VtEncoder {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session as CFTypeRef);
            }
            if !self.force_kf_dict.is_null() {
                CFRelease(self.force_kf_dict as CFTypeRef);
            }
            if !self.scratch_pb.is_null() {
                CVPixelBufferRelease(self.scratch_pb);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::EncoderBackend;

    fn test_cfg(codec: Codec) -> EncoderConfig {
        EncoderConfig {
            width: 320,
            height: 240,
            fps: 60,
            preset: "ultrafast".into(),
            threads: 1,
            crf: 22.0,
            max_kbps: 8000,
            codec,
            backend: EncoderBackend::VideoToolbox,
        }
    }

    #[test]
    fn encodes_h264_and_hevc_keyframe_annex_b() {
        for codec in [Codec::H264, Codec::Hevc] {
            let mut enc = VtEncoder::new(&test_cfg(codec)).expect("VtEncoder::new");
            let y = vec![80u8; 320 * 240];
            let u = vec![128u8; 160 * 120];
            let v = vec![128u8; 160 * 120];
            let planes = Planes {
                y: &y,
                u: &u,
                v: &v,
                stride_y: 320,
                stride_uv: 160,
            };
            let mut out = Vec::new();
            let r = enc.encode_i420(&planes, 1, true, &mut out).expect("encode");
            assert!(r.keyframe, "expected keyframe for {:?}", codec);
            assert!(out.starts_with(&[0, 0, 0, 1]), "expected Annex-B start code");
            assert!(out.len() > 32, "expected non-trivial encoded payload");
        }
    }

    #[test]
    fn patches_videotoolbox_h264_sps_with_zero_reorder_vui() {
        let sps: [u8; 12] = [
            0x27, 0x64, 0x00, 0x2a, 0xac, 0x56, 0x80, 0x78, 0x02, 0x27, 0xe5, 0x40,
        ];
        let patched = patch_h264_sps_zero_reorder(&sps).expect("patched SPS");
        assert_eq!(patched[0], 0x27);
        assert_eq!(&patched[1..4], &[0x64, 0x00, 0x2a]);
        // Re-running on an already-patched SPS (vui=1) is a no-op.
        assert!(patch_h264_sps_zero_reorder(&patched).is_none());
    }
}
