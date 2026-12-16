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
    Alpha, Bitmap, Bus, Engine, Filter, GameClock, Image, ImageOptions, SoundHandle, SoundWriter,
};

use crate::decode::{self, Chunk, Cue, CueBody, Decoder, Frame, Info, Item, Source};

/// Seconds of sound kept written ahead: enough to ride out a hitch.
const SOUND_AHEAD: f64 = 0.15;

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
    image: Option<Image>,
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
    pub fn open(path: &Path, decoder: Decoder) -> Result<Video, String> {
        let source = decode::open(path, decoder)?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Video {
            sound_over: source.info.sound.is_none(),
            source,
            seek: 0,
            drained: false,
            image: None,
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

    /// The picture to draw, once the first has decoded.
    pub fn image(&self) -> Option<Image> {
        self.image
    }

    /// Seconds into the file.
    pub fn time(&self) -> f64 {
        self.time
    }

    pub fn paused(&self) -> bool {
        self.paused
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
        self.seek = self.source.seek(time, self.subtitles);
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
        self.sound_over = self.source.info.sound.is_none();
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
        self.feed_sound(engine);
        if !self.paused {
            self.time = self.now();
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
        let bitmap = match Bitmap::rgba(frame.width, frame.height, frame.rgba, Alpha::Premultiplied)
        {
            Ok(bitmap) => bitmap,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        match self.image {
            Some(image) => engine.replace_image(image, bitmap),
            None => {
                let opts = ImageOptions {
                    alpha: Alpha::Premultiplied,
                    filter: Some(Filter::Linear),
                    ..Default::default()
                };
                self.image = Some(engine.insert_image(&self.name, bitmap, opts));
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
        for image in self.image.into_iter().chain(self.cue_image.map(|c| c.0)) {
            engine.free_image(image);
        }
    }
}
