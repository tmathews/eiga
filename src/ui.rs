//! The controls over the picture: a scrubber line with a notch, and a row
//! of buttons under it. They fade away while the video plays untouched,
//! and come back when the pointer moves.

use stage::input::MouseButton;
use stage::{Align, Draw, Engine, Icon, Label, RoundRect, Sprite};

use crate::player::Video;

/// Space left around the controls.
const MARGIN: f32 = 32.0;
/// A button's box, and the icon inside it.
const BUTTON: f32 = 52.0;
const ICON: f32 = 36.0;
/// From the window's bottom up to the scrubber line.
const SCRUB_UP: f32 = MARGIN + BUTTON + 14.0;
/// How far above and below its line the scrubber takes the pointer.
const SCRUB_REACH: f32 = 12.0;
/// The volume bar's length once open, and the space before and after it.
const VOLUME_BAR: f32 = 96.0;
const VOLUME_LEAD: f32 = 6.0;
const VOLUME_TAIL: f32 = 14.0;
const MENU_ROW: f32 = 38.0;
/// Text sizes: the time, a menu's rows, and a notice.
const TIME_SIZE: f32 = 19.0;
const MENU_SIZE: f32 = 16.0;
const NOTICE_SIZE: f32 = 18.0;
/// Seconds a notice shows for.
const NOTICE_TIME: f32 = 1.5;
/// Seconds without the pointer moving before the controls fade.
const LINGER: f32 = 2.5;
/// Seconds between seeks while the scrubber is dragged: each one restarts
/// decoding, so they are spaced out.
const SCRUB_EVERY: f32 = 0.15;

const WHITE: u32 = 0xFFFFFF;
const ACCENT: u32 = 0xFF2B2B;

