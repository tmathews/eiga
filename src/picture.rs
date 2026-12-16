//! A decoded video picture, as the GPU takes it, and what its colours
//! mean.
//!
//! Video codecs store brightness (Y) at full size and colour (U, V) at a
//! lower one. Pictures go to the GPU in that form, Y in one plane and U
//! and V side by side in a second, and a shader turns them into colour.
//! That takes the conversion off the decoding thread, and sends a third to
//! half the bytes that RGBA would.

/// How a picture's Y, U and V turn back into red, green and blue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Matrix {
    /// Standard definition.
    Bt601,
    /// High definition.
    Bt709,
    /// Ultra high definition and HDR.
    Bt2020,
}

impl Matrix {
    /// The shares of red and blue in brightness.
    fn weights(self) -> (f32, f32) {
        match self {
            Matrix::Bt601 => (0.299, 0.114),
            Matrix::Bt709 => (0.2126, 0.0722),
            Matrix::Bt2020 => (0.2627, 0.0593),
        }
    }
}

/// How a picture's values map to light.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transfer {
    /// The curve standard screens use.
    #[default]
    Standard,
    /// HDR10's: values are absolute brightness, up to 10000 nits.
    Pq,
    /// Broadcast HDR's: brightness relative to the screen's.
    Hlg,
}

/// The nits standard white is shown at: HDR's reference white, which is
/// where an HDR picture's ordinary scenes sit.
pub const WHITE_NITS: f32 = 203.0;

/// What a file says of its colours.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colour {
    /// `None` when the file doesn't say.
    pub matrix: Option<Matrix>,
    /// Samples span every value rather than video's 16 to 235.
    pub full_range: bool,
    pub transfer: Transfer,
    /// BT.2020's primaries, which reach colours BT.709's can't.
    pub wide: bool,
    /// Bits per sample as coded: 8, 10 or 12.
    pub depth: u32,
    /// The brightest the picture gets, in nits, when the file says.
    pub peak: Option<f32>,
}

impl Default for Colour {
    fn default() -> Colour {
        Colour {
            matrix: None,
            full_range: false,
            transfer: Transfer::Standard,
            wide: false,
            depth: 8,
            peak: None,
        }
    }
}

/// How a plane's samples are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Samples {
    /// A byte each.
    Eight,
    /// Two bytes each, native-endian, with the value in the top `depth`
    /// bits, as FFmpeg's P010 has it.
    High,
    /// Two bytes each with the value in the bottom bits, as libvpx has it.
    Low,
}

impl Samples {
    pub fn bytes(self) -> usize {
        match self {
            Samples::Eight => 1,
            Samples::High | Samples::Low => 2,
        }
    }
}

/// A picture ready for the GPU.
pub struct Frame {
    /// When it shows, in seconds from the start of the file.
    pub time: f64,
    /// The brightness plane's size, which is the picture's in samples.
    pub width: u32,
    pub height: u32,
    pub luma: Vec<u8>,
    /// U and V side by side, at the colour plane's size.
    pub chroma: Vec<u8>,
    pub chroma_width: u32,
    pub chroma_height: u32,
    pub samples: Samples,
    pub colour: Colour,
}

