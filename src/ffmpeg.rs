//! FFmpeg as the reader: it takes apart and decodes nearly every file in
//! the wild, and seeks by the file's own index. The C shim beside this
//! crate is the only code that touches FFmpeg's structs.

use std::ffi::{c_char, c_double, c_int, CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::decode::{plain_text, Chunk, Cue, CueBody, Frame, Info, Item, Media};
use crate::picture::{Colour, Matrix, Samples, Transfer};

#[repr(C)]
struct EigaInfo {
    width: c_int,
    height: c_int,
    duration: c_double,
    sound_rate: c_int,
    video: [c_char; 32],
    sound: [c_char; 32],
}

#[repr(C)]
struct EigaItem {
    time: c_double,
    width: c_int,
    height: c_int,
    chroma_w: c_int,
    chroma_h: c_int,
    bytes: c_int,
    low: c_int,
    matrix: c_int,
    full_range: c_int,
    transfer: c_int,
    wide: c_int,
    depth: c_int,
    peak: c_double,
    hardware: c_int,
    samples: *const f32,
    frames: c_int,
    end: c_double,
    text: *const c_char,
    rgba: *const u8,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    canvas_w: c_int,
    canvas_h: c_int,
}

/// The shim's state for one open file.
#[repr(C)]
struct Eiga {
    _private: [u8; 0],
}

extern "C" {
    fn eiga_open(
        path: *const c_char,
        hardware: *const c_char,
        info: *mut EigaInfo,
        err: *mut c_char,
        len: c_int,
    ) -> *mut Eiga;
    fn eiga_hardware(eiga: *mut Eiga) -> *const c_char;
    fn eiga_next(eiga: *mut Eiga, item: *mut EigaItem) -> c_int;
    fn eiga_picture(eiga: *mut Eiga, luma: *mut u8, chroma: *mut u8) -> c_int;
    fn eiga_sound_count(eiga: *mut Eiga) -> c_int;
    fn eiga_sound_default(eiga: *mut Eiga) -> c_int;
    fn eiga_sound_name(eiga: *mut Eiga, n: c_int, name: *mut c_char, len: c_int);
    fn eiga_sound_select(eiga: *mut Eiga, n: c_int) -> c_int;
    fn eiga_seek(eiga: *mut Eiga, time: c_double) -> c_int;
    fn eiga_subtitle_count(eiga: *mut Eiga) -> c_int;
    fn eiga_subtitle_name(eiga: *mut Eiga, n: c_int, name: *mut c_char, len: c_int);
    fn eiga_subtitle_select(eiga: *mut Eiga, n: c_int) -> c_int;
    fn eiga_error(eiga: *mut Eiga) -> *const c_char;
    fn eiga_close(eiga: *mut Eiga);
}

struct Reader {
    eiga: *mut Eiga,
    rate: u32,
    /// After a seek, the time asked for: sound is cut to start there.
    from: f64,
    /// The subtitle track being decoded.
    track: Option<usize>,
    /// Whether the GPU decoded the last picture, so a change is logged.
    hardware: Option<bool>,
}

// The shim's state is only ever used by the thread that holds the reader.
unsafe impl Send for Reader {}

fn text(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Open `path`, decoding video on the first of the GPU devices in
/// `hardware` (FFmpeg's names for them) that can.
pub fn open(path: &Path, hardware: &[&str]) -> Result<(Info, Box<dyn Media>), String> {
    let name = path.display();
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|e| format!("{name}: {e}"))?;
    let kinds = CString::new(hardware.join(",")).map_err(|e| e.to_string())?;
    let mut info: EigaInfo = unsafe { std::mem::zeroed() };
    let mut err = [0 as c_char; 256];
    let eiga = unsafe {
        eiga_open(
            c_path.as_ptr(),
            if hardware.is_empty() {
                std::ptr::null()
            } else {
                kinds.as_ptr()
            },
            &mut info,
            err.as_mut_ptr(),
            err.len() as c_int,
        )
    };
    if eiga.is_null() {
        return Err(format!("{name}: {}", text(&err)));
    }
    let device = unsafe { eiga_hardware(eiga) };
    if !device.is_null() {
        let device = unsafe { CStr::from_ptr(device) }.to_string_lossy();
        stage::log_i!(
            "Video",
            "decoding on the GPU by {device} where the video allows"
        );
    }
    let rate = info.sound_rate.max(0) as u32;
    let reader = Reader {
        eiga,
        rate,
        from: 0.0,
        track: None,
        hardware: None,
    };
    let name = |f: unsafe extern "C" fn(*mut Eiga, c_int, *mut c_char, c_int), n| {
        let mut name = [0 as c_char; 96];
        unsafe { f(eiga, n, name.as_mut_ptr(), name.len() as c_int) };
        text(&name)
    };
    let info = Info {
        width: info.width.max(0) as u32,
        height: info.height.max(0) as u32,
        duration: (info.duration > 0.0).then_some(info.duration),
        sound: (rate > 0).then_some(rate),
        video_codec: text(&info.video),
        sound_codec: (rate > 0).then(|| text(&info.sound)),
        decoder: "ffmpeg",
        subtitles: (0..unsafe { eiga_subtitle_count(eiga) })
            .map(|n| name(eiga_subtitle_name, n))
            .collect(),
        sound_tracks: match rate {
            0 => Vec::new(),
            _ => (0..unsafe { eiga_sound_count(eiga) })
                .map(|n| name(eiga_sound_name, n))
                .collect(),
        },
        sound_track: usize::try_from(unsafe { eiga_sound_default(eiga) })
            .ok()
            .filter(|_| rate > 0),
    };
    if rate == 0 && unsafe { eiga_sound_count(eiga) } > 0 {
        stage::log_w!(
            "Video",
            "{}: no sound track would decode, so it plays without sound",
            path.display()
        );
    }
    Ok((info, Box::new(reader)))
}

impl Reader {
    fn error(&self) -> String {
        unsafe { CStr::from_ptr(eiga_error(self.eiga)) }
            .to_string_lossy()
            .into_owned()
    }
}

impl Media for Reader {
    fn next(&mut self) -> Result<Option<Item>, String> {
        loop {
            let mut item: EigaItem = unsafe { std::mem::zeroed() };
            match unsafe { eiga_next(self.eiga, &mut item) } {
                0 => return Ok(None),
                1 => return self.picture(&item).map(|f| Some(Item::Frame(f))),
                2 => {
                    // The shim's samples last until its next call.
                    let samples = unsafe {
                        std::slice::from_raw_parts(item.samples, item.frames as usize * 2)
                    };
                    let chunk = Chunk {
                        time: item.time,
                        samples: samples.to_vec(),
                    };
                    if let Some(chunk) = chunk.from(self.from, self.rate) {
                        return Ok(Some(Item::Sound(chunk)));
                    }
                }
                3 => {
                    let body = if !item.rgba.is_null() {
                        let (w, h) = (item.w as usize, item.h as usize);
                        let rgba = unsafe { std::slice::from_raw_parts(item.rgba, w * h * 4) };
                        CueBody::Picture {
                            rgba: rgba.to_vec(),
                            width: w as u32,
                            height: h as u32,
                            x: item.x as f32,
                            y: item.y as f32,
                            canvas: (item.canvas_w as f32, item.canvas_h as f32),
                        }
                    } else if !item.text.is_null() {
                        let ass = unsafe { CStr::from_ptr(item.text) }.to_string_lossy();
                        CueBody::Text(plain_text(&ass))
                    } else {
                        CueBody::Clear
                    };
                    return Ok(Some(Item::Subtitle(Cue {
                        start: item.time,
                        end: (item.end >= 0.0).then_some(item.end),
                        body,
                    })));
                }
                _ => return Err(self.error()),
            }
        }
    }

    fn seek(&mut self, time: f64) -> Result<bool, String> {
        if unsafe { eiga_seek(self.eiga, time) } < 0 {
            stage::log_w!("Video", "seek to {time:.2}s: {}", self.error());
            return Ok(false);
        }
        self.from = time;
        Ok(true)
    }

    fn subtitles(&mut self, track: Option<usize>) {
        self.select(track);
    }

    fn sound(&mut self, track: usize) {
        if unsafe { eiga_sound_select(self.eiga, track as c_int) } < 0 {
            stage::log_w!("Video", "{}", self.error());
        }
    }
}

impl Reader {
    /// Take the picture the shim has just decoded.
    fn picture(&mut self, item: &EigaItem) -> Result<Frame, String> {
        let hardware = item.hardware != 0;
        if self.hardware.is_some_and(|h| h != hardware) {
            let by = if hardware { "the GPU" } else { "the CPU" };
            stage::log_i!("Video", "pictures now decode on {by}");
        }
        self.hardware = Some(hardware);
        let size = |n: c_int| n.max(0) as usize;
        let (w, h) = (size(item.width), size(item.height));
        let (cw, ch) = (size(item.chroma_w), size(item.chroma_h));
        let bytes = size(item.bytes);
        let mut luma = vec![0; w * h * bytes];
        let mut chroma = vec![0; cw * ch * 2 * bytes];
        if unsafe { eiga_picture(self.eiga, luma.as_mut_ptr(), chroma.as_mut_ptr()) } < 0 {
            return Err(self.error());
        }
        Ok(Frame {
            time: item.time,
            width: w as u32,
            height: h as u32,
            luma,
            chroma,
            chroma_width: cw as u32,
            chroma_height: ch as u32,
            samples: match (bytes, item.low != 0) {
                (2, true) => Samples::Low,
                (2, false) => Samples::High,
                _ => Samples::Eight,
            },
            colour: Colour {
                matrix: match item.matrix {
                    1 => Some(Matrix::Bt601),
                    2 => Some(Matrix::Bt709),
                    3 => Some(Matrix::Bt2020),
                    _ => None,
                },
                full_range: item.full_range != 0,
                transfer: match item.transfer {
                    1 => Transfer::Pq,
                    2 => Transfer::Hlg,
                    _ => Transfer::Standard,
                },
                wide: item.wide != 0,
                depth: item.depth.clamp(8, 16) as u32,
                peak: (item.peak > 0.0).then_some(item.peak as f32),
            },
        })
    }

    fn select(&mut self, track: Option<usize>) {
        if track == self.track {
            return;
        }
        self.track = track;
        if unsafe { eiga_subtitle_select(self.eiga, track.map_or(-1, |t| t as c_int)) } < 0 {
            stage::log_w!("Video", "{}", self.error());
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        unsafe { eiga_close(self.eiga) };
    }
}
