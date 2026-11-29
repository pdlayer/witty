//! Sixel decoding.
//!
//! Only the data stream matters here: colour registers, raster attributes,
//! repeat counts and the sixel bands themselves. The terminal decides where
//! the decoded image goes and how it moves the cursor.

use std::collections::HashMap;

use crate::color::Palette;
use crate::image::{MAX_IMAGE_SIDE, RgbaImage};

/// Decode a sixel payload (everything between `DCS q` and `ST`).
pub fn decode(payload: &[u8], palette: &Palette) -> Option<RgbaImage> {
    let mut canvas = Canvas::new();
    let mut colors: HashMap<u16, [u8; 4]> = HashMap::new();
    let mut current = 0u16;
    let mut x = 0u32;
    let mut y = 0u32;

    let mut i = 0;
    while i < payload.len() {
        match payload[i] {
            b'!' => {
                i += 1;
                let (count, next) = read_number(payload, i);
                i = next;
                let repeat = count.unwrap_or(1).clamp(1, 10_000);
                if let Some(&sixel) = payload.get(i) {
                    draw_sixel(
                        &mut canvas,
                        sixel,
                        repeat,
                        &mut x,
                        y,
                        color(&mut colors, current, palette),
                    );
                    i += 1;
                }
            }
            b'#' => {
                let mut values = [0u32; 5];
                let mut used = 0;
                i += 1;
                loop {
                    let (value, next) = read_number(payload, i);
                    match value {
                        Some(value) if used < values.len() => {
                            values[used] = value;
                            used += 1;
                            i = next;
                        }
                        _ => break,
                    }
                    if payload.get(i) == Some(&b';') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                let index = values[0] as u16;
                current = index;
                if used >= 5 {
                    colors.insert(index, from_sixel_color(&values[1..5]));
                }
            }
            b'"' => {
                let mut values = [0u32; 4];
                let mut used = 0;
                i += 1;
                loop {
                    let (value, next) = read_number(payload, i);
                    match value {
                        Some(value) if used < values.len() => {
                            values[used] = value;
                            used += 1;
                            i = next;
                        }
                        _ => break,
                    }
                    if payload.get(i) == Some(&b';') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                if used >= 4 {
                    canvas.declare(values[2], values[3]);
                }
            }
            b'$' => {
                x = 0;
                i += 1;
            }
            b'-' => {
                x = 0;
                y += 6;
                i += 1;
            }
            b'?'..=b'~' => {
                draw_sixel(
                    &mut canvas,
                    payload[i],
                    1,
                    &mut x,
                    y,
                    color(&mut colors, current, palette),
                );
                i += 1;
            }
            _ => i += 1,
        }
    }

    canvas.finish()
}

fn color(colors: &mut HashMap<u16, [u8; 4]>, index: u16, palette: &Palette) -> [u8; 4] {
    *colors.entry(index).or_insert_with(|| {
        if (index as usize) < palette.ansi.len() {
            let [r, g, b] = palette.ansi[index as usize];
            [r, g, b, 255]
        } else {
            [0, 0, 0, 255]
        }
    })
}

/// Sixel colours are either RGB or HLS, both with 0..=100 components.
fn from_sixel_color(values: &[u32]) -> [u8; 4] {
    match values[0] {
        1 => {
            let hue = values[1] as f32 / 360.0;
            let lightness = values[2].min(100) as f32 / 100.0;
            let saturation = values[3].min(100) as f32 / 100.0;
            let [r, g, b] = hls_to_rgb(hue, lightness, saturation);
            [r, g, b, 255]
        }
        2 => [
            (values[1].min(100) * 255 / 100) as u8,
            (values[2].min(100) * 255 / 100) as u8,
            (values[3].min(100) * 255 / 100) as u8,
            255,
        ],
        _ => [0, 0, 0, 255],
    }
}

fn hls_to_rgb(hue: f32, lightness: f32, saturation: f32) -> [u8; 3] {
    if saturation == 0.0 {
        let value = (lightness * 255.0).round() as u8;
        return [value, value, value];
    }
    let q = if lightness < 0.5 {
        lightness * (1.0 + saturation)
    } else {
        lightness + saturation - lightness * saturation
    };
    let p = 2.0 * lightness - q;
    let channel = |offset: f32| {
        let mut t = hue + offset;
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        let value = if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        };
        (value * 255.0).round().clamp(0.0, 255.0) as u8
    };
    [channel(1.0 / 3.0), channel(0.0), channel(-1.0 / 3.0)]
}

fn read_number(payload: &[u8], mut i: usize) -> (Option<u32>, usize) {
    let start = i;
    let mut value: u32 = 0;
    while let Some(byte) = payload.get(i) {
        if byte.is_ascii_digit() {
            value = value
                .saturating_mul(10)
                .saturating_add((byte - b'0') as u32);
            i += 1;
        } else {
            break;
        }
    }
    ((i > start).then_some(value), i)
}

fn draw_sixel(canvas: &mut Canvas, sixel: u8, repeat: u32, x: &mut u32, y: u32, color: [u8; 4]) {
    if !(b'?'..=b'~').contains(&sixel) || y >= MAX_IMAGE_SIDE {
        return;
    }
    let bits = sixel - b'?';
    // A repeat that runs past the canvas is work with no visible result, and a
    // payload can contain any number of them.
    let repeat = repeat.min(MAX_IMAGE_SIDE.saturating_sub(*x));
    for _ in 0..repeat {
        if canvas.full() {
            break;
        }
        for bit in 0..6 {
            if bits & (1 << bit) != 0 {
                canvas.set(*x, y + bit, color);
            }
        }
        *x += 1;
    }
    canvas.reach(*x, y + 6);
}

/// A growable RGBA canvas. Unpainted pixels stay transparent.
struct Canvas {
    width: u32,
    height: u32,
    rows: Vec<Vec<u8>>,
    used_width: u32,
    used_height: u32,
    /// Pixels written so far, used to bound the work a payload can ask for.
    drawn: u32,
    /// Size announced by the raster attributes, if any.
    declared: Option<(u32, u32)>,
}

impl Canvas {
    fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            rows: Vec::new(),
            used_width: 0,
            used_height: 0,
            drawn: 0,
            declared: None,
        }
    }

    fn declare(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let width = width.min(MAX_IMAGE_SIDE);
        let height = height.min(MAX_IMAGE_SIDE);
        self.declared = Some((width, height));
        self.grow(width, height);
    }

    fn reach(&mut self, width: u32, height: u32) {
        self.used_width = self.used_width.max(width.min(MAX_IMAGE_SIDE));
        self.used_height = self.used_height.max(height.min(MAX_IMAGE_SIDE));
    }

    fn full(&self) -> bool {
        self.drawn >= MAX_IMAGE_SIDE * MAX_IMAGE_SIDE
    }

    fn set(&mut self, x: u32, y: u32, color: [u8; 4]) {
        if x >= MAX_IMAGE_SIDE || y >= MAX_IMAGE_SIDE || self.full() {
            return;
        }
        self.grow(x + 1, y + 1);
        let row = &mut self.rows[y as usize];
        let offset = x as usize * 4;
        row[offset..offset + 4].copy_from_slice(&color);
        self.drawn += 1;
        self.reach(x + 1, y + 1);
    }

    fn grow(&mut self, width: u32, height: u32) {
        if width > self.width {
            let new_width = width.max(self.width * 2).clamp(64, MAX_IMAGE_SIDE);
            for row in &mut self.rows {
                row.resize(new_width as usize * 4, 0);
            }
            self.width = new_width;
        }
        if height > self.height {
            let new_height = height.max(self.height * 2).clamp(16, MAX_IMAGE_SIDE);
            self.rows
                .resize(new_height as usize, vec![0; self.width as usize * 4]);
            self.height = new_height;
        }
    }

    fn finish(self) -> Option<RgbaImage> {
        // The raster attributes are authoritative; without them the painted
        // area is the image.
        let (width, height) = match self.declared {
            Some((width, height)) => (width, height),
            None => (self.used_width, self.used_height),
        };
        if width == 0 || height == 0 {
            return None;
        }
        let width = width.min(MAX_IMAGE_SIDE);
        let height = height.min(MAX_IMAGE_SIDE);
        let stride = width as usize * 4;
        let mut pixels = Vec::with_capacity(stride * height as usize);
        for row in self.rows.iter().take(height as usize) {
            let end = stride.min(row.len());
            pixels.extend_from_slice(&row[..end]);
            pixels.resize(pixels.len() + (stride - end), 0);
        }
        // A band that was reached but never painted still has to be present.
        pixels.resize(stride * height as usize, 0);
        RgbaImage::new(width, height, pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(image: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
        let index = (y as usize * image.width as usize + x as usize) * 4;
        image.pixels[index..index + 4].try_into().unwrap()
    }

    #[test]
    fn decodes_a_solid_band() {
        // Two pixels wide, three rows tall, one colour.
        let image = decode(b"#0;2;100;0;0#0~~~", &Palette::default()).expect("image");
        assert_eq!((image.width, image.height), (3, 6));
        assert_eq!(pixel(&image, 0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&image, 2, 5), [255, 0, 0, 255]);
    }

    #[test]
    fn repeats_span_the_band() {
        let image = decode(b"#1;2;0;100;0!4~", &Palette::default()).expect("image");
        assert_eq!(image.width, 4);
        assert_eq!(pixel(&image, 3, 0), [0, 255, 0, 255]);
    }

    #[test]
    fn raster_attributes_size_the_image() {
        let image = decode(b"\"1;1;20;10#0;2;0;0;100~", &Palette::default()).expect("image");
        assert_eq!((image.width, image.height), (20, 10));
        assert_eq!(pixel(&image, 0, 0), [0, 0, 255, 255]);
        // Unpainted pixels are transparent.
        assert_eq!(pixel(&image, 19, 9), [0, 0, 0, 0]);
    }

    #[test]
    fn carriage_return_starts_a_new_layer() {
        // Paint a red pixel at x=0, return, paint blue over it.
        let image = decode(b"#0;2;100;0;0~$#1;2;0;0;100~", &Palette::default()).expect("image");
        assert_eq!(pixel(&image, 0, 0), [0, 0, 255, 255]);
    }

    #[test]
    fn hls_colours_become_rgb() {
        assert_eq!(from_sixel_color(&[1, 0, 50, 100]), [255, 0, 0, 255]);
        assert_eq!(from_sixel_color(&[1, 120, 50, 100]), [0, 255, 0, 255]);
    }

    #[test]
    fn an_empty_payload_is_not_an_image() {
        assert!(decode(b"", &Palette::default()).is_none());
        assert!(decode(b"-$-", &Palette::default()).is_none());
    }

    #[test]
    fn a_repeat_stops_at_the_canvas_edge() {
        let image = decode(b"!9999~", &Palette::default()).expect("an image");
        assert_eq!(image.width, MAX_IMAGE_SIDE);
        assert_eq!(image.height, 6);
    }
}
