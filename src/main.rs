//! Plays a video file in a window: `eiga FILE`, with controls over
//! the picture and keys for the same things.

#![cfg_attr(not(feature = "ffmpeg"), allow(dead_code))]

mod decode;
#[cfg(feature = "ffmpeg")]
mod ffmpeg;
mod native;
mod picture;
mod player;
mod ui;
mod vpx;

use std::path::Path;
use std::process::ExitCode;

use stage::input::{InputMap, Key};
use stage::{Clock, Config, Draw, Engine, Filter, Fit, Sprite, Stage, Vfs, Window};

use decode::Decoder;
use player::Video;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Action {
    Pause,
    Back,
    Forward,
    Restart,
    Fullscreen,
    Mute,
    Louder,
    Quieter,
    Subtitles,
}

/// Seconds a press of Left or Right moves.
const STEP: f64 = 5.0;

fn bindings(map: &mut InputMap<Action>) {
    map.bind_key(Action::Pause, Key::Space)
        .bind_key(Action::Back, Key::Left)
        .bind_key(Action::Forward, Key::Right)
        .bind_key(Action::Restart, Key::Home)
        .bind_key(Action::Fullscreen, Key::F)
        .bind_key(Action::Mute, Key::M)
        .bind_key(Action::Louder, Key::Up)
        .bind_key(Action::Quieter, Key::Down)
        .bind_key(Action::Subtitles, Key::C);
}

const CONFIG: Config<Action> = Config {
    title: "Eiga",
    app_id: "stage.eiga",
    window: (960, 540),
    fit: Fit::Window,
    width: 960.0,
    height: 540.0,
    clear: [0.0, 0.0, 0.0, 1.0],
    filter: Filter::Linear,
    images: "images",
    audio: "audio",
    font: None,
    volume: 1.0,
    fallback_fonts: &[],
    bindings,
    quit: &[Key::Escape],
};

const USAGE: &str = "usage: eiga [flags] FILE

  --decoder rust|ffmpeg   Which reader opens the file. FFmpeg plays nearly
                          anything; the player's own reads VP8 or VP9 with
                          Vorbis. FFmpeg by default, when it is built in.";

/// Draw the picture as large as fits the window, centred.
fn draw(engine: &mut impl Engine<Action>, video: &Video) {
    let (Some(image), Some([x, y, w, _])) = (video.image(), ui::video_rect(engine, video)) else {
        return;
    };
    let Some((iw, ih)) = engine.image_size(image) else {
        return;
    };
    let mut sprite = Sprite::new(image, [0.0, 0.0, iw as f32, ih as f32], x, y);
    sprite.scale = [w / iw as f32; 2];
    engine.draw(Draw::Sprite(sprite));
}

fn main() -> ExitCode {
    stage::log::init();
    let opts = match stage::args::Options::parse() {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("{e}\n\n{USAGE}\n\n{}", stage::args::USAGE);
            return ExitCode::from(2);
        }
    };
    let (path, decoder) = match opts.rest.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [path] => (path, Decoder::Auto),
        ["--decoder", "rust", path] | ["--decoder=rust", path] => (path, Decoder::Rust),
        ["--decoder", "ffmpeg", path] | ["--decoder=ffmpeg", path] => (path, Decoder::Ffmpeg),
        _ => {
            eprintln!("{USAGE}\n\n{}", stage::args::USAGE);
            return ExitCode::from(2);
        }
    };
    let mut video = match Video::open(Path::new(path), decoder) {
        Ok(video) => video,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let info = video.info();
    stage::log_i!(
        "Video",
        "{path}: {} {}x{}, {}, {}, read by {}",
        info.video_codec,
        info.width,
        info.height,
        info.duration
            .map_or("unknown length".into(), |d| format!("{d:.2}s")),
        match (&info.sound_codec, info.sound) {
            (Some(codec), Some(rate)) => format!("{codec} at {rate} Hz"),
            _ => "no sound".into(),
        },
        info.decoder,
    );
    let mut stage = Stage::new(&CONFIG, Vfs::new(), !opts.mute);
    let mut window = match Window::with_options(&CONFIG, &stage, &opts) {
        Ok(window) => window,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let mut ui = ui::Ui::new(&mut stage);
    let mut clock = Clock::new();
    while window.poll(&mut stage) {
        let dt = clock.dt();
        if stage.pressed(Action::Pause) {
            video.set_paused(!video.paused());
            ui.wake();
        }
        if stage.pressed(Action::Mute) {
            ui.toggle_mute(&mut stage, &mut video);
        }
        for (action, by) in [(Action::Louder, 0.05), (Action::Quieter, -0.05)] {
            if stage.pressed(action) {
                ui.nudge_volume(&mut stage, &mut video, by);
            }
        }
        if stage.pressed(Action::Subtitles) {
            ui.next_subtitles(&mut stage, &mut video);
        }
        let to = [
            (Action::Back, video.time() - STEP),
            (Action::Forward, video.time() + STEP),
            (Action::Restart, 0.0),
        ];
        for (action, time) in to {
            if stage.pressed(action) {
                video.seek(&mut stage, time);
                ui.wake();
            }
        }
        if stage.pressed(Action::Fullscreen) {
            let on = !stage.fullscreen();
            stage.set_fullscreen(on);
        }
        ui.update(&mut stage, &mut video, dt);
        video.update(&mut stage);
        if video.ended() || video.error().is_some() {
            stage.quit();
        }
        stage.end_tick();
        stage.clear_draws();
        draw(&mut stage, &video);
        ui.draw(&mut stage, &video);
        if let Err(e) = window.present(&stage) {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    }
    stage::log_i!(
        "Video",
        "stopped at {:.2}s, {} pictures skipped",
        video.time(),
        video.skipped
    );
    let failed = video.error().is_some();
    video.close(&mut stage);
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
