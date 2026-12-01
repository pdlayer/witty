//! Software rendering fallback built on `softbuffer`.

use std::num::NonZeroU32;
use std::sync::Arc;

use softbuffer::{Context, SoftBufferError, Surface};
use winit::window::Window;

use crate::frame::{Frame, Quad, TrailQuad};
use witty_font::Atlas;

pub struct CpuRenderer {
    surface: Surface<Arc<Window>, Arc<Window>>,
    width: u32,
    height: u32,
}

impl CpuRenderer {
    pub fn new(window: Arc<Window>) -> Result<Self, SoftBufferError> {
        let context = Context::new(window.clone())?;
        let surface = Surface::new(&context, window)?;
        Ok(Self {
            surface,
            width: 0,
            height: 0,
        })
    }

    pub fn render(&mut self, frame: &Frame, atlas: &Atlas) -> Result<(), SoftBufferError> {
        let width = frame.width.max(1);
        let height = frame.height.max(1);
        if width != self.width || height != self.height {
            self.surface.resize(
                NonZeroU32::new(width).unwrap(),
                NonZeroU32::new(height).unwrap(),
            )?;
            self.width = width;
            self.height = height;
        }

        let mut buffer = self.surface.buffer_mut()?;
        let clear = pack(frame.clear);
        buffer.fill(clear);

        let stride = width as usize;
        let pixels: &mut [u32] = &mut buffer;
        for quad in &frame.quads {
            draw_quad(pixels, stride, width, height, quad, atlas);
        }
        if let Some(trail) = &frame.trail {
            draw_trail(pixels, stride, width, height, trail);
        }
        buffer.present()?;
        Ok(())
    }
}

