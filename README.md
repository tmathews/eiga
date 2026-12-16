# Eiga

Eiga is a small video player built on [Stage](vendor/stage/README.md). It
exists to prove what a game needs to play video through Stage, and to find
what Stage itself must provide, before any game depends on it.

```sh
cargo run --release -- assets/test.mkv
```

That plays the test file in a window, with controls over the picture: a
scrubber line, and under it play, volume and the time on the left, subtitles
and fullscreen on the right. The controls fade while the video plays
untouched, and come back when the pointer moves.

| Key or Pointer | Does |
| --- | --- |
| Space, or a click on the picture | Pauses and carries on |
| Left, Right | Seeks five seconds back or forward |
| A click or drag on the scrubber | Seeks to that place |
| Home | Starts over |
| Up, Down, or the wheel | Turns the sound up or down |
| M | Mutes |
| C | Moves on to the next subtitle track, then to none |
| F | Toggles fullscreen |
| Escape | Quits |

Building needs libvpx and FFmpeg's libraries installed, and a C compiler.
Stage comes in as a submodule, so clone with it:

```sh
git clone --recursive https://github.com/tmathews/eiga.git
```

## What It Plays

Two readers sit behind one interface, and a file is opened by one of them.

| Reader | Plays | Made Of |
| --- | --- | --- |
| FFmpeg | Nearly any file: H.264, HEVC, AV1, VP9 and older video; AAC, Dolby, DTS and other sound; Matroska, MP4 and more | FFmpeg's libraries, in C |
| Rust | VP8 or VP9 video with Vorbis sound, in Matroska or WebM | Symphonia in Rust, and libvpx in C |

FFmpeg reads every file unless told otherwise, because most files in the
wild hold codecs that have no decoder in Rust. The Rust reader is the path
toward decoding in Rust alone, and is all the player has when built
without FFmpeg:

```sh
cargo run --release -- --decoder rust assets/test.mkv
cargo run --release --no-default-features -- assets/test.mkv
```

The first plays a file with the Rust reader. The second builds without
FFmpeg at all.

Either reader hands over the same things: pictures as RGBA, and sound as
stereo at the file's rate. Whatever the file holds is brought to that:

| In the File | Becomes |
| --- | --- |
| Surround sound | Stereo, mixed down |
| 10-bit or wide-range (HDR) pictures | 8-bit pictures for a standard screen, tone mapped |
| Pixels that are not square | A picture at the size it is meant to show |
| Several sound tracks | The file's default one |
| Subtitle tracks | Cues of plain text, or pictures as discs carry them |

The Rust reader does none of these yet: it reads 8-bit pictures and mono or
stereo sound, and no subtitles.

| Term | Meaning |
| --- | --- |
| Container | The file format that holds the video and sound side by side |
| Codec | How the video or the sound inside the container is compressed |
| Demuxing | Splitting a container back into its video and sound packets |
| YUV | How codecs store a picture: brightness at full size, colour at a lower one |
| Keyframe | A picture stored whole; the pictures after it only store what changed |
| HDR | Pictures with a wider range of brightness than a standard screen shows |
| Tone mapping | Bringing an HDR picture into a standard screen's range |

## How It Works

A thread of its own reads the file, decodes it, and converts each picture
from YUV to the RGBA that Stage draws. Decoding one picture can take longer
than a frame, so none of it happens on the app's thread.

Pictures and sound reach the app through one short queue, in the order the
file holds them. One queue means neither can hold the other back, and its
length bounds memory however long the file is.

The sound is the clock. The app writes sound to a Stage stream, asks the
stream how much has played, and shows the picture that belongs to that
moment. Sound that drifts is heard, while a picture a few milliseconds off
is not seen. A file without sound follows the app's clock instead.

Each picture due replaces the pixels of one Stage image, which the app draws
as a sprite like any other.

### Subtitles

A subtitle track is decoded only while it is chosen. Choosing one reads the
file again from the time showing, so a line already being spoken appears at
once instead of waiting for the next.

| Kind | Found In | Drawn As |
| --- | --- | --- |
| Text | SubRip, ASS and MP4 text tracks | Stage text on a dark box, styling dropped |
| Picture | Blu-ray (PGS) and DVD tracks | An image, placed where the disc put it |

Subtitles sit just above the bottom of the picture and move up out of the
way while the controls show.

