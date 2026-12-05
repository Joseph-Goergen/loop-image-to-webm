//! A still image drawn on top of every frame. It is composited after scrolling and
//! after the seam blur, so it stays in place while the background moves underneath.

use crate::frames::over;
use crate::Error;
use image::RgbaImage;

/// Largest overlay side, in pixels, after scaling (the encoder's frame-size limit).
pub const MAX_OVERLAY_SIDE: u32 = 16384;

/// Where the overlay sits on the output frame and how big it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayPlacement {
    /// Left edge of the overlay, in output pixels (the background image's pixels).
    /// May be negative, or past the right edge, as long as part of the overlay is visible.
    pub x: i32,
    /// Top edge of the overlay, in output pixels. May be negative.
    pub y: i32,
    /// Size relative to the overlay image's own pixels (1.0 = 100 %).
    pub scale: f64,
}

impl Default for OverlayPlacement {
    fn default() -> Self {
        Self { x: 0, y: 0, scale: 1.0 }
    }
}

impl OverlayPlacement {
    /// Size of a `width × height` overlay at this scale (at least 1 px per side).
    pub fn scaled_size(&self, width: u32, height: u32) -> (u32, u32) {
        // `f64::max` ignores NaN and `as` saturates, so this never panics.
        let s = |v: u32| (v as f64 * self.scale).round().max(1.0) as u32;
        (s(width), s(height))
    }

    /// Placement that centres a `width × height` overlay at `scale` on the canvas.
    pub fn centered(canvas_w: u32, canvas_h: u32, width: u32, height: u32, scale: f64) -> Self {
        let mut p = Self { x: 0, y: 0, scale };
        let (w, h) = p.scaled_size(width, height);
        p.x = centered_offset(canvas_w, w);
        p.y = centered_offset(canvas_h, h);
        p
    }

    /// Largest scale, at most 1, at which a `width × height` overlay fits on the canvas.
    pub fn fit_scale(canvas_w: u32, canvas_h: u32, width: u32, height: u32) -> f64 {
        let sx = canvas_w as f64 / width.max(1) as f64;
        let sy = canvas_h as f64 / height.max(1) as f64;
        sx.min(sy).min(1.0)
    }
}

/// Offset along one axis that centres `size` pixels within `canvas` pixels.
pub fn centered_offset(canvas: u32, size: u32) -> i32 {
    (canvas as i64 - size as i64).div_euclid(2) as i32
}

/// An overlay image and where to put it, as passed to [`crate::render`].
#[derive(Clone, Copy, Debug)]
pub struct Overlay<'a> {
    pub image: &'a RgbaImage,
    pub placement: OverlayPlacement,
}

/// An overlay resized and clipped to the canvas once, ready to composite onto every frame.
#[derive(Clone, Debug)]
pub struct PreparedOverlay {
    canvas_w: usize,
    canvas_h: usize,
    /// Visible rectangle on the canvas.
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    /// Straight-alpha RGBA pixels of the visible rectangle, `width * height * 4` bytes.
    rgba: Vec<u8>,
}

impl PreparedOverlay {
    /// Scale `image` and clip it to a `canvas_w × canvas_h` frame.
    ///
    /// Fails if the scale is not a positive number, the scaled overlay would be larger
    /// than [`MAX_OVERLAY_SIDE`], or no part of it lands on the frame.
    pub fn new(image: &RgbaImage, placement: &OverlayPlacement, canvas_w: u32, canvas_h: u32) -> Result<Self, Error> {
        let scale = placement.scale;
        if !(scale.is_finite() && scale > 0.0) {
            return Err(Error::InvalidOption("overlay scale must be > 0".into()));
        }
        let (ow, oh) = image.dimensions();
        if ow == 0 || oh == 0 {
            return Err(Error::InvalidOption("overlay image is empty".into()));
        }
        let (sw, sh) = placement.scaled_size(ow, oh);
        if sw > MAX_OVERLAY_SIDE || sh > MAX_OVERLAY_SIDE {
            return Err(Error::InvalidOption(format!(
                "overlay would be {sw}×{sh} px after scaling; the limit is {MAX_OVERLAY_SIDE} px per side"
            )));
        }

        // Visible part, in canvas coordinates.
        let (px, py) = (placement.x as i64, placement.y as i64);
        let x0 = px.max(0);
        let y0 = py.max(0);
        let x1 = (px + sw as i64).min(canvas_w as i64);
        let y1 = (py + sh as i64).min(canvas_h as i64);
        if x0 >= x1 || y0 >= y1 {
            return Err(Error::InvalidOption(format!(
                "overlay ({sw}×{sh} px at {}, {}) is entirely outside the {canvas_w}×{canvas_h} frame",
                placement.x, placement.y
            )));
        }

        let resized;
        let src = if (sw, sh) == (ow, oh) {
            image
        } else {
            resized = image::imageops::resize(image, sw, sh, image::imageops::FilterType::CatmullRom);
            &resized
        };

        let (width, height) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let (cx, cy) = ((x0 - px) as usize, (y0 - py) as usize);
        let stride = sw as usize * 4;
        let raw = src.as_raw();
        let mut rgba = Vec::with_capacity(width * height * 4);
        for row in cy..cy + height {
            let start = row * stride + cx * 4;
            rgba.extend_from_slice(&raw[start..start + width * 4]);
        }

        Ok(Self {
            canvas_w: canvas_w as usize,
            canvas_h: canvas_h as usize,
            x: x0 as usize,
            y: y0 as usize,
            width,
            height,
            rgba,
        })
    }

