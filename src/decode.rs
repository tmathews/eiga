//! Reads a video file on a thread of its own, and hands the player
//! pictures and sound as fast as it takes them.
//!
//! Decoding a picture can take longer than a frame, so none of it happens
//! on the app's thread. The thread stops and waits once a few pictures are
//! ready, which keeps memory small however long the file is.

use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::thread;

/// How many pictures and runs of sound wait for the player to take them.
const QUEUE: usize = 4;

pub use crate::picture::Frame;

/// A run of decoded sound.
pub struct Chunk {
    /// When its first sample plays, in seconds from the start of the file.
    pub time: f64,
    /// Stereo, interleaved.
    pub samples: Vec<f32>,
}

impl Chunk {
    /// The chunk less what plays before `from`, cut to the sample: sound
    /// from before a time sought is not heard. `None` when all of it is.
    pub fn from(mut self, from: f64, rate: u32) -> Option<Chunk> {
        let rate = f64::from(rate);
        let early = ((from - self.time) * rate).ceil().max(0.0) as usize;
        if early >= self.samples.len() / 2 {
            return None;
        }
        self.samples.drain(..early * 2);
        self.time += early as f64 / rate;
        Some(self)
    }
}

/// A subtitle and when it shows.
pub struct Cue {
    pub start: f64,
    /// `None` shows it until the next cue starts.
    pub end: Option<f64>,
    pub body: CueBody,
}

pub enum CueBody {
    /// Lines of plain text.
    Text(String),
    /// A picture, as discs carry subtitles: straight RGBA of `width` by
    /// `height`, with its top-left at (x, y) on a canvas the size of the
    /// video it was made for.
    Picture {
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        x: f32,
        y: f32,
        canvas: (f32, f32),
    },
    /// Nothing: it only ends the cue before.
    Clear,
}

/// The plain text of a subtitle in ASS markup, the form decoders hand every
/// text subtitle over in: a line of fields, then text with styling in
/// braces.
pub fn plain_text(ass: &str) -> String {
    let mut out = String::new();
    for line in ass.lines().filter(|l| !l.is_empty()) {
        // Eight fields come before the text.
        let text = line.splitn(9, ',').nth(8).unwrap_or(line);
        let text = text
            .replace("\\N", "\n")
            .replace("\\n", "\n")
            .replace("\\h", " ");
        let mut depth = 0;
        if !out.is_empty() {
            out.push('\n');
        }
        for c in text.chars() {
            match c {
                '{' => depth += 1,
                '}' if depth > 0 => depth -= 1,
                _ if depth == 0 => out.push(c),
                _ => {}
            }
        }
    }
    out.trim().to_string()
}

/// What the decoder hands over, in the order the file holds it. Pictures
/// and sound share one queue so that neither can hold the other back: a
/// player short of sound takes whatever comes until sound does.
pub enum Item {
    Frame(Frame),
    Sound(Chunk),
    Subtitle(Cue),
    /// The file has ended. More follows only after a seek.
    End,
    /// Decoding failed, and nothing follows.
    Failed(String),
}

/// What a file holds, known as soon as it opens.
#[derive(Clone, Debug)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    /// Seconds, when the file says.
    pub duration: Option<f64>,
    /// The sound's sample rate, when the file has sound the player can
    /// decode.
    pub sound: Option<u32>,
    /// The codecs' names, and which reader is decoding them.
    pub video_codec: String,
    pub sound_codec: Option<String>,
    pub decoder: &'static str,
    /// A name for each subtitle track the reader can decode.
    pub subtitles: Vec<String>,
    /// A name for each sound track the reader can decode, and the one it
    /// plays unless told otherwise.
    pub sound_tracks: Vec<String>,
    pub sound_track: Option<usize>,
}

/// A file being read and decoded, by whichever reader opened it.
pub trait Media: Send {
    /// The next picture or run of sound, in an order close to the one
    /// they play in; `None` at the end of the file.
    fn next(&mut self) -> Result<Option<Item>, String>;

    /// Get ready to carry on from `time` seconds in: the first picture
    /// after is the one showing then, and the sound starts at that sample.
    /// False when the file has nothing there.
    fn seek(&mut self, time: f64) -> Result<bool, String>;

    /// Hand over cues from this subtitle track from here on, counted as
    /// in [`Info::subtitles`], or none.
    fn subtitles(&mut self, _track: Option<usize>) {}

    /// Hand over sound from this track from here on, counted as in
    /// [`Info::sound_tracks`].
    fn sound(&mut self, _track: usize) {}
}