fn pack(color: [f32; 4]) -> u32 {
    let r = (color[0].clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (color[1].clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (color[2].clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 16) | (g << 8) | b
}

fn draw_quad(
    pixels: &mut [u32],
    stride: usize,
    width: u32,
    height: u32,
    quad: &Quad,
    atlas: &Atlas,
) {
    let x0 = (quad.x - 0.5).ceil().max(0.0) as i64;
    let y0 = (quad.y - 0.5).ceil().max(0.0) as i64;
    let x1 = ((quad.x + quad.width - 0.5).ceil() as i64).min(width as i64);
    let y1 = ((quad.y + quad.height - 0.5).ceil() as i64).min(height as i64);
    if x1 <= x0 || y1 <= y0 || quad.width <= 0.0 || quad.height <= 0.0 {
        return;
    }

    let solid = quad.uv[0] == quad.uv[2] && quad.uv[1] == quad.uv[3];
    if solid && quad.color[3] >= 1.0 {
        let packed = pack(quad.color);
        let sx0 = x0 as usize;
        let sx1 = x1 as usize;
        for y in y0..y1 {
            let row = y as usize * stride;
            pixels[row + sx0..row + sx1].fill(packed);
        }
        return;
    }

    let atlas_size = atlas.size as f32;
    let u_min = quad.uv[0].min(quad.uv[2]);
    let u_max = quad.uv[0].max(quad.uv[2]);
    let v_min = quad.uv[1].min(quad.uv[3]);
    let v_max = quad.uv[1].max(quad.uv[3]);

    for y in y0..y1 {
        let row = y as usize * stride;
        for x in x0..x1 {
            let (mut r, mut g, mut b, mut a) = if solid {
                (quad.color[0], quad.color[1], quad.color[2], quad.color[3])
            } else {
                let u = (quad.uv[0]
                    + (x as f32 + 0.5 - quad.x) / quad.width * (quad.uv[2] - quad.uv[0]))
                    .clamp(u_min, u_max);
                let v = (quad.uv[1]
                    + (y as f32 + 0.5 - quad.y) / quad.height * (quad.uv[3] - quad.uv[1]))
                    .clamp(v_min, v_max);
                let tx = (u * atlas_size).clamp(0.0, atlas_size - 1.0) as u32;
                let ty = (v * atlas_size).clamp(0.0, atlas_size - 1.0) as u32;
                let idx = ((ty * atlas.size + tx) * 4) as usize;
                let data = &atlas.data;
                (
                    data[idx] as f32 / 255.0 * quad.color[0],
                    data[idx + 1] as f32 / 255.0 * quad.color[1],
                    data[idx + 2] as f32 / 255.0 * quad.color[2],
                    data[idx + 3] as f32 / 255.0 * quad.color[3],
                )
            };

            if a <= 0.0 {
                continue;
            }
            r = r.clamp(0.0, 1.0);
            g = g.clamp(0.0, 1.0);
            b = b.clamp(0.0, 1.0);
            a = a.clamp(0.0, 1.0);

            let dst = pixels[row + x as usize];
            let dr = ((dst >> 16) & 0xff) as f32 / 255.0;
            let dg = ((dst >> 8) & 0xff) as f32 / 255.0;
            let db = (dst & 0xff) as f32 / 255.0;

            let out_r = r * a + dr * (1.0 - a);
            let out_g = g * a + dg * (1.0 - a);
            let out_b = b * a + db * (1.0 - a);
            pixels[row + x as usize] = pack([out_r, out_g, out_b, 1.0]);
        }
    }
}

/// Fill the trail quad scanline by scanline. The shape is convex in practice,
/// so the leftmost and rightmost edge crossings bound each row.
fn draw_trail(pixels: &mut [u32], stride: usize, width: u32, height: u32, trail: &TrailQuad) {
    let corners = trail.corners;
    let top = corners
        .iter()
        .map(|point| point[1])
        .fold(f32::MAX, f32::min)
        .max(0.0);
    let bottom = corners
        .iter()
        .map(|point| point[1])
        .fold(f32::MIN, f32::max)
        .min(height as f32);
    for y in top.floor() as usize..bottom.ceil().max(0.0) as usize {
        if y >= height as usize {
            break;
        }
        let scan = y as f32 + 0.5;
        let mut left = f32::MAX;
        let mut right = f32::MIN;
        for i in 0..4 {
            let a = corners[i];
            let b = corners[(i + 1) % 4];
            let crosses = (a[1] <= scan) != (b[1] <= scan);
            if !crosses || a[1] == b[1] {
                continue;
            }
            let x = a[0] + (scan - a[1]) / (b[1] - a[1]) * (b[0] - a[0]);
            left = left.min(x);
            right = right.max(x);
        }
        if left > right {
            continue;
        }
        let x0 = left.max(0.0) as usize;
        let x1 = (right.min(width as f32) as usize).min(width as usize);
        for x in x0..x1 {
            blend(pixels, y * stride + x, trail.color);
        }
    }
}

fn blend(pixels: &mut [u32], index: usize, color: [f32; 4]) {
    let a = color[3].clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    let dst = pixels[index];
    let dr = ((dst >> 16) & 0xff) as f32 / 255.0;
    let dg = ((dst >> 8) & 0xff) as f32 / 255.0;
    let db = (dst & 0xff) as f32 / 255.0;
    let r = color[0].clamp(0.0, 1.0) * a + dr * (1.0 - a);
    let g = color[1].clamp(0.0, 1.0) * a + dg * (1.0 - a);
    let b = color[2].clamp(0.0, 1.0) * a + db * (1.0 - a);
    pixels[index] = pack([r, g, b, 1.0]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Quad;
    use witty_font::Atlas;

    /// Images are drawn as ordinary textured quads, so the software renderer
    /// must sample them out of the atlas like glyphs.
    #[test]
    fn an_image_quad_samples_its_colours_from_the_atlas() {
        let mut atlas = Atlas::new();
        // Two pixels side by side: opaque red, then fully transparent.
        let rgba = [255, 0, 0, 255, 0, 255, 0, 0];
        let uv = atlas.insert_rgba(2, 1, &rgba).expect("fits");
        let quad = Quad {
            x: 0.0,
            y: 0.0,
            width: 20.0,
            height: 10.0,
            uv,
            color: [1.0, 1.0, 1.0, 1.0],
        };

        let mut pixels = vec![pack([0.0, 0.0, 1.0, 1.0]); 20 * 10];
        draw_quad(&mut pixels, 20, 20, 10, &quad, &atlas);

        // Left half is the red pixel over the blue background.
        assert_eq!(pixels[5], pack([1.0, 0.0, 0.0, 1.0]));
        // Right half is transparent, so the background shows through.
        assert_eq!(pixels[15], pack([0.0, 0.0, 1.0, 1.0]));
    }
}
