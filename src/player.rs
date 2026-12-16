//! A video playing into a Stage image, in step with its sound.
//!
//! The sound is the clock. Sound has to play at an even pace or it is
//! heard, while a picture shown a few milliseconds off is not seen, so the
//! player writes the sound to a stream and shows whichever picture belongs
//! to the moment the stream has reached. A file without sound follows the
//! app's own clock instead.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::TryRecvError;

use stage::{
    Alpha, Bitmap, Bus, Engine, Filter, GameClock, Image, ImageOptions, PlaneFormat, SoundHandle,
    SoundWriter,
};

use crate::decode::{self, Chunk, Cue, CueBody, Decoder, Frame, Info, Item, Seek, Source};
use crate::picture::Samples;

/// Seconds of sound kept written ahead: enough to ride out a hitch.
const SOUND_AHEAD: f64 = 0.15;

/// The most silence put before sound that starts late: past this, the
/// sound is taken to start where it says.
const MAX_LEAD: f64 = 10.0;

/// Pictures kept ready: enough to ride out a slow one.
const FRAMES_AHEAD: usize = 4;

/// Sets one video's image name apart from the next's.
static NEXT_ID: AtomicU32 = AtomicU32::new(0);

pub struct Video {
    source: Source,
    /// The number of the seek being played from: items from before it are
    /// dropped as they arrive.
    seek: u64,
    /// The decoder has handed over the rest of the file.
    drained: bool,
    /// The picture's brightness and colour planes, and the shader's
    /// parameters for them.
    planes: Option<(Image, Image)>,
    params: [f32; 20],
    /// Nothing has shown since opening or seeking: the first picture to
    /// come shows at once, so there is something to see while sound starts.
    fresh: bool,
    name: String,
    /// Pictures not yet due, in order.
    frames: VecDeque<Frame>,
    stream: Option<(SoundHandle, SoundWriter)>,
    /// Sound not yet written, in order, and how much of the first has been.
    chunks: VecDeque<Chunk>,
    written: usize,
    /// When the stream's first sample plays, in the file's time.
    sound_start: Option<f64>,
    sound_over: bool,
    /// The app's clock and the file time it started at, once playback
    /// follows it: a file without sound, or one whose sound ended first.
    free: Option<(f64, GameClock)>,
    paused: bool,
    /// The time shown, held while paused.
    time: f64,
    error: Option<String>,
    volume: f32,
    /// The subtitle track showing, counted as in the file's info.
    subtitles: Option<usize>,
    /// The sound track playing, and one asked for that the decoder has
    /// yet to be told of.
    sound_track: Option<usize>,
    new_sound_track: bool,
    /// Start again from the beginning at the end.
    pub looping: bool,
    /// Cues not yet over, in the order they start.
    cues: VecDeque<Cue>,
    /// The image a picture subtitle draws from, and the start of the cue
    /// it holds.
    cue_image: Option<(Image, f64)>,
    /// Pictures passed over because a later one was already due.
    pub skipped: u32,
}