### Controls

The controls are drawn with Stage's own shapes, text and icons, each frame,
from the player's state: there is no retained interface to keep in step.
Icons are small SVGs of straight edges and square joins, tinted when drawn.

Dragging the scrubber seeks as it goes, a few times a second at most. Each
seek restarts decoding, so one for every pointer movement would queue
faster than they finish.

### Seeking

A seek lands on the exact time asked for. Decoding has to start at the
keyframe before it, so the pictures from there to the time are decoded and
dropped, and the sound is cut to the sample.

Pictures and sound decoded before a seek may still be in the queue when it
is asked for. Everything the decoder hands over carries the number of the
seek it follows, and the player drops what is older.

The two readers find the keyframe differently:

| Reader | Finds the Keyframe By | Cost |
| --- | --- | --- |
| FFmpeg | The file's own index | The same for any size of file |
| Rust | Reading the file | Grows with the file |

The Rust reader reads the whole file once, on the first seek, to learn
where its keyframes are. Each seek then reads forward to the keyframe, from
the start of the file when the keyframe is behind.

> [!NOTE]
> Symphonia's own Matroska seek is not used. It skips the packets between
> the keyframe and the time asked for, which a video decoder needs, and on
> the test file it lands in the wrong place or refuses times in range. It
> also keeps the file's index to itself, so the Rust reader cannot jump by
> it without a Matroska reader of its own.

### Why a C Shim

FFmpeg's structs change layout from one version to the next, so a binding
that copies them into Rust reads the wrong memory after an upgrade. A small
C file beside the crate is compiled against the installed headers instead,
and Rust calls a handful of functions that never expose a struct.

## Where a New Codec Goes

The end goal is decoding in Rust alone. Every video codec hands back the
same three YUV planes, so that shape is the boundary: a new decoder
implements the video decoder trait in the picture module, and the Rust
reader gains a codec. A codec moves from FFmpeg to the Rust reader when a
decoder for it exists.

Symphonia already demuxes H.264, HEVC and AV1 tracks from Matroska, and
decodes AAC and other sound formats once their features are switched on.
What is missing for each is the video decoder itself.

## What Stage Gained

| Change | Why |
| --- | --- |
| A stream reports how much of it has played | The clock a picture keeps step with |
| A stream can be held by itself | A paused video stops at once, and leaves other sound playing |
| A silent stream follows the app's clock | Headless runs step a video a frame at a time |
| An image given new pixels keeps a size | It was sizeless until uploaded, so a video blinked |
| The clock says when time is virtual | Background work knows to be waited for |

## Checking a Change

A headless run plays a file without a window or sound, and saves pictures on
the frames a script names. See Stage's
[Automated Runs](vendor/stage/docs/automated-runs.md).

```sh
cargo run -- --headless --mute --script shots.txt assets/test.mkv
```

A headless run waits for the decoder, so the same frame shows the same
picture on every machine. The test file draws its own frame number and time
in the corner, which shows at a glance whether picture and clock agree.

The test file comes from ffmpeg:

```sh
ffmpeg -f lavfi -i "testsrc2=size=640x360:rate=30:duration=6" \
  -f lavfi -i "sine=frequency=440:beep_factor=4:sample_rate=44100:duration=6" \
  -c:v libvpx-vp9 -b:v 600k -g 60 -pix_fmt yuv420p -c:a libvorbis -ac 2 \
  assets/test.mkv
```

## Known Limits

| Limit | Workaround or Resolution |
| --- | --- |
| No looping | Seek to the start at the end |
| No choice of sound track | The file's default sound plays |
| Styled subtitles lose their styling and placement | Render ASS in full, as libass does |
| Two subtitles at once show only the later | Stack the cues that overlap |
| 4K HDR plays with little to spare | Decode on the GPU, or upload YUV and convert in a material |
| HDR is always tone mapped down | Stage can open an HDR window; hand it the wide-range picture |
| The Rust reader's seek reads through the file | A Matroska reader of its own, or a fix to Symphonia's |
| Seeking past the end ends playback | Clamp to the last picture |
| Files are read from disk only | Take any reader, so an app can supply its own |
| The picture is converted to RGBA on the CPU | Uploading the YUV planes and converting in a material |
| Sound and picture are assumed to start together | Honour each track's start time |
| The output device's delay is not allowed for | Stage would report it with the played time |
