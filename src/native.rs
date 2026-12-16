//! The player's own reader: Symphonia takes the file apart and decodes
//! Vorbis, and libvpx decodes VP8 and VP9. This is the path that grows
//! toward decoding in Rust alone.

use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::thread;

use symphonia::core::codecs::audio::well_known::CODEC_ID_VORBIS;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::video::well_known::{CODEC_ID_VP8, CODEC_ID_VP9};
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::TimeBase;

use crate::decode::{Chunk, Frame, Info, Item, Media};
use crate::picture::VideoDecoder;
use crate::vpx;

/// Seconds of sound decoded ahead of a time sought, and dropped: a sound
/// decoder's first packets after a jump come out wrong.
const SOUND_LEAD: f64 = 0.1;

struct Track {
    id: u32,
    time_base: TimeBase,
}

impl Track {
    /// When a packet starts and ends, in seconds.
    fn span(&self, packet: &Packet) -> (f64, f64) {
        let start = self.time_base.calc_time_saturating(packet.pts);
        let length = self.time_base.calc_duration_saturating(packet.dur);
        let start = start.as_secs_f64();
        (start, start + length.as_secs_f64())
    }
}

struct Reader {
    path: PathBuf,
    format: Box<dyn FormatReader>,
    video: Track,
    codec: vpx::Codec,
    pictures: Box<dyn VideoDecoder>,
    sound: Option<(Track, Box<dyn AudioDecoder>, u32)>,
    /// When each keyframe shows, in order: found on the first seek.
    keyframes: Option<Vec<f64>>,
    /// Pictures decoded and not yet handed over: a packet can hold two.
    ready: VecDeque<Frame>,
    /// When the last video packet read shows.
    at: f64,
    /// After a seek, the time asked for: what comes before is decoded but
    /// not handed over.
    from: f64,
    /// After a seek, the keyframe decoding starts again at: video packets
    /// before it are passed over.
    keyframe: Option<f64>,
}

fn probe(path: &Path) -> Result<Box<dyn FormatReader>, String> {
    let name = path.display();
    let file = File::open(path).map_err(|e| format!("{name}: {e}"))?;
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let source = MediaSourceStream::new(Box::new(file), Default::default());
    symphonia::default::get_probe()
        .probe(
            &hint,
            source,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| format!("{name}: {e}"))
}

/// The next packet, or `None` at the end of the file.
fn next_packet(format: &mut dyn FormatReader) -> Result<Option<Packet>, String> {
    match format.next_packet() {
        Ok(packet) => Ok(packet),
        Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Open the file at `path`, if it holds what this reader decodes.
pub fn open(path: &Path) -> Result<(Info, Box<dyn Media>), String> {
    let name = path.display();
    let format = probe(path)?;
    let track = format
        .default_track(TrackType::Video)
        .ok_or_else(|| format!("{name}: no video track"))?;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.video())
        .ok_or_else(|| format!("{name}: no video track"))?;
    let codec = match params.codec {
        CODEC_ID_VP8 => vpx::Codec::Vp8,
        CODEC_ID_VP9 => vpx::Codec::Vp9,
        other => return Err(format!("{name}: video codec {other} is not supported")),
    };
    let time_base = |t: &symphonia::core::formats::Track| {
        t.time_base
            .ok_or_else(|| format!("{name}: a track has no time base"))
    };
    let video = Track {
        id: track.id,
        time_base: time_base(track)?,
    };
    let threads = thread::available_parallelism().map_or(1, |n| n.get().min(8) as u32);
    let pictures = Box::new(vpx::Decoder::new(codec, threads)?);

    // Sound the player can't decode is left out rather than failing the
    // file: the picture still plays.
    let mut sound = None;
    if let Some(track) = format.default_track(TrackType::Audio) {
        let params = track.codec_params.as_ref().and_then(|p| p.audio());
        match (params, params.and_then(|p| p.sample_rate)) {
            (Some(params), Some(rate)) if params.codec == CODEC_ID_VORBIS => {
                let decoder = symphonia::default::get_codecs()
                    .make_audio_decoder(params, &AudioDecoderOptions::default())
                    .map_err(|e| format!("{name}: {e}"))?;
                let track = Track {
                    id: track.id,
                    time_base: time_base(track)?,
                };
                sound = Some((track, decoder, rate));
            }
            (Some(params), _) => {
                stage::log_w!(
                    "Video",
                    "{name}: sound codec {} is not supported",
                    params.codec
                )
            }
            _ => {}
        }
    }

    let media = format.media_info();
    let duration = match (media.time_base, media.duration) {
        (Some(tb), Some(d)) => Some(tb.calc_duration_saturating(d).as_secs_f64()),
        _ => None,
    };
    let info = Info {
        width: u32::from(params.width.unwrap_or(0)),
        height: u32::from(params.height.unwrap_or(0)),
        duration,
        sound: sound.as_ref().map(|s| s.2),
        video_codec: format!("{codec:?}").to_lowercase(),
        sound_codec: sound.as_ref().map(|_| "vorbis".into()),
        decoder: "rust",
        subtitles: Vec::new(),
    };

    let reader = Reader {
        path: path.to_owned(),
        format,
        video,
        codec,
        pictures,
        sound,
        keyframes: None,
        ready: VecDeque::new(),
        at: 0.0,
        from: 0.0,
        keyframe: None,
    };
    Ok((info, Box::new(reader)))
}

impl Media for Reader {
    fn next(&mut self) -> Result<Option<Item>, String> {
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Ok(Some(Item::Frame(frame)));
            }
            let Some(packet) = next_packet(self.format.as_mut())? else {
                return Ok(None);
            };
            if let Some(chunk) = self.decode(packet)? {
                return Ok(Some(Item::Sound(chunk)));
            }
        }
    }

    /// Get ready to carry on from `time`; false when the file has nothing
    /// there.
    ///
    /// A picture builds on those since the last keyframe, so decoding
    /// starts at the keyframe before `time` and the pictures between are
    /// decoded and dropped. The file's reader can't be trusted to seek: it
    /// lands in the wrong place or refuses. So the file is read forward to
    /// the keyframe instead, from its start when the keyframe is behind.
    fn seek(&mut self, time: f64) -> Result<bool, String> {
        if self.keyframes.is_none() {
            self.keyframes = Some(self.find_keyframes()?);
        }
        let keyframes = self.keyframes.as_deref().unwrap_or_default();
        let before = keyframes.partition_point(|&k| k <= time);
        let Some(&keyframe) = keyframes.get(before.saturating_sub(1)) else {
            return Ok(false);
        };
        if keyframe <= self.at {
            self.format = probe(&self.path)?;
        }
        if let Some((_, decoder, _)) = &mut self.sound {
            decoder.reset();
        }
        self.ready.clear();
        self.from = time;
        self.keyframe = Some(keyframe);
        Ok(true)
    }
}