impl Video {
    /// Open the file at `path` and start decoding it in the background.
    pub fn open(path: &Path, decoder: Decoder, hardware: &[&str]) -> Result<Video, String> {
        let source = decode::open(path, decoder, hardware)?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Video {
            sound_over: source.info.sound_track.is_none(),
            sound_track: source.info.sound_track,
            new_sound_track: false,
            looping: false,
            source,
            seek: 0,
            drained: false,
            planes: None,
            params: [0.0; 20],
            fresh: true,
            name: format!("video:{id}"),
            frames: VecDeque::new(),
            stream: None,
            chunks: VecDeque::new(),
            written: 0,
            sound_start: None,
            free: None,
            paused: false,
            time: 0.0,
            error: None,
            volume: 1.0,
            subtitles: None,
            cues: VecDeque::new(),
            cue_image: None,
            skipped: 0,
        })
    }

    pub fn info(&self) -> &Info {
        &self.source.info
    }

    /// The picture to draw, once the first has decoded: its brightness and
    /// colour planes, and the parameters `yuv.frag` takes to turn them
    /// into colour.
    pub fn picture(&self) -> Option<(Image, Image, &[f32; 20])> {
        let (luma, chroma) = self.planes?;
        Some((luma, chroma, &self.params))
    }

    /// Seconds into the file.
    pub fn time(&self) -> f64 {
        self.time
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    /// Pause or carry on, and from the end start again.
    pub fn toggle_play<A>(&mut self, engine: &mut impl Engine<A>) {
        if self.ended() {
            self.seek(engine, 0.0);
            self.set_paused(false);
        } else {
            self.set_paused(!self.paused);
        }
    }

    /// Hold the picture and the sound where they are, or carry on.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if let Some((_, writer)) = &mut self.stream {
            writer.set_paused(paused);
        }
        if let Some((_, clock)) = &mut self.free {
            match paused {
                true => clock.pause(),
                false => clock.resume(),
            }
        }
    }

    /// Carry on from `time` seconds into the file. The picture there shows
    /// at once, paused or not.
    pub fn seek<A>(&mut self, engine: &mut impl Engine<A>, time: f64) {
        let end = self.source.info.duration.unwrap_or(f64::MAX);
        let time = time.clamp(0.0, end);
        self.seek = self.source.seek(Seek {
            time,
            subtitles: self.subtitles,
            sound: self.sound_track.filter(|_| self.new_sound_track),
        });
        self.new_sound_track = false;
        self.drained = false;
        self.cues.clear();
        self.frames.clear();
        self.chunks.clear();
        self.written = 0;
        // Sound already written belongs to the old place: a new stream
        // starts clean.
        if let Some((handle, _)) = self.stream.take() {
            engine.stop(handle, 0.0);
        }
        self.sound_start = None;
        self.sound_over = self.sound_track.is_none();
        self.free = None;
        self.fresh = true;
        self.time = time;
    }

    /// How loud the sound plays: 1 as the file has it, 0 silent.
    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn set_volume<A>(&mut self, engine: &mut impl Engine<A>, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        if let Some((handle, _)) = &self.stream {
            engine.set_sound_volume(*handle, self.volume, 0.03);
        }
    }

    /// The subtitle track showing.
    pub fn subtitles(&self) -> Option<usize> {
        self.subtitles
    }

    /// Show a subtitle track, counted as in the file's info, or none. The
    /// file is read again from here, so a cue already on screen shows.
    pub fn set_subtitles<A>(&mut self, engine: &mut impl Engine<A>, track: Option<usize>) {
        if track != self.subtitles {
            self.subtitles = track;
            self.seek(engine, self.time);
        }
    }

    /// The sound track playing.
    pub fn sound_track(&self) -> Option<usize> {
        self.sound_track
    }

    /// Play another sound track, counted as in the file's info. The file
    /// is read again from here.
    pub fn set_sound_track<A>(&mut self, engine: &mut impl Engine<A>, track: usize) {
        if Some(track) != self.sound_track && track < self.source.info.sound_tracks.len() {
            self.sound_track = Some(track);
            self.new_sound_track = true;
            self.seek(engine, self.time);
        }
    }

    /// The cue showing now.
    fn cue(&self) -> Option<&Cue> {
        // The last to have started, unless it is over.
        let cue = self
            .cues
            .iter()
            .take_while(|c| c.start <= self.time)
            .last()?;
        cue.end.is_none_or(|end| self.time < end).then_some(cue)
    }

    /// The subtitle text to show now.
    pub fn subtitle_text(&self) -> Option<&str> {
        match &self.cue()?.body {
            CueBody::Text(text) if !text.is_empty() => Some(text),
            _ => None,
        }
    }

    /// The subtitle picture to show now: its image, its place and size on
    /// a canvas, and the canvas's size.
    pub fn subtitle_picture(&self) -> Option<(Image, [f32; 4], (f32, f32))> {
        let cue = self.cue()?;
        let CueBody::Picture {
            width,
            height,
            x,
            y,
            canvas,
            ..
        } = &cue.body
        else {
            return None;
        };
        let (image, start) = self.cue_image?;
        (start == cue.start).then_some((image, [*x, *y, *width as f32, *height as f32], *canvas))
    }

    /// Drop the cues that are over, and upload the picture of the one
    /// showing.
    fn update_cues<A>(&mut self, engine: &mut impl Engine<A>) {
        while self.cues.len() > 1 && self.cues[1].start <= self.time {
            self.cues.pop_front();
        }
        let Some(cue) = self.cue() else {
            return;
        };
        let CueBody::Picture {
            rgba,
            width,
            height,
            ..
        } = &cue.body
        else {
            return;
        };
        if self.cue_image.is_some_and(|(_, start)| start == cue.start) {
            return;
        }
        let Ok(bitmap) = Bitmap::rgba(*width, *height, rgba.clone(), Alpha::Straight) else {
            return;
        };
        let start = cue.start;
        let image = match self.cue_image {
            Some((image, _)) => {
                engine.replace_image(image, bitmap);
                image
            }
            None => {
                let opts = ImageOptions {
                    filter: Some(Filter::Linear),
                    ..Default::default()
                };
                engine.insert_image(&format!("{}:subtitle", self.name), bitmap, opts)
            }
        };
        self.cue_image = Some((image, start));
    }

    /// Whether every picture has shown and the sound has played out.
    pub fn ended(&self) -> bool {
        self.drained && self.frames.is_empty() && self.sound_over
    }

    /// What stopped playback early, if anything did.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Call once a frame: feeds the sound, and shows the picture that is
    /// due.
    pub fn update<A>(&mut self, engine: &mut impl Engine<A>) {
        if self.looping && self.ended() {
            self.seek(engine, 0.0);
        }
        self.feed_sound(engine);
        // Held at the end, for a player that stays open there.
        if !self.paused && !self.ended() {
            let end = self.source.info.duration.unwrap_or(f64::MAX);
            self.time = self.now().min(end);
        }
        self.fill();
        let mut due = None;
        while let Some(next) = self.frames.front() {
            if !self.fresh && (self.paused || next.time > self.time) {
                break;
            }
            if due.is_some() {
                self.skipped += 1;
            }
            due = self.frames.pop_front();
            self.fresh = false;
        }
        if let Some(frame) = due {
            self.show(engine, frame);
        }
        self.update_cues(engine);
    }

    /// Take pictures from the decoder until enough are held.
    fn fill(&mut self) {
        if stage::clock::is_virtual() {
            // Which picture is due is known once a later one is held.
            while !self.frames.back().is_some_and(|f| f.time > self.time) && self.take() {}
        } else {
            while self.frames.len() < FRAMES_AHEAD && self.take() {}
        }
    }

    /// Take the next thing the decoder has; false when it has nothing.
    ///
    /// A headless run steps time faster than a file decodes, so there this
    /// waits for the decoder: every run then shows the same picture on the
    /// same frame, and only the end of the file gives nothing.
    fn take(&mut self) -> bool {
        loop {
            if self.drained {
                return false;
            }
            let item = if stage::clock::is_virtual() {
                self.source.items.recv().ok()
            } else {
                match self.source.items.try_recv() {
                    Ok(item) => Some(item),
                    Err(TryRecvError::Empty) => return false,
                    Err(TryRecvError::Disconnected) => None,
                }
            };
            match item {
                // From before the last seek.
                Some((seek, _)) if seek != self.seek => continue,
                Some((_, Item::Frame(frame))) => self.frames.push_back(frame),
                Some((_, Item::Sound(chunk))) => self.chunks.push_back(chunk),
                Some((_, Item::Subtitle(cue))) => self.cues.push_back(cue),
                Some((_, Item::End)) | None => self.drained = true,
                Some((_, Item::Failed(e))) => {
                    stage::log_e!("Video", "{e}");
                    self.error = Some(e);
                    self.drained = true;
                }
            }
            return !self.drained;
        }
    }

    fn show<A>(&mut self, engine: &mut impl Engine<A>, frame: Frame) {
        if self.free.is_none() && self.sound_over {
            // After a seek the picture showing started a little before the
            // time asked for.
            self.free = Some((frame.time.max(self.time), self.clock()));
        }
        self.params = frame.params();
        let deep = frame.samples != Samples::Eight;
        let (one, two) = match deep {
            true => (PlaneFormat::R16, PlaneFormat::Rg16),
            false => (PlaneFormat::R8, PlaneFormat::Rg8),
        };
        let planes = Bitmap::plane(frame.width, frame.height, one, frame.luma).and_then(|luma| {
            let chroma = Bitmap::plane(frame.chroma_width, frame.chroma_height, two, frame.chroma)?;
            Ok((luma, chroma))
        });
        let (luma, chroma) = match planes {
            Ok(planes) => planes,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        match self.planes {
            Some((a, b)) => {
                engine.replace_image(a, luma);
                engine.replace_image(b, chroma);
            }
            None => {
                let opts = ImageOptions {
                    filter: Some(Filter::Linear),
                    ..Default::default()
                };
                let a = engine.insert_image(&format!("{}:luma", self.name), luma, opts);
                let b = engine.insert_image(&format!("{}:chroma", self.name), chroma, opts);
                self.planes = Some((a, b));
            }
        }
    }

    /// Keep the stream topped up, and notice when the sound has all played.
    fn feed_sound<A>(&mut self, engine: &mut impl Engine<A>) {
        let Some(rate) = self.source.info.sound else {
            return;
        };
        if self.sound_over {
            return;
        }
        // Stage plays eight streams at once: one let go of, as seeks in
        // quick succession can cause, is made again.
        if self.stream.as_ref().is_some_and(|(_, w)| w.ended()) {
            self.stream = None;
            self.sound_start = None;
        }
        if self.stream.is_none() {
            let (handle, mut writer) = engine.stream(Bus::Music, rate, 2);
            writer.set_paused(self.paused);
            engine.set_sound_volume(handle, self.volume, 0.0);
            self.stream = Some((handle, writer));
        }
        loop {
            let (_, writer) = self.stream.as_mut().expect("made above");
            let short = SOUND_AHEAD - writer.queued();
            if short <= 0.0 {
                break;
            }
            let Some(chunk) = self.chunks.front() else {
                if !self.take() {
                    break;
                }
                continue;
            };
            // Sound that starts after the picture, as some files' does, is
            // led by silence: the stream is the clock, and the pictures
            // before the sound would otherwise be passed over.
            let gap = chunk.time - self.time;
            if self.sound_start.is_none() && self.written == 0 && gap > 0.01 && gap < MAX_LEAD {
                let frames = (gap * f64::from(rate)).round() as usize;
                self.chunks.push_front(Chunk {
                    time: self.time,
                    samples: vec![0.0; frames * 2],
                });
                continue;
            }
            let within = (self.written / 2) as f64 / f64::from(rate);
            self.sound_start.get_or_insert(chunk.time + within);
            let want = (short * f64::from(rate)).ceil() as usize * 2;
            let end = (self.written + want).min(chunk.samples.len());
            let taken = writer.write(&chunk.samples[self.written..end]);
            self.written += taken;
            if self.written >= chunk.samples.len() {
                self.chunks.pop_front();
                self.written = 0;
            }
            // Full, or the output has not opened yet.
            if taken == 0 {
                break;
            }
        }
        // The picture outlasts the sound: carry on by the app's clock.
        let (_, writer) = self.stream.as_ref().expect("made above");
        if self.drained && self.chunks.is_empty() && writer.queued() == 0.0 {
            self.sound_over = true;
            self.free = Some((self.now(), self.clock()));
        }
    }

    /// The app's clock from zero, held if playback is.
    fn clock(&self) -> GameClock {
        let mut clock = GameClock::new();
        if self.paused {
            clock.pause();
        }
        clock
    }

    fn now(&self) -> f64 {
        match (&self.free, &self.stream) {
            (Some((from, clock)), _) => from + clock.time(),
            (None, Some((_, writer))) => match self.sound_start {
                Some(start) => start + writer.played(),
                None => self.time,
            },
            (None, None) => self.time,
        }
    }

    /// Stop the sound and let go of the picture.
    pub fn close<A>(self, engine: &mut impl Engine<A>) {
        if let Some((handle, _)) = &self.stream {
            engine.stop(*handle, 0.05);
        }
        let planes = self.planes.into_iter().flat_map(|(a, b)| [a, b]);
        for image in planes.chain(self.cue_image.map(|c| c.0)) {
            engine.free_image(image);
        }
    }
}