/// Sharp icons: straight edges and square joins, on a 24 by 24 grid. Only
/// the speaker's waves are curved, as sound is drawn.
macro_rules! svg {
    ($body:literal) => {
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="white" stroke="white" stroke-width="0" stroke-linejoin="miter" stroke-linecap="butt">"#,
            $body,
            "</svg>"
        )
        .as_bytes()
    };
}
const ICONS: [(&str, &[u8]); 7] = [
    ("play", svg!(r#"<path d="M6 4l14 8-14 8z"/>"#)),
    ("pause", svg!(r#"<path d="M5 4h5v16H5zM14 4h5v16h-5z"/>"#)),
    (
        "volume",
        svg!(
            r#"<path d="M3 9h4l5-5v16l-5-5H3z"/><path d="M15 8.5a5 5 0 0 1 0 7M17.5 5a9.5 9.5 0 0 1 0 14" fill="none" stroke-width="2"/>"#
        ),
    ),
    (
        "muted",
        svg!(
            r#"<path d="M3 9h4l5-5v16l-5-5H3z"/><path d="M15 9l6 6M21 9l-6 6" fill="none" stroke-width="2"/>"#
        ),
    ),
    (
        "fullscreen",
        svg!(r#"<path d="M4 9V4h5M15 4h5v5M20 15v5h-5M9 20H4v-5" fill="none" stroke-width="2"/>"#),
    ),
    (
        "window",
        svg!(r#"<path d="M9 4v5H4M20 9h-5V4M15 20v-5h5M4 15h5v5" fill="none" stroke-width="2"/>"#),
    ),
    (
        "settings",
        svg!(
            r#"<path d="M3 5h18v2H3zM3 11h18v2H3zM3 17h18v2H3zM6 3h3v6H6zM14 9h3v6h-3zM9 15h3v6H9z"/>"#
        ),
    ),
];

/// The menus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Menu {
    Sound,
    Subtitles,
    Settings,
}

/// What a menu row does when clicked.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    Subtitles(Option<usize>),
    Sound(usize),
    Loop,
    CloseAtEnd,
}

enum RowKind {
    /// One of a set, marked when chosen.
    Choice(Act, bool),
    /// On or off.
    Toggle(Act, bool),
}

struct Row {
    text: String,
    kind: RowKind,
}

/// What the pointer is over.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hit {
    Video,
    /// The controls, between the buttons.
    Bar,
    Scrub,
    Play,
    Volume,
    VolumeBar,
    Sound,
    Subtitles,
    Settings,
    Fullscreen,
    /// A row of the open menu.
    Menu(usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    /// The time the notch is held at.
    Scrub(f64),
    Volume,
}

#[derive(Clone, Copy)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    fn holds(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// Where everything sits for a window size.
struct Layout {
    /// The scrubber line: its left end, its height on screen, its length.
    scrub: (f32, f32, f32),
    play: Rect,
    volume: Rect,
    volume_bar: Rect,
    sound: Rect,
    subtitles: Rect,
    settings: Rect,
    fullscreen: Rect,
    /// The whole strip the controls take.
    bar: Rect,
    /// The open menu, and how many rows it shows.
    menu: Rect,
    rows: usize,
}

impl Layout {
    /// `volume_open` is how far the volume bar has slid open, 0 to 1.
    /// `rows` is how many the open menu has.
    fn new(w: f32, h: f32, rows: usize, volume_open: f32) -> Layout {
        let top = h - MARGIN - BUTTON;
        let button = |x: f32| Rect {
            x,
            y: top,
            w: BUTTON,
            h: BUTTON,
        };
        let fullscreen = button(w - MARGIN - BUTTON);
        let scrub_y = h - SCRUB_UP;
        // The menu grows up from the scrubber, as tall as the window lets it.
        let room = ((scrub_y - MARGIN) / MENU_ROW).floor().max(1.0) as usize;
        let rows = rows.min(room);
        let menu_w = 340.0_f32.min(w - 2.0 * MARGIN);
        let volume = button(MARGIN + BUTTON + 4.0);
        let menu_h = rows as f32 * MENU_ROW;
        let subtitles = button(fullscreen.x - BUTTON - 4.0);
        let sound = button(subtitles.x - BUTTON - 4.0);
        Layout {
            scrub: (MARGIN, scrub_y, w - 2.0 * MARGIN),
            play: button(MARGIN),
            volume,
            // Closed it has no width, and the time sits against the button.
            volume_bar: Rect {
                x: volume.x + BUTTON,
                y: top,
                w: (VOLUME_LEAD + VOLUME_BAR + VOLUME_TAIL) * volume_open,
                h: BUTTON,
            },
            sound,
            subtitles,
            settings: button(sound.x - BUTTON - 4.0),
            fullscreen,
            bar: Rect {
                x: 0.0,
                y: scrub_y - SCRUB_REACH,
                w,
                h: h - scrub_y + SCRUB_REACH,
            },
            menu: Rect {
                x: w - MARGIN - menu_w,
                y: scrub_y - MARGIN / 2.0 - menu_h,
                w: menu_w,
                h: menu_h,
            },
            rows,
        }
    }
}

/// Where the picture draws: as large as fits the window, centred.
pub fn video_rect<A>(engine: &impl Engine<A>, video: &Video) -> Option<[f32; 4]> {
    video.picture()?;
    // The size it shows at, which a file with pixels that aren't square
    // gives apart from the size it is stored at.
    let info = video.info();
    let (w, h) = (info.width.max(1) as f32, info.height.max(1) as f32);
    let (sw, sh) = engine.size();
    let scale = (sw / w).min(sh / h);
    Some([
        (sw - w * scale) / 2.0,
        (sh - h * scale) / 2.0,
        w * scale,
        h * scale,
    ])
}

/// `seconds` as 1:23 or 1:02:03.
fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}

pub struct Ui {
    icons: Vec<Icon>,
    /// How far the controls have faded in: 0 hidden, 1 shown.
    shown: f32,
    /// Seconds since the pointer last did anything.
    idle: f32,
    hover: Hit,
    drag: Option<Drag>,
    menu: Option<Menu>,
    /// How far the volume bar has slid open: it opens while the pointer is
    /// on the speaker or the bar, and pushes the time along.
    volume_open: f32,
    /// The first row the menu shows, when it has more than fit.
    menu_top: usize,
    /// The volume to go back to when unmuted.
    unmuted: f32,
    /// The last time sought while dragging, and seconds since.
    sought: f64,
    since_seek: f32,
    /// Quit once the video has played to its end, unless it loops.
    pub close_at_end: bool,
    /// A line telling of a change made by a key, and seconds it has shown.
    notice: Option<(String, f32)>,
}

impl Ui {
    pub fn new<A>(engine: &mut impl Engine<A>) -> Ui {
        Ui {
            icons: ICONS
                .iter()
                .map(|(name, svg)| engine.icon(name, svg, true))
                .collect(),
            shown: 1.0,
            idle: 0.0,
            hover: Hit::Video,
            drag: None,
            menu: None,
            volume_open: 0.0,
            menu_top: 0,
            unmuted: 1.0,
            sought: 0.0,
            since_seek: 0.0,
            close_at_end: true,
            notice: None,
        }
    }

    /// Tell of a change made out of sight of the controls, such as by a
    /// key.
    pub fn notice(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), 0.0));
    }

    pub fn toggle_loop(&mut self, video: &mut Video) {
        video.looping = !video.looping;
        self.notice(if video.looping { "Loop on" } else { "Loop off" });
    }

    pub fn toggle_close_at_end(&mut self) {
        self.close_at_end = !self.close_at_end;
        self.notice(match self.close_at_end {
            true => "Close when finished",
            false => "Stay open when finished",
        });
    }

    /// Move on to the next sound track, and from the last to the first.
    pub fn next_sound_track<A>(&mut self, engine: &mut impl Engine<A>, video: &mut Video) {
        let tracks = &video.info().sound_tracks;
        let Some(now) = video.sound_track() else {
            self.notice("No sound");
            return;
        };
        if tracks.len() < 2 {
            self.notice("Only one sound track");
            return;
        }
        let next = (now + 1) % tracks.len();
        self.notice(format!("Sound: {}", tracks[next]));
        video.set_sound_track(engine, next);
    }

    /// The open menu's rows.
    fn rows(&self, video: &Video) -> Vec<Row> {
        let info = video.info();
        let mut rows = Vec::new();
        match self.menu {
            None => {}
            Some(Menu::Subtitles) => {
                let chosen = video.subtitles();
                let tracks = info.subtitles.iter().enumerate();
                for (track, name) in [(None, "Off")]
                    .into_iter()
                    .chain(tracks.map(|(n, name)| (Some(n), name.as_str())))
                {
                    rows.push(Row {
                        text: name.into(),
                        kind: RowKind::Choice(Act::Subtitles(track), track == chosen),
                    });
                }
            }
            Some(Menu::Sound) => {
                for (n, name) in info.sound_tracks.iter().enumerate() {
                    let chosen = video.sound_track() == Some(n);
                    rows.push(Row {
                        text: name.clone(),
                        kind: RowKind::Choice(Act::Sound(n), chosen),
                    });
                }
            }
            Some(Menu::Settings) => {
                rows.push(Row {
                    text: "Loop".into(),
                    kind: RowKind::Toggle(Act::Loop, video.looping),
                });
                rows.push(Row {
                    text: "Close when finished".into(),
                    kind: RowKind::Toggle(Act::CloseAtEnd, self.close_at_end),
                });
            }
        }
        rows
    }

    fn act<A>(&mut self, engine: &mut impl Engine<A>, video: &mut Video, act: Act) {
        match act {
            Act::Subtitles(track) => video.set_subtitles(engine, track),
            Act::Sound(track) => video.set_sound_track(engine, track),
            Act::Loop => video.looping = !video.looping,
            Act::CloseAtEnd => self.close_at_end = !self.close_at_end,
        }
    }

    fn icon(&self, name: &str) -> Icon {
        let at = ICONS.iter().position(|(n, _)| *n == name);
        self.icons[at.expect("an icon by that name")]
    }

    /// Show the controls, as when a key changed something.
    pub fn wake(&mut self) {
        self.idle = 0.0;
    }

    pub fn toggle_mute<A>(&mut self, engine: &mut impl Engine<A>, video: &mut Video) {
        if video.volume() > 0.0 {
            self.unmuted = video.volume();
            video.set_volume(engine, 0.0);
        } else {
            video.set_volume(engine, self.unmuted.max(0.1));
        }
        self.wake();
    }

    pub fn nudge_volume<A>(&mut self, engine: &mut impl Engine<A>, video: &mut Video, by: f32) {
        video.set_volume(engine, video.volume() + by);
        self.wake();
    }

    /// Move on to the next subtitle track, and from the last to none.
    pub fn next_subtitles<A>(&mut self, engine: &mut impl Engine<A>, video: &mut Video) {
        let tracks = video.info().subtitles.len();
        let next = match video.subtitles() {
            None => 0,
            Some(track) => track + 1,
        };
        video.set_subtitles(engine, (next < tracks).then_some(next));
        self.wake();
    }

    fn hit(&self, layout: &Layout, rows: usize, x: f32, y: f32) -> Hit {
        if self.menu.is_some() && layout.menu.holds(x, y) {
            let row = ((y - layout.menu.y) / MENU_ROW) as usize + self.menu_top;
            return Hit::Menu(row.min(rows.saturating_sub(1)));
        }
        if self.shown < 0.5 || !layout.bar.holds(x, y) {
            return Hit::Video;
        }
        let (sx, sy, sw) = layout.scrub;
        if (y - sy).abs() <= SCRUB_REACH && x >= sx - SCRUB_REACH && x <= sx + sw + SCRUB_REACH {
            return Hit::Scrub;
        }
        [
            (layout.play, Hit::Play),
            (layout.volume, Hit::Volume),
            (layout.volume_bar, Hit::VolumeBar),
            (layout.sound, Hit::Sound),
            (layout.subtitles, Hit::Subtitles),
            (layout.settings, Hit::Settings),
            (layout.fullscreen, Hit::Fullscreen),
        ]
        .into_iter()
        .find(|(rect, _)| rect.holds(x, y))
        .map_or(Hit::Bar, |(_, hit)| hit)
    }

    /// Take the pointer's clicks and drags, and fade the controls in or
    /// out. `dt` is the frame's seconds.
    pub fn update<A>(&mut self, engine: &mut impl Engine<A>, video: &mut Video, dt: f32) {
        let pointer = *engine.pointer();
        let (w, h) = engine.size();
        if let Some((_, shown)) = &mut self.notice {
            *shown += dt;
            if *shown > NOTICE_TIME {
                self.notice = None;
            }
        }
        let rows = self.rows(video);
        let layout = Layout::new(w, h, rows.len(), self.volume_open);
        // A mouse that left the window keeps its last place, which is
        // often on the controls: it is over nothing.
        let hit = match pointer.over {
            true => self.hit(&layout, rows.len(), pointer.x, pointer.y),
            false => Hit::Video,
        };
        self.hover = hit;
        let pressed = pointer.pressed(MouseButton::Left);
        let scroll = pointer.scroll.1;
        if pointer.motion != (0.0, 0.0) || pressed || scroll != 0.0 {
            self.idle = 0.0;
        } else {
            self.idle += dt;
        }
        let duration = video.info().duration;
        let time_at = |x: f32| {
            let (sx, _, sw) = layout.scrub;
            f64::from(((x - sx) / sw).clamp(0.0, 1.0)) * duration.unwrap_or(0.0)
        };
        let volume_at =
            |x: f32| ((x - layout.volume_bar.x - VOLUME_LEAD) / VOLUME_BAR).clamp(0.0, 1.0);

        if pressed {
            let menu = self.menu.take();
            match hit {
                Hit::Scrub if duration.is_some() => {
                    self.drag = Some(Drag::Scrub(time_at(pointer.x)));
                    self.since_seek = SCRUB_EVERY;
                    self.sought = -1.0;
                }
                Hit::VolumeBar => self.drag = Some(Drag::Volume),
                Hit::Play => video.toggle_play(engine),
                Hit::Volume => self.toggle_mute(engine, video),
                Hit::Sound if !video.info().sound_tracks.is_empty() => {
                    self.menu = (menu != Some(Menu::Sound)).then_some(Menu::Sound);
                    self.menu_top = 0;
                }
                Hit::Subtitles if !video.info().subtitles.is_empty() => {
                    self.menu = (menu != Some(Menu::Subtitles)).then_some(Menu::Subtitles);
                    self.menu_top = 0;
                }
                Hit::Settings => {
                    self.menu = (menu != Some(Menu::Settings)).then_some(Menu::Settings);
                    self.menu_top = 0;
                }
                Hit::Fullscreen => {
                    let on = !engine.fullscreen();
                    engine.set_fullscreen(on);
                }
                Hit::Menu(row) => {
                    match rows.get(row).map(|r| &r.kind) {
                        Some(RowKind::Choice(act, _)) => self.act(engine, video, *act),
                        // A toggle leaves the menu open, to see it change.
                        Some(RowKind::Toggle(act, _)) => {
                            self.act(engine, video, *act);
                            self.menu = menu;
                        }
                        _ => self.menu = menu,
                    }
                }
                // A click on the picture closes the menu, or else pauses.
                Hit::Video if menu.is_none() => video.toggle_play(engine),
                _ => {}
            }
        }
        if scroll != 0.0 {
            if matches!(hit, Hit::Menu(_)) {
                let last = rows.len().saturating_sub(layout.rows);
                let to = self.menu_top as f32 + scroll.signum();
                self.menu_top = (to.max(0.0) as usize).min(last);
            } else {
                // Scrolling down turns it down.
                self.nudge_volume(engine, video, -0.05 * scroll.signum());
            }
        }

        let held = pointer.down(MouseButton::Left);
        self.since_seek += dt;
        match self.drag {
            Some(Drag::Scrub(_)) => {
                let to = time_at(pointer.x);
                self.drag = held.then_some(Drag::Scrub(to));
                let due = !held || self.since_seek >= SCRUB_EVERY;
                if due && to != self.sought {
                    video.seek(engine, to);
                    self.sought = to;
                    self.since_seek = 0.0;
                }
            }
            Some(Drag::Volume) => {
                video.set_volume(engine, volume_at(pointer.x));
                self.drag = held.then_some(Drag::Volume);
            }
            None => {}
        }

        let open = matches!(hit, Hit::Volume | Hit::VolumeBar) || self.drag == Some(Drag::Volume);
        let slide = dt * 8.0;
        self.volume_open = if open {
            (self.volume_open + slide).min(1.0)
        } else {
            (self.volume_open - slide).max(0.0)
        };

        let wanted = video.paused()
            || video.ended()
            || self.drag.is_some()
            || self.menu.is_some()
            || (pointer.over && (self.idle < LINGER || hit != Hit::Video));
        let step = dt * 6.0;
        self.shown = if wanted {
            (self.shown + step).min(1.0)
        } else {
            (self.shown - step).max(0.0)
        };
        engine.show_cursor(self.shown > 0.0);
    }

    /// Draw the picture's subtitles, then the controls over them.
    pub fn draw<A>(&self, engine: &mut impl Engine<A>, video: &Video) {
        let (w, h) = engine.size();
        let tracks = &video.info().subtitles;
        let rows = self.rows(video);
        let layout = Layout::new(w, h, rows.len(), self.volume_open);
        self.draw_subtitles(engine, video, h - layout.bar.h * self.shown);
        self.draw_notice(engine);
        let a = self.shown;
        if a <= 0.0 {
            return;
        }
        let rect = |x: f32, y: f32, w: f32, h: f32, color: u32, alpha: f32| Draw::Rect {
            x: x.round(),
            y: y.round(),
            w: w.round(),
            h: h.round(),
            color,
            alpha: alpha * a,
            radius: 0.0,
        };
        // A shade under the controls, so they read over a bright picture.
        engine.draw(Draw::Gradient {
            x: 0.0,
            y: h - 220.0,
            w,
            h: 220.0,
            from: 0,
            to: 0,
            from_alpha: 0.0,
            to_alpha: 0.8 * a,
            angle: std::f32::consts::FRAC_PI_2,
            radius: 0.0,
        });

        // The scrubber: a line, the part played, and a notch where it is.
        let (sx, sy, sw) = layout.scrub;
        let duration = video.info().duration.unwrap_or(0.0);
        let time = match self.drag {
            Some(Drag::Scrub(to)) => to,
            // Rounded down, the end would read a second short.
            _ if video.ended() && duration > 0.0 => duration,
            _ => video.time(),
        };
        let at = if duration > 0.0 {
            (time / duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let active = self.hover == Hit::Scrub || matches!(self.drag, Some(Drag::Scrub(_)));
        let (thick, notch) = if active { (8.0, 11.0) } else { (5.0, 8.0) };
        engine.draw(rect(sx, sy - thick / 2.0, sw, thick, WHITE, 0.3));
        engine.draw(rect(sx, sy - thick / 2.0, sw * at, thick, ACCENT, 1.0));
        engine.draw(Draw::Rect {
            x: (sx + sw * at - notch).round(),
            y: (sy - notch).round(),
            w: notch * 2.0,
            h: notch * 2.0,
            color: ACCENT,
            alpha: a,
            radius: notch,
        });

        let play = if video.paused() || video.ended() {
            "play"
        } else {
            "pause"
        };
        self.button(engine, layout.play, Hit::Play, play, 1.0);
        let volume = if video.volume() > 0.0 {
            "volume"
        } else {
            "muted"
        };
        // Dimmed with nothing to hear; it still sets the volume.
        let audible = video.sound_track().is_some();
        let alpha = if audible { 1.0 } else { 0.35 };
        self.button(engine, layout.volume, Hit::Volume, volume, alpha);
        // Dimmed when there is nothing to choose between.
        let dim = |none: bool| if none { 0.35 } else { 1.0 };
        let sounds = video.info().sound_tracks.len();
        self.word_button(
            engine,
            layout.sound,
            Hit::Sound,
            "AUD",
            dim(sounds < 2),
            false,
        );
        let on = video.subtitles().is_some();
        let subtitles = Hit::Subtitles;
        self.word_button(
            engine,
            layout.subtitles,
            subtitles,
            "SUB",
            dim(tracks.is_empty()),
            on,
        );
        self.button(engine, layout.settings, Hit::Settings, "settings", 1.0);
        let full = if engine.fullscreen() {
            "window"
        } else {
            "fullscreen"
        };
        self.button(engine, layout.fullscreen, Hit::Fullscreen, full, 1.0);
        // The volume: a bar filled to where it is set, drawn as far as it
        // has slid open.
        let v = layout.volume_bar;
        let mid = v.y + v.h / 2.0;
        let open = self.volume_open;
        if open > 0.0 {
            let (x, length, level) = (v.x + VOLUME_LEAD, VOLUME_BAR * open, video.volume());
            engine.draw(rect(x, mid - 3.0, length, 6.0, WHITE, 0.3 * open));
            engine.draw(rect(x, mid - 3.0, length * level, 6.0, WHITE, open));
            engine.draw(rect(
                x + length * level - 3.0,
                mid - 10.0,
                6.0,
                20.0,
                WHITE,
                open,
            ));
        }

        // The time, beside the volume.
        let size = TIME_SIZE;
        let metrics = engine.font_metrics(None, size);
        let text = match duration > 0.0 {
            true => format!("{} / {}", clock(time), clock(duration)),
            false => clock(time),
        };
        let mut label = Label::new(
            text,
            v.x + v.w + 12.0,
            (mid - metrics.line_height / 2.0).round(),
            size,
            WHITE,
        );
        label.alpha = a;
        engine.draw(Draw::Label(label));

        if self.menu.is_some() {
            self.draw_menu(engine, &rows, &layout);
        }
    }

    /// A round light behind a button while the pointer is on it.
    fn lit<A>(&self, engine: &mut impl Engine<A>, r: Rect, hit: Hit) {
        if self.hover == hit {
            engine.draw(Draw::Rect {
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
                color: WHITE,
                alpha: 0.18 * self.shown,
                radius: r.w / 2.0,
            });
        }
    }

    /// A button: its icon, lit while the pointer is on it.
    fn button<A>(&self, engine: &mut impl Engine<A>, r: Rect, hit: Hit, icon: &str, alpha: f32) {
        self.lit(engine, r, hit);
        let inset = (BUTTON - ICON) / 2.0;
        engine.draw(Draw::Icon {
            icon: self.icon(icon),
            x: r.x + inset,
            y: r.y + inset,
            w: ICON,
            h: ICON,
            color: WHITE,
            alpha: alpha * self.shown,
        });
    }

    /// A button named by a word in a box, such as the subtitles', with a
    /// line under it while `on`. Text is drawn as text, which stays sharper
    /// than letters in an icon this small.
    fn word_button<A>(
        &self,
        engine: &mut impl Engine<A>,
        r: Rect,
        hit: Hit,
        word: &str,
        alpha: f32,
        on: bool,
    ) {
        self.lit(engine, r, hit);
        let a = alpha * self.shown;
        let (w, h) = (42.0, 24.0);
        let (x, y) = (
            (r.x + (r.w - w) / 2.0).round(),
            (r.y + (r.h - h) / 2.0).round(),
        );
        let mut frame = RoundRect::new(x, y, w, h, WHITE);
        frame.alpha = 0.0;
        frame.outline = WHITE;
        frame.outline_alpha = a;
        frame.outline_width = 2.0;
        engine.draw(Draw::RoundRect(frame));
        let size = 13.0;
        let metrics = engine.font_metrics(None, size);
        let top = (y + (h - metrics.line_height) / 2.0).round();
        let mut label = Label::new(word, x + w / 2.0, top, size, WHITE);
        label.align = Align::Center;
        label.alpha = a;
        engine.draw(Draw::Label(label));
        if on {
            engine.draw(Draw::Rect {
                x,
                y: y + h + 5.0,
                w,
                h: 3.0,
                color: ACCENT,
                alpha: self.shown,
                radius: 0.0,
            });
        }
    }

    fn draw_menu<A>(&self, engine: &mut impl Engine<A>, rows: &[Row], layout: &Layout) {
        let m = layout.menu;
        let a = self.shown;
        let rect = |x: f32, y: f32, w: f32, h: f32, color: u32, alpha: f32| Draw::Rect {
            x,
            y,
            w,
            h,
            color,
            alpha: alpha * a,
            radius: 0.0,
        };
        engine.draw(rect(m.x, m.y, m.w, m.h, 0x111111, 0.92));
        for (slot, (n, row)) in rows
            .iter()
            .enumerate()
            .skip(self.menu_top)
            .take(layout.rows)
            .enumerate()
        {
            let y = m.y + slot as f32 * MENU_ROW;
            if self.hover == Hit::Menu(n) {
                engine.draw(rect(m.x, y, m.w, MENU_ROW, WHITE, 0.12));
            }
            let mut room = m.w - 36.0;
            let mut color = 0xC8C8C8;
            match row.kind {
                RowKind::Choice(_, true) => {
                    engine.draw(rect(m.x, y, 3.0, MENU_ROW, ACCENT, 1.0));
                    color = WHITE;
                }
                RowKind::Choice(_, false) => {}
                // A switch at the row's end: a track, and a block at the
                // end it is set to.
                RowKind::Toggle(_, on) => {
                    let (tw, th) = (34.0, 16.0);
                    let (tx, ty) = (m.x + m.w - 18.0 - tw, (y + (MENU_ROW - th) / 2.0).round());
                    let track = if on { ACCENT } else { 0x555555 };
                    engine.draw(rect(tx, ty, tw, th, track, 1.0));
                    let knob = if on { tx + tw - th } else { tx };
                    engine.draw(rect(knob + 2.0, ty + 2.0, th - 4.0, th - 4.0, WHITE, 1.0));
                    room -= tw + 12.0;
                    if on {
                        color = WHITE;
                    }
                }
            }
            let size = MENU_SIZE;
            let metrics = engine.font_metrics(None, size);
            let top = (y + (MENU_ROW - metrics.line_height) / 2.0).round();
            let mut label = Label::new(&row.text, m.x + 18.0, top, size, color);
            label.alpha = a;
            // A long name shrinks to the row rather than running out of it.
            label.fit = Some([room, MENU_ROW]);
            engine.draw(Draw::Label(label));
        }
    }

    /// The notice, at the top left, fading as its time runs out.
    fn draw_notice<A>(&self, engine: &mut impl Engine<A>) {
        let Some((text, shown)) = &self.notice else {
            return;
        };
        let alpha = ((NOTICE_TIME - shown) / 0.3).clamp(0.0, 1.0);
        let mut label = Label::new(text, MARGIN + 14.0, MARGIN + 8.0, NOTICE_SIZE, WHITE);
        label.alpha = alpha;
        let [bx, by, bw, bh] = engine.measure(&label).bounds;
        engine.draw(Draw::Rect {
            x: (bx - 14.0).round(),
            y: (by - 8.0).round(),
            w: (bw + 28.0).round(),
            h: (bh + 16.0).round(),
            color: 0,
            alpha: 0.6 * alpha,
            radius: 0.0,
        });
        engine.draw(Draw::Label(label));
    }

    /// Draw the cue showing, clear of the controls: text on a dark box, or
    /// a picture where its disc placed it. `floor` is the lowest it may
    /// reach.
    fn draw_subtitles<A>(&self, engine: &mut impl Engine<A>, video: &Video, floor: f32) {
        let Some([vx, vy, vw, vh]) = video_rect(engine, video) else {
            return;
        };
        if let Some((image, [x, y, w, h], canvas)) = video.subtitle_picture() {
            // The canvas is as wide as the picture, and may be taller: a
            // wide film's subtitles can sit in the bars under it.
            let scale = vw / canvas.0;
            let top = vy + (vh - canvas.1 * scale) / 2.0;
            let lift = (top + (y + h) * scale - floor).max(0.0);
            let mut sprite = Sprite::new(
                image,
                [0.0, 0.0, w, h],
                vx + x * scale,
                top + y * scale - lift,
            );
            sprite.scale = [scale, scale];
            engine.draw(Draw::Sprite(sprite));
        }
        let Some(text) = video.subtitle_text() else {
            return;
        };
        let size = (vh * 0.055).clamp(16.0, 54.0);
        let mut label = Label::new(text, vx + vw / 2.0, 0.0, size, WHITE);
        label.align = Align::Center;
        label.wrap = Some(vw * 0.8);
        let layout = engine.measure(&label);
        let pad = size * 0.3;
        let bottom = (vy + vh - size * 0.8).min(floor - pad - 4.0);
        label.y = (bottom - layout.bounds[3]).round();
        let [bx, _, bw, bh] = layout.bounds;
        engine.draw(Draw::Rect {
            x: (bx - pad).round(),
            y: label.y - pad / 2.0,
            w: (bw + 2.0 * pad).round(),
            h: bh + pad,
            color: 0,
            alpha: 0.55,
            radius: 0.0,
        });
        engine.draw(Draw::Label(label));
    }
}