impl Reader {
    /// Read the whole file for when its keyframes show. The file has an
    /// index of them, but its reader keeps that to itself.
    fn find_keyframes(&self) -> Result<Vec<f64>, String> {
        let mut format = probe(&self.path)?;
        let mut times = Vec::new();
        while let Some(packet) = next_packet(format.as_mut())? {
            if packet.track_id == self.video.id && self.codec.is_keyframe(&packet.data) {
                times.push(self.video.span(&packet).0);
            }
        }
        Ok(times)
    }

    /// Decode a packet: its pictures go to `ready`, its sound is returned.
    fn decode(&mut self, packet: Packet) -> Result<Option<Chunk>, String> {
        if packet.track_id == self.video.id {
            let (time, end) = self.video.span(&packet);
            self.at = time;
            if self.keyframe.is_some_and(|k| time < k) {
                return Ok(None);
            }
            self.keyframe = None;
            // Before the time sought: decoded for the pictures after it.
            let wanted = !(end <= self.from && time < self.from);
            let ready = &mut self.ready;
            self.pictures.decode(&packet.data, &mut |picture| {
                if !wanted {
                    return;
                }
                let mut rgba = Vec::new();
                picture.to_rgba(&mut rgba);
                ready.push_back(Frame {
                    time,
                    width: picture.width as u32,
                    height: picture.height as u32,
                    rgba,
                });
            })?;
            return Ok(None);
        }
        let Some((track, decoder, rate)) = &mut self.sound else {
            return Ok(None);
        };
        if packet.track_id != track.id {
            return Ok(None);
        }
        // Read past on the way to a seek, less a moment the decoder needs
        // to get going again.
        let (start, end) = track.span(&packet);
        if end < self.from - SOUND_LEAD {
            return Ok(None);
        }
        let buf = match decoder.decode(&packet) {
            Ok(buf) => buf,
            // A damaged packet is skipped rather than ending the file.
            Err(Error::DecodeError(_)) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let channels = buf.spec().channels().count();
        if channels == 0 || buf.frames() == 0 {
            return Ok(None);
        }
        let mut samples = Vec::new();
        buf.copy_to_vec_interleaved(&mut samples);
        let stereo = samples
            .chunks_exact(channels)
            .flat_map(|f| [f[0], f[channels.min(2) - 1]])
            .collect();
        let chunk = Chunk {
            time: start,
            samples: stereo,
        };
        Ok(chunk.from(self.from, *rate))
    }
}
