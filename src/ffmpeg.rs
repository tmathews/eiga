//! FFmpeg as the reader: it takes apart and decodes nearly every file in
//! the wild, and seeks by the file's own index. The C shim beside this
//! crate is the only code that touches FFmpeg's structs.

use std::ffi::{c_char, c_double, c_int, CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::decode::{plain_text, Chunk, Cue, CueBody, Frame, Info, Item, Media};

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
    fn eiga_open(path: *const c_char, info: *mut EigaInfo, err: *mut c_char, len: c_int) -> *mut Eiga;
    fn eiga_next(eiga: *mut Eiga, item: *mut EigaItem) -> c_int;
    fn eiga_picture(eiga: *mut Eiga, dst: *mut u8, width: c_int, height: c_int) -> c_int;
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

pub fn open(path: &Path) -> Result<(Info, Box<dyn Media>), String> {
    let name = path.display();
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|e| format!("{name}: {e}"))?;
    let mut info: EigaInfo = unsafe { std::mem::zeroed() };
    let mut err = [0 as c_char; 256];
    let eiga = unsafe {
        eiga_open(
            c_path.as_ptr(),
            &mut info,
            err.as_mut_ptr(),
            err.len() as c_int,
        )
    };
    if eiga.is_null() {
        return Err(format!("{name}: {}", text(&err)));
    }
    let rate = info.sound_rate.max(0) as u32;
    let reader = Reader {
        eiga,
        rate,
        from: 0.0,
        track: None,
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
            .map(|n| {
                let mut name = [0 as c_char; 96];
                unsafe { eiga_subtitle_name(eiga, n, name.as_mut_ptr(), name.len() as c_int) };
                text(&name)
            })
            .collect(),
    };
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
                1 => {
                    let (w, h) = (item.width.max(0), item.height.max(0));
                    let mut rgba = vec![0; w as usize * h as usize * 4];
                    if unsafe { eiga_picture(self.eiga, rgba.as_mut_ptr(), w, h) } < 0 {
                        return Err(self.error());
                    }
                    return Ok(Some(Item::Frame(Frame {
                        time: item.time,
                        width: w as u32,
                        height: h as u32,
                        rgba,
                    })));
                }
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
}

impl Reader {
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
