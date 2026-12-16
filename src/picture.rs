//! A decoded video picture, and its conversion to the RGBA that Stage
//! draws.
//!
//! Video codecs store brightness (Y) at full size and colour (U, V) at a
//! lower one, so every codec's decoder hands back the same three planes.
//! That shared shape is the line a decoder sits behind: a new codec
//! implements [`VideoDecoder`] and nothing past it changes.

/// One plane of a picture: rows of samples `stride` bytes apart.
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

impl Plane<'_> {
    fn row(&self, y: usize) -> &[u8] {
        &self.data[y * self.stride..]
    }
}

/// How a picture's Y, U and V turn back into red, green and blue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Matrix {
    /// Standard definition.
    Bt601,
    /// High definition.
    Bt709,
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
    /// `None` when the file doesn't say.
    pub matrix: Option<Matrix>,
    /// Samples span 0 to 255 rather than video's 16 to 235.
    pub full_range: bool,
}

/// Turns a codec's packets into pictures.
pub trait VideoDecoder: Send {
    /// Decode one packet, and call `show` with each picture it finishes: a
    /// packet may finish none, or more than one.
    fn decode(&mut self, data: &[u8], show: &mut dyn FnMut(&Picture)) -> Result<(), String>;
}

/// Fixed-point scale of the conversion's coefficients.
const SHIFT: i32 = 14;

impl Picture<'_> {
    /// Write the picture as opaque RGBA, row by row, replacing what `out`
    /// held.
    pub fn to_rgba(&self, out: &mut Vec<u8>) {
        out.clear();
        out.resize(self.width * self.height * 4, 255);
        // A file that doesn't say follows its size, as players agree to.
        let matrix = self.matrix.unwrap_or(if self.height >= 720 {
            Matrix::Bt709
        } else {
            Matrix::Bt601
        });
        let (kr, kb) = match matrix {
            Matrix::Bt601 => (0.299, 0.114),
            Matrix::Bt709 => (0.2126, 0.0722),
        };
        let kg = 1.0 - kr - kb;
        let (y_off, y_gain, c_gain) = if self.full_range {
            (0, 1.0, 1.0)
        } else {
            (16, 255.0 / 219.0, 255.0 / 224.0)
        };
        let fixed = |f: f64| (f * f64::from(1 << SHIFT)).round() as i32;
        let yg = fixed(y_gain);
        let rv = fixed(2.0 * (1.0 - kr) * c_gain);
        let bu = fixed(2.0 * (1.0 - kb) * c_gain);
        let gu = fixed(-2.0 * (1.0 - kb) * kb / kg * c_gain);
        let gv = fixed(-2.0 * (1.0 - kr) * kr / kg * c_gain);
        let half = 1 << (SHIFT - 1);
        let (sx, sy) = self.chroma_shift;
        for (row, px) in out.chunks_exact_mut(self.width * 4).enumerate() {
            let ys = self.y.row(row);
            let us = self.u.row(row >> sy);
            let vs = self.v.row(row >> sy);
            for (x, p) in px.chunks_exact_mut(4).enumerate() {
                let c = x >> sx;
                let y = (i32::from(ys[x]) - y_off) * yg + half;
                let u = i32::from(us[c]) - 128;
                let v = i32::from(vs[c]) - 128;
                p[0] = ((y + rv * v) >> SHIFT).clamp(0, 255) as u8;
                p[1] = ((y + gu * u + gv * v) >> SHIFT).clamp(0, 255) as u8;
                p[2] = ((y + bu * u) >> SHIFT).clamp(0, 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(y: u8, u: u8, v: u8, matrix: Matrix, full_range: bool) -> [u8; 3] {
        let picture = Picture {
            width: 2,
            height: 2,
            y: Plane {
                data: &[y; 4],
                stride: 2,
            },
            u: Plane {
                data: &[u],
                stride: 1,
            },
            v: Plane {
                data: &[v],
                stride: 1,
            },
            chroma_shift: (1, 1),
            matrix: Some(matrix),
            full_range,
        };
        let mut out = Vec::new();
        picture.to_rgba(&mut out);
        assert_eq!(out.len(), 16);
        assert!(out.chunks(4).all(|p| p == &out[..4] && p[3] == 255));
        [out[0], out[1], out[2]]
    }

    #[test]
    fn video_range_black_and_white_reach_the_ends() {
        for matrix in [Matrix::Bt601, Matrix::Bt709] {
            assert_eq!(rgb(16, 128, 128, matrix, false), [0, 0, 0]);
            assert_eq!(rgb(235, 128, 128, matrix, false), [255, 255, 255]);
        }
    }

    #[test]
    fn full_range_grey_is_left_as_it_is() {
        assert_eq!(rgb(77, 128, 128, Matrix::Bt601, true), [77, 77, 77]);
    }

    #[test]
    fn pure_red_comes_back_under_each_matrix() {
        // Red as each standard encodes it in video range, to the nearest
        // whole sample: it comes back within one step.
        for (yuv, matrix) in [
            ([81, 90, 240], Matrix::Bt601),
            ([63, 102, 240], Matrix::Bt709),
        ] {
            let [r, g, b] = rgb(yuv[0], yuv[1], yuv[2], matrix, false);
            assert!(r >= 254 && g <= 1 && b <= 1, "{matrix:?}: {r} {g} {b}");
        }
        // The other standard's red is visibly off.
        assert_ne!(rgb(81, 90, 240, Matrix::Bt709, false)[1], 0);
    }
}
