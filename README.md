# Eiga

Eiga is a small video player built on [Stage](vendor/stage/README.md). It
exists to prove what a game needs to play video through Stage, and to find
what Stage itself must provide, before any game depends on it.

```sh
cargo run --release -- assets/test.mkv
```

That plays the test file in a window, with controls over the picture: a
scrubber line, and under it play, volume and the time on the left, then
settings, sound tracks, subtitles and fullscreen on the right. The controls
fade while the video plays untouched, and come back when the pointer moves.

| Key or Pointer | Does |
| --- | --- |
| Space, or a click on the picture | Pauses and carries on, or at the end starts over |
| Left, Right | Seeks five seconds back or forward |
| A click or drag on the scrubber | Seeks to that place |
| Home | Starts over |
| Up, Down, or the wheel | Turns the sound up or down |
| M | Mutes |
| C | Moves on to the next subtitle track, then to none |
| A | Moves on to the next sound track |
| L | Toggles looping |
| E | Toggles closing when the video ends |
| F | Toggles fullscreen |
| Escape | Quits |

The AUD and SUB buttons each open a menu of their tracks, and the settings
menu holds the two toggles. By default the player closes when the video
ends, since it is opened to watch one file.

| Flag | Does |
| --- | --- |
| `--loop` | Starts again at the end |
| `--stay` | Stays open at the end, on the last picture |
| `--hwdec auto\|none\|LIST` | Which GPU decoders FFmpeg tries, in order |
| `--decoder rust\|ffmpeg` | Which reader opens the file |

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

Either reader hands over the same things: pictures as YUV planes with what
the file says of their colours, and sound as stereo. Whatever the file holds
is brought to that:

| In the File | Becomes |
| --- | --- |
| Surround sound | Stereo, mixed down |
| Several sound tracks | A choice, all at the first track's rate |
| 10-bit pictures | 16-bit planes, kept at full depth |
| Wide-range (HDR) pictures | Tone mapped on the GPU for a standard screen |
| Pixels that are not square | A picture drawn at the size it is meant to show |
| Subtitle tracks | Cues of plain text, or pictures as discs carry them |

The Rust reader reads 8 and 10-bit VP9, but mono or stereo sound only, one
sound track, and no subtitles. Its files don't say how their values map to
light, so it shows HDR VP9 as standard.

| Term | Meaning |
| --- | --- |
| Container | The file format that holds the video and sound side by side |
| Codec | How the video or the sound inside the container is compressed |
| Demuxing | Splitting a container back into its video and sound packets |
| YUV | How codecs store a picture: brightness (Y) at full size, colour (U, V) at a lower one |
| Plane | One of Y, U or V: a grid of samples of its own |
| Keyframe | A picture stored whole; the pictures after it only store what changed |
| HDR | Pictures with a wider range of brightness than a standard screen shows |
| PQ, HLG | The two ways HDR video maps its values to light: HDR10's and broadcast's |
| Tone mapping | Bringing an HDR picture into a standard screen's range |
| Nits | Brightness, in candela per square metre |

## How It Works

A thread of its own reads the file and decodes it. Decoding one picture can
take longer than a frame, so none of it happens on the app's thread.

Pictures and sound reach the app through one short queue, in the order the
file holds them. One queue means neither can hold the other back, and its
length bounds memory however long the file is.

The sound is the clock. The app writes sound to a Stage stream, asks the
stream how much has played, and shows the picture that belongs to that
moment. Sound that drifts is heard, while a picture a few milliseconds off
is not seen. A file without sound follows the app's clock instead.

Each picture due replaces the pixels of two Stage images: one plane of Y,
and one of U and V side by side. The app draws them as a sprite whose
material turns them into colour.

A file whose sound starts after its picture has silence put before the
sound, so the clock starts with the first picture.

### Colour on the GPU

Turning YUV into colour on the GPU takes the work off the decoding thread,
and sends a third of the bytes of RGBA for 8-bit video. The material reads
what the file says of its colours:

| The File Says | The Material |
| --- | --- |
| Its matrix (BT.601, BT.709, BT.2020) | Turns Y, U and V into red, green and blue by it; a file that doesn't say is taken by its size |
| Video range or full range | Stretches video's 16 to 235 to the full range, or not |
| PQ or HLG | Turns values into light in nits, then tone maps |
| BT.2020 primaries | Brings the colours into a standard screen's |
| How bright it gets | Sets where tone mapping rolls off |

Tone mapping follows BT.2390: brightness up to near standard white (203
nits) passes as it is, and what is brighter bends down to meet white at the
picture's peak. It works on the brightest of red, green and blue, so a
colour keeps its hue as it rolls off. It was checked against libplacebo's
BT.2390 on a 4K HDR10 film, and the two match by eye.

The material is built into the binary, so the player has no files to lose.
After editing it, rebuild its SPIR-V:

```sh
glslc shaders/yuv.frag -o shaders/yuv.frag.spv
```

### Decoding on the GPU

FFmpeg decodes on the GPU when it can, through the first of Vulkan, VA-API
and CUDA that opens and takes the codec. A stream the GPU can't decode, such
as a profile it lacks, decodes on the CPU, and the log says which is used.
Each picture is brought back into memory and uploaded like any other.

On an RTX 3090, 4K HDR10 HEVC decoded on the GPU takes a tenth of the CPU
time it takes in software. Bringing each picture back costs a copy the GPU
could avoid by drawing it where it decoded, which needs FFmpeg and Stage to
share a Vulkan device.

| Term | Meaning |
| --- | --- |
| VA-API | Linux's interface to GPU video decoders |
| CUDA | NVIDIA's own, through which FFmpeg reaches NVDEC |
| NVDEC | NVIDIA's video decoding hardware |

### Sound Tracks

Every sound track that FFmpeg can decode is offered, named by its language
and title. All are brought to the rate of the first that opens, so the
stream they play into stays the same. Choosing one reads the file again
from the time showing, as choosing subtitles does.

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

The menus are lists of rows: choices with a mark on the chosen one, or
switches. A switch leaves its menu open, so the change is seen. A key that changes something the controls don't show, such as the
sound track, says so in a notice at the top left.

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
same YUV planes, so that shape is the boundary: a new decoder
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
| Images can be planes of one or two channels, 8 or 16-bit | Video uploads as YUV, and a material converts it |
| Files built into the app can be mounted | A shader the app needs can't go missing |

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
| Styled subtitles lose their styling and placement | Render ASS in full, as libass does |
| Two subtitles at once show only the later | Stack the cues that overlap |
| HDR is always tone mapped down | Stage opens an HDR window when the display and compositor allow, and the material passes PQ through |
| A GPU-decoded picture comes back to memory and goes up again | Share one Vulkan device between FFmpeg and Stage |
| A new picture makes new textures on the app's thread, a few milliseconds at 4K | Stage keeps a streamed image's textures and writes into them |
| Looping restarts decoding, so the start shows a moment late | Read the start ahead of the end |
| The Rust reader's seek reads through the file | A Matroska reader of its own, or a fix to Symphonia's |
| Seeking past the end ends playback | Clamp to the last picture |
| Files are read from disk only | Take any reader, so an app can supply its own |
| The Rust reader shows HDR VP9 as standard | Read the colour the Matroska file gives each track |
| The output device's delay is not allowed for | Stage would report it with the played time |
