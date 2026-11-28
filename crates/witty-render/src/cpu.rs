//! Software rendering fallback built on `softbuffer`.

use std::num::NonZeroU32;
use std::sync::Arc;

use softbuffer::{Context, SoftBufferError, Surface};
use winit::window::Window;

use crate::frame::{Frame, Quad};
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
    let x0 = quad.x.floor().max(0.0) as i64;
    let y0 = quad.y.floor().max(0.0) as i64;
    let x1 = ((quad.x + quad.width).ceil() as i64).min(width as i64);
    let y1 = ((quad.y + quad.height).ceil() as i64).min(height as i64);
    if x1 <= x0 || y1 <= y0 || quad.width <= 0.0 || quad.height <= 0.0 {
        return;
    }

    let solid = quad.uv[0] == quad.uv[2] && quad.uv[1] == quad.uv[3];
    let atlas_size = atlas.size as f32;

    for y in y0..y1 {
        let row = y as usize * stride;
        for x in x0..x1 {
            let (mut r, mut g, mut b, mut a) = if solid {
                (quad.color[0], quad.color[1], quad.color[2], quad.color[3])
            } else {
                let u =
                    quad.uv[0] + (x as f32 + 0.5 - quad.x) / quad.width * (quad.uv[2] - quad.uv[0]);
                let v = quad.uv[1]
                    + (y as f32 + 0.5 - quad.y) / quad.height * (quad.uv[3] - quad.uv[1]);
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
