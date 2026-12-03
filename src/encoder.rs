//! Video encoder abstraction: Apple VideoToolbox (zero-copy H.264 / HEVC on macOS)
//! and libx264 (H.264 4:2:0 & High 4:4:4 Predictive on all platforms).

#![allow(
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    dead_code
)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/x264.rs"));
}

use crate::convert::Chroma;
use std::ffi::CString;
use std::ptr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    H264_444,
}

impl Codec {
    /// Stored in reserved byte 13 of the 16-byte video packet header.
    pub fn wire_id(self) -> u8 {
        match self {
            Codec::H264 => 0,
            Codec::Hevc => 1,
            Codec::H264_444 => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::H264_444 => "h264-444",
        }
    }

    pub fn chroma(self) -> Chroma {
        match self {
            Codec::H264_444 => Chroma::Yuv444,
            Codec::H264 | Codec::Hevc => Chroma::Yuv420,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "h264" | "avc" | "420" => Some(Codec::H264),
            "hevc" | "h265" => Some(Codec::Hevc),
            "h264-444" | "444" | "h264_444" => Some(Codec::H264_444),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderBackend {
    Auto,
    VideoToolbox,
    X264,
}

impl EncoderBackend {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(EncoderBackend::Auto),
            "vt" | "videotoolbox" | "hw" => Some(EncoderBackend::VideoToolbox),
            "x264" | "sw" | "software" => Some(EncoderBackend::X264),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub preset: String,
    pub threads: u32,
    pub crf: f32,
    /// VBV cap in kbit/s (0 = uncapped).
    pub max_kbps: u32,
    pub codec: Codec,
    pub backend: EncoderBackend,
}

pub struct Planes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub stride_y: usize,
    pub stride_uv: usize,
}

pub enum Encoder {
    X264(X264Encoder),
    #[cfg(target_os = "macos")]
    Vt(crate::mac::vt::VtEncoder),
}

impl Encoder {
    pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            let want_vt = match cfg.backend {
                EncoderBackend::VideoToolbox => true,
                EncoderBackend::Auto => cfg.codec != Codec::H264_444,
                EncoderBackend::X264 => false,
            };
            if want_vt {
                match crate::mac::vt::VtEncoder::new(cfg) {
                    Ok(vt) => return Ok(Encoder::Vt(vt)),
                    Err(e) if cfg.backend == EncoderBackend::Auto => {
                        log::warn!("VideoToolbox unavailable ({e}); falling back to x264");
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        // x264 only encodes H.264 (4:2:0 or 4:4:4); fall back from HEVC if needed.
        let mut xcfg = cfg.clone();
        if xcfg.codec == Codec::Hevc {
            log::warn!("HEVC requires hardware encoding (VideoToolbox); falling back to H.264");
            xcfg.codec = Codec::H264;
        }
        Ok(Encoder::X264(X264Encoder::new(&xcfg)?))
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Encoder::X264(_) => "x264",
            #[cfg(target_os = "macos")]
            Encoder::Vt(_) => "vt",
        }
    }

    pub fn codec(&self) -> Codec {
        match self {
            Encoder::X264(e) => e.codec,
            #[cfg(target_os = "macos")]
            Encoder::Vt(e) => e.codec(),
        }
    }

    pub fn is_hardware(&self) -> bool {
        match self {
            Encoder::X264(_) => false,
            #[cfg(target_os = "macos")]
            Encoder::Vt(_) => true,
        }
    }

    pub fn set_rate(&mut self, crf: f32, max_kbps: u32) {
        match self {
            Encoder::X264(e) => e.set_rate(crf, max_kbps),
            #[cfg(target_os = "macos")]
            Encoder::Vt(e) => e.set_rate(crf, max_kbps),
        }
    }

    pub fn set_rate_buf(&mut self, crf: f32, max_kbps: u32, buf_kbit: u32) {
        match self {
            Encoder::X264(e) => e.set_rate_buf(crf, max_kbps, buf_kbit),
            #[cfg(target_os = "macos")]
            Encoder::Vt(e) => e.set_rate(crf, max_kbps),
        }
    }

    pub fn encode(
        &mut self,
        p: &Planes,
        ts_ms: i64,
        force_idr: bool,
        qp: Option<i32>,
        mb_info: Option<&mut [u8]>,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        match self {
            Encoder::X264(e) => e.encode(p, ts_ms, force_idr, qp, mb_info, out),
            #[cfg(target_os = "macos")]
            Encoder::Vt(e) => e.encode_i420(p, ts_ms, force_idr, out),
        }
    }

    #[cfg(target_os = "macos")]
    pub fn encode_pixel_buffer(
        &mut self,
        pb: crate::mac::ffi::CVPixelBufferRef,
        ts_ms: i64,
        force_idr: bool,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        match self {
            Encoder::Vt(e) => e.encode_pixel_buffer(pb, ts_ms, force_idr, out),
            Encoder::X264(_) => Err("x264 requires CPU planes".into()),
        }
    }
}

pub struct X264Encoder {
    h: *mut ffi::x264_t,
    param: ffi::x264_param_t,
    pic: ffi::x264_picture_t,
    pts: i64,
    codec: Codec,
    pub width: u32,
    pub height: u32,
}

unsafe impl Send for X264Encoder {}

impl X264Encoder {
    pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
        unsafe {
            let mut param: ffi::x264_param_t = std::mem::zeroed();
            let preset = CString::new(cfg.preset.as_str()).unwrap();
            let tune = c"zerolatency";
            if ffi::x264_param_default_preset(&mut param, preset.as_ptr(), tune.as_ptr()) < 0 {
                return Err(format!("bad x264 preset {}", cfg.preset));
            }
            let is_444 = cfg.codec == Codec::H264_444;
            param.i_width = cfg.width as i32;
            param.i_height = cfg.height as i32;
            param.i_csp = if is_444 {
                ffi::X264_CSP_I444 as i32
            } else {
                ffi::X264_CSP_I420 as i32
            };
            param.i_fps_num = cfg.fps;
            param.i_fps_den = 1;
            param.i_timebase_num = 1;
            param.i_timebase_den = 1000;
            // VFR input costs a frame of encoder delay (duration estimation).
            param.b_vfr_input = 0;
            param.i_threads = cfg.threads as i32;
            param.b_sliced_threads = (cfg.threads > 1) as i32;
            param.i_slice_count = cfg.threads as i32;
            param.i_keyint_max = ffi::X264_KEYINT_MAX_INFINITE as i32;
            param.i_keyint_min = 1;
            param.i_scenecut_threshold = 0;
            param.b_intra_refresh = 0;
            param.i_bframe = 0;
            param.b_annexb = 1;
            param.b_repeat_headers = 1;
            param.b_aud = 0;
            param.i_log_level = if std::env::var("VOXL_X264_INFO").as_deref() == Ok("debug") {
                ffi::X264_LOG_DEBUG
            } else if std::env::var("VOXL_X264_INFO").is_ok() {
                ffi::X264_LOG_INFO
            } else {
                ffi::X264_LOG_WARNING
            } as i32;
            param.rc.i_rc_method = ffi::X264_RC_CRF as i32;
            param.rc.f_rf_constant = cfg.crf;
            param.rc.i_lookahead = 0;
            param.analyse.i_me_method = ffi::X264_ME_UMH as i32;
            param.analyse.i_me_range = 64;
            param.analyse.b_mb_info = (std::env::var("VOXL_NO_MBINFO").is_err()) as i32;
            param.i_sync_lookahead = 0;
            param.rc.b_mb_tree = 0;
            if cfg.max_kbps > 0 {
                param.rc.i_vbv_max_bitrate = cfg.max_kbps as i32;
                param.rc.i_vbv_buffer_size = vbv_buffer_kbit(cfg.max_kbps, cfg.fps) as i32;
            }
            // sRGB content (BT.709 primaries, sRGB transfer) in BT.601 limited range.
            param.vui.i_colorprim = 1;
            param.vui.i_transfer = 13;
            param.vui.i_colmatrix = 6;
            param.vui.b_fullrange = 0;
            let profile = if is_444 { c"high444" } else { c"high" };
            ffi::x264_param_apply_profile(&mut param, profile.as_ptr());

            let h = ffi::x264_encoder_open(&mut param);
            if h.is_null() {
                return Err("x264_encoder_open failed".into());
            }
            let mut pic: ffi::x264_picture_t = std::mem::zeroed();
            ffi::x264_picture_init(&mut pic);
            pic.img.i_csp = param.i_csp;
            pic.img.i_plane = 3;
            Ok(X264Encoder {
                h,
                param,
                pic,
                pts: 0,
                codec: if is_444 { Codec::H264_444 } else { Codec::H264 },
                width: cfg.width,
                height: cfg.height,
            })
        }
    }

    pub fn set_rate(&mut self, crf: f32, max_kbps: u32) {
        self.set_rate_buf(
            crf,
            max_kbps,
            vbv_buffer_kbit(max_kbps, self.param.i_fps_num),
        );
    }

    pub fn set_rate_buf(&mut self, crf: f32, max_kbps: u32, buf_kbit: u32) {
        unsafe {
            self.param.rc.f_rf_constant = crf;
            if max_kbps > 0 {
                self.param.rc.i_vbv_max_bitrate = max_kbps as i32;
                self.param.rc.i_vbv_buffer_size = buf_kbit.max(1) as i32;
            }
            ffi::x264_encoder_reconfig(self.h, &mut self.param);
        }
    }

    pub fn encode(
        &mut self,
        p: &Planes,
        ts_ms: i64,
        force_idr: bool,
        qp: Option<i32>,
        mb_info: Option<&mut [u8]>,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        unsafe {
            self.pic.img.plane[0] = p.y.as_ptr() as *mut u8;
            self.pic.img.plane[1] = p.u.as_ptr() as *mut u8;
            self.pic.img.plane[2] = p.v.as_ptr() as *mut u8;
            self.pic.img.i_stride[0] = p.stride_y as i32;
            self.pic.img.i_stride[1] = p.stride_uv as i32;
            self.pic.img.i_stride[2] = p.stride_uv as i32;
            self.pic.i_type = if force_idr {
                ffi::X264_TYPE_IDR as i32
            } else {
                ffi::X264_TYPE_AUTO as i32
            };
            self.pic.i_qpplus1 = qp.map(|q| q + 1).unwrap_or(0);
            self.pic.prop.mb_info = mb_info.map(|m| m.as_mut_ptr()).unwrap_or(ptr::null_mut());
            self.pic.prop.mb_info_free = None;
            self.pts = ts_ms.max(self.pts + 1);
            self.pic.i_pts = self.pts;
            let mut nals: *mut ffi::x264_nal_t = ptr::null_mut();
            let mut n: i32 = 0;
            let mut pic_out: ffi::x264_picture_t = std::mem::zeroed();
            let size =
                ffi::x264_encoder_encode(self.h, &mut nals, &mut n, &mut self.pic, &mut pic_out);
            if size < 0 {
                return Err("x264_encoder_encode failed".into());
            }
            if size > 0 && !nals.is_null() {
                let first = &*nals;
                out.extend_from_slice(std::slice::from_raw_parts(first.p_payload, size as usize));
            }
            Ok(Encoded {
                keyframe: pic_out.b_keyframe != 0,
                qp: (pic_out.i_qpplus1 > 0).then(|| (pic_out.i_qpplus1 - 1) as f32),
                crf_avg: pic_out.prop.f_crf_avg as f32,
            })
        }
    }
}

fn vbv_buffer_kbit(max_kbps: u32, fps: u32) -> u32 {
    (max_kbps * 5).div_ceil(4 * fps.max(1))
}

pub struct Encoded {
    pub keyframe: bool,
    pub qp: Option<f32>,
    pub crf_avg: f32,
}

impl Drop for X264Encoder {
    fn drop(&mut self) {
        unsafe { ffi::x264_encoder_close(self.h) }
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    #[test]
    fn encodes_h264_444_keyframe() {
        let cfg = EncoderConfig {
            width: 320,
            height: 240,
            fps: 60,
            preset: "ultrafast".into(),
            threads: 1,
            crf: 18.0,
            max_kbps: 10000,
            codec: Codec::H264_444,
            backend: EncoderBackend::X264,
        };
        let mut enc = Encoder::new(&cfg).expect("x264 444");
        assert_eq!(enc.codec(), Codec::H264_444);
        assert_eq!(enc.backend_name(), "x264");
        let y = vec![80u8; 320 * 240];
        let u = vec![128u8; 320 * 240];
        let v = vec![128u8; 320 * 240];
        let planes = Planes {
            y: &y,
            u: &u,
            v: &v,
            stride_y: 320,
            stride_uv: 320,
        };
        let mut out = Vec::new();
        let res = enc.encode(&planes, 1, true, None, None, &mut out).unwrap();
        assert!(res.keyframe);
        assert!(out.starts_with(&[0, 0, 0, 1]));
    }
}