    /// Visible rectangle on the canvas: `(x, y, width, height)`.
    pub fn rect(&self) -> (usize, usize, usize, usize) {
        (self.x, self.y, self.width, self.height)
    }

    /// Alpha-blend the overlay into a packed-RGB frame the size of the canvas.
    pub fn composite(&self, rgb: &mut [u8]) {
        assert_eq!(rgb.len(), self.canvas_w * self.canvas_h * 3, "frame size does not match the overlay canvas");
        let stride = self.canvas_w * 3;
        for (row, src) in self.rgba.chunks_exact(self.width * 4).enumerate() {
            let start = (self.y + row) * stride + self.x * 3;
            let dst = &mut rgb[start..start + self.width * 3];
            for (d, s) in dst.chunks_exact_mut(3).zip(src.chunks_exact(4)) {
                match s[3] {
                    0 => {}
                    255 => d.copy_from_slice(&s[..3]),
                    a => {
                        for c in 0..3 {
                            d[c] = over(s[c], d[c], a);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::{render_frame, FramePlan, Source};
    use crate::options::Direction;

    const BG: [u8; 3] = [10, 20, 30];

    fn canvas(w: usize, h: usize) -> Vec<u8> {
        BG.repeat(w * h)
    }

    fn solid(w: u32, h: u32, px: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(w, h, image::Rgba(px))
    }

    fn at(rgb: &[u8], w: usize, x: usize, y: usize) -> [u8; 3] {
        let i = (y * w + x) * 3;
        [rgb[i], rgb[i + 1], rgb[i + 2]]
    }

    fn place(x: i32, y: i32, scale: f64) -> OverlayPlacement {
        OverlayPlacement { x, y, scale }
    }

    /// Composite onto a fresh `w × h` canvas.
    fn draw(img: &RgbaImage, p: OverlayPlacement, w: u32, h: u32) -> Vec<u8> {
        let ov = PreparedOverlay::new(img, &p, w, h).unwrap();
        let mut rgb = canvas(w as usize, h as usize);
        ov.composite(&mut rgb);
        rgb
    }

    #[test]
    fn opaque_overlay_replaces_exactly_its_rect() {
        let (w, h) = (10, 8);
        let rgb = draw(&solid(3, 2, [255, 0, 0, 255]), place(4, 3, 1.0), w, h);
        for y in 0..h as usize {
            for x in 0..w as usize {
                let inside = (4..7).contains(&x) && (3..5).contains(&y);
                let want = if inside { [255, 0, 0] } else { BG };
                assert_eq!(at(&rgb, w as usize, x, y), want, "({x},{y})");
            }
        }
    }

    #[test]
    fn alpha_is_blended() {
        let clear = draw(&solid(1, 1, [255, 255, 255, 0]), place(0, 0, 1.0), 2, 2);
        assert_eq!(clear, canvas(2, 2));

        let half = draw(&solid(1, 1, [200, 200, 200, 128]), place(1, 1, 1.0), 2, 2);
        // (fg·a + bg·(255−a) + 127) / 255 per channel.
        let want = BG.map(|b| ((200 * 128 + b as u32 * 127 + 127) / 255) as u8);
        assert_eq!(at(&half, 2, 1, 1), want);
        assert_eq!(at(&half, 2, 0, 0), BG);
    }

    #[test]
    fn clips_at_every_edge_and_keeps_the_right_pixels() {
        // Each overlay pixel encodes its own coordinates.
        let img = RgbaImage::from_fn(4, 4, |x, y| image::Rgba([x as u8 * 10, y as u8 * 10, 99, 255]));
        let (w, h) = (6u32, 5u32);

        // Hanging off the top-left: canvas (0,0) shows overlay pixel (2,1).
        let ov = PreparedOverlay::new(&img, &place(-2, -1, 1.0), w, h).unwrap();
        assert_eq!(ov.rect(), (0, 0, 2, 3));
        let mut rgb = canvas(6, 5);
        ov.composite(&mut rgb);
        assert_eq!(at(&rgb, 6, 0, 0), [20, 10, 99]);
        assert_eq!(at(&rgb, 6, 1, 2), [30, 30, 99]);
        assert_eq!(at(&rgb, 6, 2, 0), BG);
        assert_eq!(at(&rgb, 6, 0, 3), BG);

        // Hanging off the bottom-right: canvas (4,3) shows overlay pixel (0,0).
        let ov = PreparedOverlay::new(&img, &place(4, 3, 1.0), w, h).unwrap();
        assert_eq!(ov.rect(), (4, 3, 2, 2));
        let mut rgb = canvas(6, 5);
        ov.composite(&mut rgb);
        assert_eq!(at(&rgb, 6, 4, 3), [0, 0, 99]);
        assert_eq!(at(&rgb, 6, 5, 4), [10, 10, 99]);
        assert_eq!(at(&rgb, 6, 3, 3), BG);
    }

    #[test]
    fn scale_two_doubles_each_side() {
        let (w, h) = (10u32, 10u32);
        let ov = PreparedOverlay::new(&solid(2, 3, [0, 255, 0, 255]), &place(1, 1, 2.0), w, h).unwrap();
        assert_eq!(ov.rect(), (1, 1, 4, 6));
        let mut rgb = canvas(10, 10);
        ov.composite(&mut rgb);
        let changed = rgb.chunks_exact(3).filter(|p| *p != BG).count();
        assert_eq!(changed, 24);
        assert_eq!(at(&rgb, 10, 4, 6), [0, 255, 0]);
    }

    #[test]
    fn rejects_bad_placements() {
        let img = solid(4, 2, [1, 2, 3, 255]);
        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(PreparedOverlay::new(&img, &place(0, 0, scale), 10, 10).is_err(), "scale {scale}");
        }
        // 4 × 5000 = 20000 px > MAX_OVERLAY_SIDE.
        assert!(PreparedOverlay::new(&img, &place(0, 0, 5000.0), 10, 10).is_err());
        // Entirely off each edge (touching the edge does not count as visible).
        for (x, y) in [(10, 0), (-4, 0), (0, 10), (0, -2), (500, 500)] {
            let r = PreparedOverlay::new(&img, &place(x, y, 1.0), 10, 10);
            assert!(matches!(r, Err(Error::InvalidOption(_))), "({x},{y})");
        }
        // One pixel visible is fine.
        assert!(PreparedOverlay::new(&img, &place(-3, -1, 1.0), 10, 10).is_ok());
    }

    #[test]
    fn centering_and_fitting() {
        assert_eq!(OverlayPlacement::centered(100, 50, 20, 10, 1.0), place(40, 20, 1.0));
        assert_eq!(OverlayPlacement::centered(100, 50, 40, 20, 0.5), place(40, 20, 0.5));
        assert_eq!(OverlayPlacement::centered(10, 10, 30, 30, 1.0), place(-10, -10, 1.0));
        assert_eq!(OverlayPlacement::fit_scale(100, 50, 200, 50), 0.5);
        assert_eq!(OverlayPlacement::fit_scale(100, 50, 100, 200), 0.25);
        assert_eq!(OverlayPlacement::fit_scale(100, 50, 10, 10), 1.0);
        assert_eq!(place(0, 0, 0.5).scaled_size(5, 1), (3, 1));
    }

    #[test]
    fn overlay_stays_put_while_the_background_scrolls() {
        let (w, h) = (20u32, 10u32);
        let mut rgb = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgb.extend_from_slice(&[(x * 12) as u8, (y * 25) as u8, ((x + y) * 7) as u8]);
            }
        }
        let src = Source { width: w, height: h, rgb };
        let plan = FramePlan::for_image(w, h, w, Direction::RightToLeft);
        let ov = PreparedOverlay::new(&solid(4, 3, [255, 255, 0, 255]), &place(5, 2, 1.0), w, h).unwrap();

        let frame = |k| {
            let mut out = vec![0; src.rgb.len()];
            render_frame(&src, &plan, k, &mut out);
            ov.composite(&mut out);
            out
        };
        let (a, b) = (frame(0), frame(5));
        let mut outside_differs = false;
        for y in 0..h as usize {
            for x in 0..w as usize {
                if (5..9).contains(&x) && (2..5).contains(&y) {
                    assert_eq!(at(&a, w as usize, x, y), [255, 255, 0]);
                    assert_eq!(at(&a, w as usize, x, y), at(&b, w as usize, x, y), "({x},{y})");
                } else if at(&a, w as usize, x, y) != at(&b, w as usize, x, y) {
                    outside_differs = true;
                }
            }
        }
        assert!(outside_differs, "background did not scroll");
    }
}
