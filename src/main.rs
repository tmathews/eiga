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
use stage::{
    Clock, Config, Draw, Engine, Filter, Fit, Material, Shade, Sprite, Stage, Vfs, Window,
};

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
    Sound,
    Loop,
    CloseAtEnd,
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
        .bind_key(Action::Subtitles, Key::C)
        .bind_key(Action::Sound, Key::A)
        .bind_key(Action::Loop, Key::L)
        .bind_key(Action::CloseAtEnd, Key::E);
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
                          Vorbis. FFmpeg by default, when it is built in.
  --hwdec auto|none|LIST  Which GPU decoders FFmpeg tries, in order: auto
                          is vulkan,vaapi,cuda. Video a GPU can't decode
                          decodes on the CPU.
  --loop                  Start again at the end.
  --stay                  Stay open at the end rather than closing.";

/// GPU decoders FFmpeg tries unless told otherwise, best first.
const HARDWARE: &[&str] = &["vulkan", "vaapi", "cuda"];

/// The shader that turns a picture's planes into colour, built in so it
/// can't go missing.
const YUV_SHADER: &[u8] = include_bytes!("../shaders/yuv.frag.spv");

/// What the command line asked for.
struct Args {
    path: String,
    decoder: Decoder,
    hardware: Vec<String>,
    looping: bool,
    stay: bool,
}

fn parse(rest: &[String]) -> Option<Args> {
    let mut args = Args {
        path: String::new(),
        decoder: Decoder::Auto,
        hardware: HARDWARE.iter().map(|s| s.to_string()).collect(),
        looping: false,
        stay: false,
    };
    let mut path = None;
    let mut it = rest.iter().flat_map(|a| match a.split_once('=') {
        Some((flag, value)) if flag.starts_with("--") => vec![flag.to_string(), value.to_string()],
        _ => vec![a.clone()],
    });
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--decoder" => {
                args.decoder = match it.next()?.as_str() {
                    "rust" => Decoder::Rust,
                    "ffmpeg" => Decoder::Ffmpeg,
                    _ => return None,
                }
            }
            "--hwdec" => {
                args.hardware = match it.next()?.as_str() {
                    "auto" => args.hardware,
                    "none" => Vec::new(),
                    list => list.split(',').map(str::to_string).collect(),
                }
            }
            "--loop" => args.looping = true,
            "--stay" => args.stay = true,
            flag if flag.starts_with("--") => return None,
            _ if path.is_some() => return None,
            _ => path = Some(arg),
        }
    }
    args.path = path?;
    Some(args)
}

/// Draw the picture as large as fits the window, centred, its planes
/// turned into colour by the YUV material.
fn draw(engine: &mut impl Engine<Action>, video: &Video, material: Material) {
    let (Some((luma, chroma, params)), Some([x, y, w, h])) =
        (video.picture(), ui::video_rect(engine, video))
    else {
        return;
    };
    let Some((iw, ih)) = engine.image_size(luma) else {
        return;
    };
    let mut sprite = Sprite::new(luma, [0.0, 0.0, iw as f32, ih as f32], x, y);
    sprite.scale = [w / iw as f32, h / ih as f32];
    sprite.shade = Some(Shade::new(material, params).with_texture(chroma));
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
    let Some(args) = parse(&opts.rest) else {
        eprintln!("{USAGE}\n\n{}", stage::args::USAGE);
        return ExitCode::from(2);
    };
    let path = args.path.as_str();
    let hardware: Vec<&str> = args.hardware.iter().map(String::as_str).collect();
    let mut video = match Video::open(Path::new(path), args.decoder, &hardware) {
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
    video.looping = args.looping;
    let mut vfs = Vfs::new();
    if let Err(e) = vfs.mount_files(&[("shaders/yuv.frag.spv", YUV_SHADER)]) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    let mut stage = Stage::new(&CONFIG, vfs, !opts.mute);
    let mut window = match Window::with_options(&CONFIG, &stage, &opts) {
        Ok(window) => window,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let material = match stage.material("shaders/yuv.frag.spv") {
        Ok(material) => material,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let mut ui = ui::Ui::new(&mut stage);
    ui.close_at_end = !args.stay;
    let mut clock = Clock::new();
    while window.poll(&mut stage) {
        let dt = clock.dt();
        if stage.pressed(Action::Pause) {
            video.toggle_play(&mut stage);
            ui.wake();
        }
        if stage.pressed(Action::Sound) {
            ui.next_sound_track(&mut stage, &mut video);
        }
        if stage.pressed(Action::Loop) {
            ui.toggle_loop(&mut video);
        }
        if stage.pressed(Action::CloseAtEnd) {
            ui.toggle_close_at_end();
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
        // The screen stays on while there is a picture moving to watch.
        stage.keep_awake(!video.paused() && !video.ended());
        let finished = video.ended() && !video.looping && ui.close_at_end;
        if finished || video.error().is_some() {
            stage.quit();
        }
        stage.end_tick();
        stage.clear_draws();
        draw(&mut stage, &video, material);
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