impl Frame {
    /// The shader's parameters, in the order `yuv.frag` reads them.
    pub fn params(&self) -> [f32; 20] {
        let c = &self.colour;
        // A file that doesn't say follows its size, as players agree to.
        let matrix = c.matrix.unwrap_or(match self.height {
            h if h > 1080 && c.wide => Matrix::Bt2020,
            h if h >= 720 => Matrix::Bt709,
            _ => Matrix::Bt601,
        });
        let (kr, kb) = matrix.weights();
        let kg = 1.0 - kr - kb;
        let rows = [
            [1.0, 0.0, 2.0 * (1.0 - kr)],
            [
                1.0,
                -2.0 * (1.0 - kb) * kb / kg,
                -2.0 * (1.0 - kr) * kr / kg,
            ],
            [1.0, 2.0 * (1.0 - kb), 0.0],
        ];
        // A sampled value of 1 is this code.
        let top = match self.samples {
            Samples::Eight => 255.0,
            Samples::High => 65535.0 / (1u32 << (16 - c.depth)) as f32,
            Samples::Low => 65535.0,
        };
        let step = (1u32 << (c.depth - 8)) as f32;
        let full = ((1u32 << c.depth) - 1) as f32;
        let (y_scale, y_offset, c_scale, c_offset) = match c.full_range {
            true => (top / full, 0.0, top / full, -128.0 * step / full),
            false => (
                top / (219.0 * step),
                -16.0 / 219.0,
                top / (224.0 * step),
                -128.0 / 224.0,
            ),
        };
        let transfer = match c.transfer {
            Transfer::Standard => 0.0,
            Transfer::Pq => 1.0,
            Transfer::Hlg => 2.0,
        };
        // HDR10 masters mostly to 1000 nits, and HLG is made for a
        // 1000-nit screen.
        let peak = match c.transfer {
            Transfer::Standard => WHITE_NITS,
            _ => c.peak.filter(|&p| p > 0.0).unwrap_or(1000.0),
        };
        let [r, g, b] = rows;
        [
            r[0],
            r[1],
            r[2],
            y_scale, //
            g[0],
            g[1],
            g[2],
            y_offset, //
            b[0],
            b[1],
            b[2],
            c_scale, //
            c_offset,
            transfer,
            f32::from(u8::from(c.wide)),
            peak, //
            WHITE_NITS,
            0.0,
            0.0,
            0.0,
        ]
    }
}

/// A picture as a decoder leaves it, borrowed from the decoder.
pub struct Picture<'a> {
    pub width: usize,
    pub height: usize,
    pub y: Plane<'a>,
    pub u: Plane<'a>,
    pub v: Plane<'a>,
    /// How many times the colour planes are halved, across and down: (1, 1)
    /// for 4:2:0.
    pub chroma_shift: (u32, u32),
    /// Two bytes a sample, in the low bits.
    pub deep: bool,
    pub colour: Colour,
}

/// One plane of a picture: rows of samples `stride` bytes apart.
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

/// Turns a codec's packets into pictures.
pub trait VideoDecoder: Send {
    /// Decode one packet, and call `show` with each picture it finishes: a
    /// packet may finish none, or more than one.
    fn decode(&mut self, data: &[u8], show: &mut dyn FnMut(&Picture)) -> Result<(), String>;
}

