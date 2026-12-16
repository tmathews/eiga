//! VP8 and VP9 decoding through libvpx, the one C library the player
//! links. Everything that knows about it stays in this file, so a decoder
//! written in Rust can take its place behind [`VideoDecoder`].

use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr};
use std::ptr;

use crate::picture::{Colour, Matrix, Picture, Plane, VideoDecoder};

/// The decoder ABI of the libvpx headers the structs below were copied
/// from (1.13 to 1.17). libvpx refuses another, so a mismatch is an error
/// at open rather than a misread struct.
const DECODER_ABI: c_int = 12;

/// `vpx_img_fmt_t`: set for 16-bit samples, which hold 10 or 12 bits.
const FMT_HIGH_BIT_DEPTH: c_int = 0x800;

#[repr(C)]
struct Ctx {
    name: *const c_char,
    iface: *const c_void,
    err: c_int,
    err_detail: *const c_char,
    init_flags: c_long,
    config: *const c_void,
    private: *mut c_void,
}

#[repr(C)]
struct Config {
    threads: c_uint,
    w: c_uint,
    h: c_uint,
}

#[repr(C)]
struct Image {
    fmt: c_int,
    cs: c_int,
    range: c_int,
    w: c_uint,
    h: c_uint,
    bit_depth: c_uint,
    d_w: c_uint,
    d_h: c_uint,
    r_w: c_uint,
    r_h: c_uint,
    x_chroma_shift: c_uint,
    y_chroma_shift: c_uint,
    planes: [*mut u8; 4],
    stride: [c_int; 4],
    bps: c_int,
    user_priv: *mut c_void,
    img_data: *mut u8,
    img_data_owner: c_int,
    self_allocd: c_int,
    fb_priv: *mut c_void,
}

#[link(name = "vpx")]
extern "C" {
    fn vpx_codec_vp8_dx() -> *const c_void;
    fn vpx_codec_vp9_dx() -> *const c_void;
    fn vpx_codec_dec_init_ver(
        ctx: *mut Ctx,
        iface: *const c_void,
        cfg: *const Config,
        flags: c_long,
        ver: c_int,
    ) -> c_int;
    fn vpx_codec_decode(
        ctx: *mut Ctx,
        data: *const u8,
        size: c_uint,
        user_priv: *mut c_void,
        deadline: c_long,
    ) -> c_int;
    fn vpx_codec_get_frame(ctx: *mut Ctx, iter: *mut *const c_void) -> *const Image;
    fn vpx_codec_destroy(ctx: *mut Ctx) -> c_int;
    fn vpx_codec_error(ctx: *mut Ctx) -> *const c_char;
    fn vpx_codec_err_to_string(err: c_int) -> *const c_char;
}

/// Which of libvpx's two decoders to open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Vp8,
    Vp9,
}

impl Codec {
    /// Whether a packet holds a keyframe: a picture that decodes without
    /// any before it, and so where decoding can start after a seek.
    pub fn is_keyframe(self, data: &[u8]) -> bool {
        let Some(&b) = data.first() else {
            return false;
        };
        match self {
            Codec::Vp8 => b & 1 == 0,
            Codec::Vp9 => {
                // Two marker bits, two of profile, a reserved bit in
                // profile 3, then "show an existing frame" and the type.
                let profile = ((b >> 5) & 1) | ((b >> 4) & 2);
                let at = if profile == 3 { 2 } else { 3 };
                b >> 6 == 2 && (b >> at) & 1 == 0 && (b >> (at - 1)) & 1 == 0
            }
        }
    }
}

pub struct Decoder {
    // Boxed: libvpx keeps pointers into its context.
    ctx: Box<Ctx>,
}

// The context is only ever used by the thread that holds the decoder.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(codec: Codec, threads: u32) -> Result<Decoder, String> {
        let mut ctx: Box<Ctx> = Box::new(unsafe { std::mem::zeroed() });
        let config = Config {
            threads,
            w: 0,
            h: 0,
        };
        let err = unsafe {
            let iface = match codec {
                Codec::Vp8 => vpx_codec_vp8_dx(),
                Codec::Vp9 => vpx_codec_vp9_dx(),
            };
            vpx_codec_dec_init_ver(&mut *ctx, iface, &config, 0, DECODER_ABI)
        };
        if err != 0 {
            let why = unsafe { CStr::from_ptr(vpx_codec_err_to_string(err)) };
            return Err(format!("libvpx: {}", why.to_string_lossy()));
        }
        Ok(Decoder { ctx })
    }

    fn error(&mut self) -> String {
        let why = unsafe { CStr::from_ptr(vpx_codec_error(&mut *self.ctx)) };
        format!("libvpx: {}", why.to_string_lossy())
    }
}

impl VideoDecoder for Decoder {
    fn decode(&mut self, data: &[u8], show: &mut dyn FnMut(&Picture)) -> Result<(), String> {
        let size = c_uint::try_from(data.len()).map_err(|_| "packet too large".to_string())?;
        let err =
            unsafe { vpx_codec_decode(&mut *self.ctx, data.as_ptr(), size, ptr::null_mut(), 0) };
        if err != 0 {
            return Err(self.error());
        }
        let mut iter = ptr::null();
        loop {
            let image = unsafe { vpx_codec_get_frame(&mut *self.ctx, &mut iter) };
            // Valid until the next decode, which is after `show` returns.
            let Some(image) = (unsafe { image.as_ref() }) else {
                return Ok(());
            };
            let deep = image.fmt & FMT_HIGH_BIT_DEPTH != 0;
            let n = if deep { 2 } else { 1 };
            let (w, h) = (image.d_w as usize, image.d_h as usize);
            let (sx, sy) = (image.x_chroma_shift, image.y_chroma_shift);
            let (cw, ch) = ((w + (1 << sx) - 1) >> sx, (h + (1 << sy) - 1) >> sy);
            let plane = |i: usize, rows: usize, width: usize| {
                let stride = image.stride[i] as usize;
                let len = if rows == 0 {
                    0
                } else {
                    stride * (rows - 1) + width * n
                };
                Plane {
                    data: unsafe { std::slice::from_raw_parts(image.planes[i], len) },
                    stride,
                }
            };
            show(&Picture {
                width: w,
                height: h,
                y: plane(0, h, w),
                u: plane(1, ch, cw),
                v: plane(2, ch, cw),
                chroma_shift: (sx, sy),
                deep,
                // How the picture's values map to light is the file's to
                // say, not the codec's, and the file's reader doesn't tell:
                // they are taken as standard.
                colour: Colour {
                    // vpx_color_space_t.
                    matrix: match image.cs {
                        1 | 3 => Some(Matrix::Bt601),
                        2 => Some(Matrix::Bt709),
                        5 => Some(Matrix::Bt2020),
                        _ => None,
                    },
                    full_range: image.range == 1,
                    wide: image.cs == 5,
                    depth: if deep { image.bit_depth } else { 8 },
                    ..Colour::default()
                },
            });
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { vpx_codec_destroy(&mut *self.ctx) };
    }
}
