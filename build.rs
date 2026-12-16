//! Builds the C shim over FFmpeg when the `ffmpeg` feature is on.

fn main() {
    println!("cargo:rerun-if-changed=shim/ffmpeg.c");
    #[cfg(feature = "ffmpeg")]
    shim();
}

#[cfg(feature = "ffmpeg")]
fn shim() {
    let mut build = cc::Build::new();
    build.file("shim/ffmpeg.c").warnings(true);
    for lib in [
        "libavformat",
        "libavcodec",
        "libswscale",
        "libswresample",
        "libavutil",
    ] {
        let found = pkg_config::probe_library(lib)
            .unwrap_or_else(|e| panic!("FFmpeg's {lib} is needed for the ffmpeg feature: {e}"));
        build.includes(found.include_paths);
    }
    build.compile("eiga_ffmpeg");
}