impl Picture<'_> {
    /// The picture as the GPU takes it: Y as it is, and U and V woven
    /// together.
    pub fn to_frame(&self, time: f64) -> Frame {
        let samples = if self.deep {
            Samples::Low
        } else {
            Samples::Eight
        };
        let n = samples.bytes();
        let (sx, sy) = self.chroma_shift;
        let cw = (self.width + (1 << sx) - 1) >> sx;
        let ch = (self.height + (1 << sy) - 1) >> sy;
        let mut luma = Vec::with_capacity(self.width * self.height * n);
        for row in 0..self.height {
            let at = row * self.y.stride;
            luma.extend_from_slice(&self.y.data[at..at + self.width * n]);
        }
        let mut chroma = Vec::with_capacity(cw * ch * 2 * n);
        for row in 0..ch {
            let (u, v) = (row * self.u.stride, row * self.v.stride);
            let us = self.u.data[u..u + cw * n].chunks_exact(n);
            let vs = self.v.data[v..v + cw * n].chunks_exact(n);
            for (u, v) in us.zip(vs) {
                chroma.extend_from_slice(u);
                chroma.extend_from_slice(v);
            }
        }
        Frame {
            time,
            width: self.width as u32,
            height: self.height as u32,
            luma,
            chroma,
            chroma_width: cw as u32,
            chroma_height: ch as u32,
            samples,
            colour: self.colour,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The colour the shader makes of one sample, before any transfer: the
    /// same sums `yuv.frag` does.
    fn rgb(frame: &Frame, y: f32, u: f32, v: f32) -> [f32; 3] {
        let p = frame.params();
        let yuv = [y * p[3] + p[7], u * p[11] + p[12], v * p[11] + p[12]];
        let row = |r: &[f32]| r[0] * yuv[0] + r[1] * yuv[1] + r[2] * yuv[2];
        [row(&p[0..3]), row(&p[4..7]), row(&p[8..11])]
    }

    fn frame(samples: Samples, colour: Colour) -> Frame {
        Frame {
            time: 0.0,
            width: 1920,
            height: 1080,
            luma: Vec::new(),
            chroma: Vec::new(),
            chroma_width: 960,
            chroma_height: 540,
            samples,
            colour,
        }
    }

    fn near(a: [f32; 3], b: [f32; 3]) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.004)
    }

    #[test]
    fn video_range_black_and_white_reach_the_ends() {
        for matrix in [Matrix::Bt601, Matrix::Bt709, Matrix::Bt2020] {
            let colour = Colour {
                matrix: Some(matrix),
                ..Colour::default()
            };
            let f = frame(Samples::Eight, colour);
            let (b, w, mid) = (16.0 / 255.0, 235.0 / 255.0, 128.0 / 255.0);
            assert!(near(rgb(&f, b, mid, mid), [0.0; 3]), "{matrix:?}");
            assert!(near(rgb(&f, w, mid, mid), [1.0; 3]), "{matrix:?}");
        }
    }

    #[test]
    fn ten_bit_samples_read_the_same_however_stored() {
        let colour = Colour {
            matrix: Some(Matrix::Bt2020),
            depth: 10,
            ..Colour::default()
        };
        // Code 940 is white in 10-bit video range, and 512 no colour.
        let (y, c) = (940.0, 512.0);
        let high = frame(Samples::High, colour);
        let at_top = |code: f32| code * 64.0 / 65535.0;
        assert!(near(rgb(&high, at_top(y), at_top(c), at_top(c)), [1.0; 3]));
        let low = frame(Samples::Low, colour);
        let at_bottom = |code: f32| code / 65535.0;
        assert!(near(
            rgb(&low, at_bottom(y), at_bottom(c), at_bottom(c)),
            [1.0; 3]
        ));
    }

    #[test]
    fn pure_red_comes_back_under_each_matrix() {
        // Red as each standard encodes it in video range, to the nearest
        // whole sample.
        for (yuv, matrix) in [
            ([81.0, 90.0, 240.0], Matrix::Bt601),
            ([63.0, 102.0, 240.0], Matrix::Bt709),
        ] {
            let colour = Colour {
                matrix: Some(matrix),
                ..Colour::default()
            };
            let f = frame(Samples::Eight, colour);
            let [r, g, b] = rgb(&f, yuv[0] / 255.0, yuv[1] / 255.0, yuv[2] / 255.0);
            assert!(r > 0.99 && g.abs() < 0.01 && b.abs() < 0.01, "{matrix:?}");
        }
    }

    #[test]
    fn planes_are_woven_for_the_gpu() {
        // 3x3 at 4:2:0 has 2x2 colour, with padding past each row.
        let y: Vec<u8> = (0..12).collect();
        let picture = Picture {
            width: 3,
            height: 3,
            y: Plane {
                data: &y,
                stride: 4,
            },
            u: Plane {
                data: &[1, 2, 0, 3, 4],
                stride: 3,
            },
            v: Plane {
                data: &[5, 6, 0, 7, 8],
                stride: 3,
            },
            chroma_shift: (1, 1),
            deep: false,
            colour: Colour::default(),
        };
        let f = picture.to_frame(1.5);
        assert_eq!(f.luma, [0, 1, 2, 4, 5, 6, 8, 9, 10]);
        assert_eq!(f.chroma, [1, 5, 2, 6, 3, 7, 4, 8]);
        assert_eq!((f.chroma_width, f.chroma_height), (2, 2));
    }
}