/// Where to carry on from, and with which tracks.
#[derive(Clone, Copy, Debug)]
pub struct Seek {
    pub time: f64,
    pub subtitles: Option<usize>,
    pub sound: Option<usize>,
}

/// Which reader opens a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Decoder {
    /// FFmpeg when it is built in, and the player's own reader otherwise.
    #[default]
    Auto,
    /// The player's own: Symphonia and libvpx.
    Rust,
    Ffmpeg,
}

/// An open file being decoded. Dropping it stops the thread.
pub struct Source {
    pub info: Info,
    /// Each item with the number of the seek it follows, counted from 0:
    /// the queue still holds items from before a seek when one is asked
    /// for, and the number tells them apart.
    pub items: Receiver<(u64, Item)>,
    seeks: Sender<(u64, Seek)>,
    seek: u64,
}

impl Source {
    /// Carry on from where `to` says. Returns the number items from there
    /// on carry.
    pub fn seek(&mut self, to: Seek) -> u64 {
        self.seek += 1;
        // The thread is gone only after a failure, which the player has
        // been told of.
        let _ = self.seeks.send((self.seek, to));
        self.seek
    }
}

/// Open the file at `path` and start decoding it, its video on the first
/// of the GPU devices in `hardware` that can where the reader is able to.
/// Problems with the file itself are found here, before a thread starts.
pub fn open(path: &Path, decoder: Decoder, hardware: &[&str]) -> Result<Source, String> {
    let _ = hardware;
    let (info, mut media) = match decoder {
        Decoder::Rust => crate::native::open(path)?,
        #[cfg(feature = "ffmpeg")]
        Decoder::Auto | Decoder::Ffmpeg => crate::ffmpeg::open(path, hardware)?,
        #[cfg(not(feature = "ffmpeg"))]
        Decoder::Auto => crate::native::open(path)?,
        #[cfg(not(feature = "ffmpeg"))]
        Decoder::Ffmpeg => return Err("built without FFmpeg".into()),
    };
    let (tx, items) = mpsc::sync_channel(QUEUE);
    let (seeks, seeks_rx) = mpsc::channel();
    thread::Builder::new()
        .name("video".into())
        .spawn(move || {
            let mut seek = 0;
            if let Err(e) = run(media.as_mut(), &mut seek, &tx, &seeks_rx) {
                let _ = tx.send((seek, Item::Failed(e)));
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Source {
        info,
        items,
        seeks,
        seek: 0,
    })
}

/// Decode until the player lets go, starting again from wherever it asks
/// to seek to. `seek` is the number of the seek being played from.
fn run(
    media: &mut dyn Media,
    seek: &mut u64,
    items: &SyncSender<(u64, Item)>,
    seeks: &Receiver<(u64, Seek)>,
) -> Result<(), String> {
    let mut ended = false;
    loop {
        // At the end of the file there is nothing to do but wait for a
        // seek. Only the last asked for matters.
        let mut asked = None;
        if ended {
            match seeks.recv() {
                Ok(seek) => asked = Some(seek),
                Err(_) => return Ok(()),
            }
        }
        loop {
            match seeks.try_recv() {
                Ok(seek) => asked = Some(seek),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        let item = match asked {
            Some((number, to)) => {
                *seek = number;
                media.subtitles(to.subtitles);
                if let Some(track) = to.sound {
                    media.sound(track);
                }
                ended = !media.seek(to.time)?;
                if !ended {
                    continue;
                }
                Item::End
            }
            None => match media.next()? {
                Some(item) => item,
                None => {
                    ended = true;
                    Item::End
                }
            },
        };
        // Waits here while the player has enough.
        if items.send((*seek, item)).is_err() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_markup_is_taken_out() {
        let ass =
            "0,0,Default,,0,0,0,,{\\i1}Hello,{\\i0} there\\Nfriend\n1,0,Default,,0,0,0,,Second";
        assert_eq!(plain_text(ass), "Hello, there\nfriend\nSecond");
    }

    #[test]
    fn sound_before_a_seek_is_cut_to_the_sample() {
        let chunk = |time| Chunk {
            time,
            samples: (0..20).map(|i| i as f32).collect(),
        };
        // Ten frames at ten a second, starting at 1.0: 1.35 falls in the
        // fourth.
        let cut = chunk(1.0).from(1.35, 10).unwrap();
        assert_eq!(cut.samples[0], 8.0);
        assert!((cut.time - 1.4).abs() < 1e-9);
        assert_eq!(chunk(1.0).from(0.5, 10).unwrap().samples.len(), 20);
        assert!(chunk(1.0).from(2.0, 10).is_none());
    }
}
